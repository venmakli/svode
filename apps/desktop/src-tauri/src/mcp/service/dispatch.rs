use super::*;
use std::sync::Arc;

use std::future::Future;
use std::pin::Pin;

use tauri::Manager;

use svode_core::attachments::import::{LfsReadiness, ManagedImportDelivery};
use svode_core::routines::model::{ResolvedRoutineOwner, RoutineDispatchResult};
use svode_tools::host::{
    AppControlOutcome, AppProcessAction, AppProcessHost, AppProcessReport, AppProcessTarget,
    ContentRelocation, RoutineCaller, RoutineRunner, RoutineRuntime,
};

use crate::project_runtime::ProjectRuntimeState;
use svode_runtime::mcp::context::{caller_addresses_project, resolve_context};
use svode_runtime::project_sessions::RequestSession;

pub async fn call_tool_with_context(
    app: AppHandle,
    name: &str,
    args: Value,
    context_override: Option<IpcContextOverride>,
) -> ToolCallResult {
    // The list of Projects lives in the config directory, where Desktop
    // writes it. Freeze the active selection once if the caller paths do
    // not already address a project.
    let config_dir = app.path().app_config_dir().ok();
    let request_context = match resolve_context(
        config_dir.as_deref(),
        caller_paths(context_override.as_ref()),
        || app.state::<ActiveProjectState>().get(),
    ) {
        Ok(context) => context,
        Err(error) => return ToolCallResult::business_error(error.into()),
    };

    let (routine_caller, routine_work) =
        match resolve_routine_caller(&app, context_override.as_ref(), request_context.as_ref()) {
            Ok(provenance) => provenance,
            Err(error) => return ToolCallResult::business_error(error),
        };
    let managed = routine_caller.is_some();
    let target = request_context
        .as_ref()
        .map(|context| request_target(context, routine_caller));
    let _claim = if let Some(target) = &target {
        match crate::project_runtime::claim_project(&app, Path::new(&target.project_path)).await {
            Ok(claim) => Some(claim),
            Err(error) => {
                return ToolCallResult::business_error(ToolError::new(
                    "RUNTIME_UNAVAILABLE",
                    error.to_string(),
                ));
            }
        }
    } else {
        None
    };
    let work = if managed {
        // resolve_routine_caller never permits a managed launch without its
        // captured Work under the active authority. Do not downgrade a
        // stale token to the local host identity.
        routine_work
    } else {
        crate::git::delivery::service(&app).local_turn_work()
    };
    let host = DesktopMcpHost::for_caller(app, context_override);
    if let Some(target) = &target {
        host.session
            .attach_existing(
                host.app.state::<ProjectRuntimeState>().runtime().sessions(),
                host.desktop_index(),
                Path::new(&target.project_path),
            )
            .await;
    }
    let call = svode_tools::dispatch::call_tool(&host, target.as_ref(), name, args);
    match work {
        Some(work) => work.scope(call).await,
        None => call.await,
    }
}

/// Desktop host of the shared MCP mapping: active-context resolution happens
/// before dispatch, runtime handles come from managed state. The index of a
/// target project no window has open comes from its on-demand session.
pub(crate) struct DesktopMcpHost {
    pub(crate) app: AppHandle,
    session: RequestSession,
    /// Caller context of the request, which addresses each request anew.
    caller: Option<IpcContextOverride>,
}

impl DesktopMcpHost {
    pub(crate) fn new(app: AppHandle) -> Self {
        Self::for_caller(app, None)
    }

    fn for_caller(app: AppHandle, caller: Option<IpcContextOverride>) -> Self {
        Self {
            app,
            session: RequestSession::default(),
            caller,
        }
    }

    fn desktop_index(&self) -> &svode_core::index::state::IndexRuntimeState {
        &self.app.state::<IndexState>().inner().core
    }
}

impl svode_tools::host::ToolHost for DesktopMcpHost {
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn serves_tool(&self, _name: &str) -> bool {
        true
    }

    async fn prepare_mutation(&self, paths: &[PathBuf]) -> Result<(), ToolError> {
        self.session.prepare_mutation(paths).await;
        Ok(())
    }

    async fn prepare_index(
        &self,
        project: &Path,
        scope: &svode_core::index::knowledge::KnowledgeScope,
    ) -> Result<svode_core::index::freshness::IndexFreshness, ToolError> {
        self.session
            .prepare_index(
                self.app.state::<ProjectRuntimeState>().runtime().sessions(),
                self.desktop_index(),
                project,
                scope,
            )
            .await
    }

    /// Only a pool the project runtime or the request session opened: a
    /// request never creates an empty index here.
    async fn index_pool(
        &self,
        key: &svode_core::index::IndexKey,
        space_path: &Path,
    ) -> Option<sqlx::SqlitePool> {
        self.session
            .index_pool(self.desktop_index(), key, space_path)
            .await
    }

    async fn repository_access(
        &self,
        space_path: &Path,
    ) -> Result<svode_core::git::access::RepositoryAccessSnapshot, ToolError> {
        crate::git::access::repository_access_snapshot(&self.app, space_path)
            .await
            .map_err(Into::into)
    }

    async fn require_mutation_access(&self, repository: &Path) -> Result<(), ToolError> {
        crate::git::access::require_repository_mutation(&self.app, repository)
            .await
            .map(|_| ())
            .map_err(Into::into)
    }

    fn read_runtime(&self) -> svode_tools::host::ReadRuntime<'_> {
        svode_tools::host::ReadRuntime {
            index: self.session.selected_index(self.desktop_index()),
            actors: self.app.state::<crate::actors::ActorCatalogState>().inner(),
            git: self.app.state::<GitState>().inner().runtime(),
        }
    }

    fn mutation_runtime(&self) -> svode_tools::host::MutationRuntime<'_> {
        self.session
            .mutation_runtime(svode_tools::host::MutationRuntime {
                index: self.desktop_index(),
                updates: self.app.state::<IndexUpdateState>().inner().core(),
                nonces: self
                    .app
                    .state::<std::sync::Arc<svode_core::page::nonce::WriteNonceRegistry>>()
                    .inner(),
            })
    }

    fn lfs_readiness(&self) -> Option<&dyn LfsReadiness> {
        Some(self.app.state::<GitState>().inner().runtime().as_ref())
    }

    fn deliver_managed_import(&self, delivery: &ManagedImportDelivery) {
        for signal in svode_runtime::attachment_import::managed_import_signals(delivery) {
            self.app
                .state::<crate::runtime::RuntimeSignals>()
                .publish(&signal);
        }
    }

    fn routine_runtime(&self) -> Result<RoutineRuntime<'_>, ToolError> {
        Ok(RoutineRuntime {
            stores: self
                .app
                .state::<std::sync::Arc<crate::routines::RoutineStoreState>>()
                .inner()
                .core(),
            live_evidence: self
                .app
                .state::<crate::routines::RoutineAcpLaunches>()
                .live_evidence(),
        })
    }

    fn deliver_routine_invalidation(&self, owner: &ResolvedRoutineOwner) {
        crate::routines::emit_owner_invalidation(&self.app, owner);
    }

    fn routine_runner(&self) -> Option<&dyn RoutineRunner> {
        Some(self)
    }

    fn app_process(&self) -> Option<&dyn AppProcessHost> {
        Some(self)
    }

    fn git_host(&self) -> Option<&dyn svode_core::git::host::GitHost> {
        Some(
            self.app
                .state::<Arc<svode_runtime::git::service::GitService>>()
                .inner()
                .as_ref(),
        )
    }

    /// The same Desktop effects as a Space created from the dialog. A
    /// project no window has open takes the Space up when it opens; its
    /// creation commit is made now all the same.
    async fn space_created(
        &self,
        project: &Path,
        _created: &svode_core::project::space::SpaceCreated,
    ) {
        if self.desktop_index().is_project_open(project).await {
            crate::commands::space::space_created(
                &self.app,
                &self
                    .app
                    .state::<crate::project_runtime::ProjectRuntimeState>(),
                project,
            )
            .await;
        } else {
            crate::git::delivery::commit_space_creations(&self.app, project).await;
        }
    }

    /// The list Desktop reads and follows: Home, the recent projects menu
    /// and the Routine schedulers pick the created Project up from it.
    fn project_list_dir(&self) -> Option<PathBuf> {
        self.app.path().app_config_dir().ok()
    }

    /// Each request is addressed by the directory of the calling process:
    /// the next ones address the created Project when that directory now
    /// resolves to it.
    async fn project_created(
        &self,
        _target: Option<&RequestTarget>,
        created: &svode_core::project::root::ProjectCreated,
    ) -> svode_tools::host::NextRequests {
        svode_tools::host::NextRequests::ByCallerDirectory {
            addresses_created: caller_addresses_project(
                self.project_list_dir().as_deref(),
                caller_paths(self.caller.as_ref()),
                &created.path,
            ),
        }
    }

    fn content_relocating(&self, space: &Path) {
        emit_content_relocation(&self.app, space, None);
    }

    fn content_relocated(&self, space: &Path, relocations: &[ContentRelocation]) {
        let space_path = space.to_string_lossy();
        for relocation in relocations {
            crate::navigation::artifact_moved(
                &self.app,
                &space_path,
                &relocation.from,
                &relocation.to,
            );
        }
        emit_content_relocation(&self.app, space, Some(relocations));
    }
}

/// Event of a content move an agent started: the windows keep the content
/// they show at a path it leaves from `started` until `finished`, then take
/// it to its new path, as after a move of their own.
fn emit_content_relocation(
    app: &AppHandle,
    space: &Path,
    relocations: Option<&[ContentRelocation]>,
) {
    app.state::<crate::runtime::RuntimeSignals>().publish(
        &svode_runtime::signals::Signal::relocation(
            space.to_string_lossy().into_owned(),
            relocations,
        ),
    );
}

/// Process Apps go through the shared project runtime's owner.
impl AppProcessHost for DesktopMcpHost {
    fn project_open<'a>(
        &'a self,
        project: &'a Path,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            crate::app_windows::is_project_window_open(&self.app, project)
                && self
                    .app
                    .state::<ProjectRuntimeState>()
                    .runtime()
                    .app_project_open(project)
                    .await
        })
    }

    fn retained_app<'a>(
        &'a self,
        project: &'a Path,
        owner: &'a Path,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            self.app
                .state::<ProjectRuntimeState>()
                .runtime()
                .apps()
                .retained_app(project, owner)
        })
    }

    fn status(
        &self,
        target: AppProcessTarget,
    ) -> Pin<Box<dyn Future<Output = Result<AppProcessReport, ToolError>> + Send + '_>> {
        Box::pin(async move {
            let state = self.app.state::<ProjectRuntimeState>();
            let projects = state.runtime();
            let _admission = projects
                .admit_app_process(
                    &target.project_path,
                    target.space_id.as_deref(),
                    &target.owner_path,
                    || crate::app_windows::is_project_window_open(&self.app, &target.project_path),
                    None,
                    crate::apps::process_notifier(&self.app),
                )
                .await?;
            Ok(svode_runtime::apps::bridge::status(projects.apps(), &target).await)
        })
    }

    fn control(
        &self,
        target: AppProcessTarget,
        action: AppProcessAction,
    ) -> Pin<Box<dyn Future<Output = Result<AppControlOutcome, ToolError>> + Send + '_>> {
        Box::pin(async move {
            let notify = crate::apps::process_notifier(&self.app);
            let state = self.app.state::<ProjectRuntimeState>();
            let projects = state.runtime();
            let admission = projects
                .admit_app_process(
                    &target.project_path,
                    target.space_id.as_deref(),
                    &target.owner_path,
                    || crate::app_windows::is_project_window_open(&self.app, &target.project_path),
                    None,
                    notify.clone(),
                )
                .await?;
            let changed_project = target.project_path.clone();
            let changed_owner = target.owner_path.clone();
            let (project_path, space_id, owner_path) = (
                target.project_path.clone(),
                target.space_id.clone(),
                target.owner_path.clone(),
            );
            svode_runtime::apps::bridge::control(
                projects.apps(),
                target,
                svode_runtime::apps::launch::LaunchAuthority::Admitted(admission),
                action,
                |runtime| {
                    let runtime = runtime.clone();
                    async move {
                        crate::apps::launch::resolve_runtime_environment(
                            &self.app,
                            &project_path,
                            space_id.as_deref(),
                            &owner_path,
                            &runtime,
                        )
                        .await
                    }
                },
                svode_runtime::apps::bridge::CONTROL_SETTLE_TIMEOUT,
                || notify(&changed_project, &changed_owner),
            )
            .await
            .map_err(Into::into)
        })
    }
}

/// Explicit Routine launches go through the Desktop dispatch/PTY owner.
impl RoutineRunner for DesktopMcpHost {
    fn run(
        &self,
        owner: ResolvedRoutineOwner,
        routine_id: String,
        expected_fingerprint: String,
    ) -> Pin<Box<dyn Future<Output = Result<RoutineDispatchResult, ToolError>> + Send + '_>> {
        Box::pin(async move {
            crate::routines::dispatch::dispatch_explicit(
                &self.app,
                owner,
                routine_id,
                Some(expected_fingerprint),
                &self.app.state::<GitState>(),
                &self
                    .app
                    .state::<crate::git::access::RepositoryAccessState>(),
                &self
                    .app
                    .state::<std::sync::Arc<crate::routines::RoutineStoreState>>(),
                &self.app.state::<IndexState>(),
                &self.app.state::<svode_runtime::terminal::TerminalManager>(),
            )
            .await
            .map_err(Into::into)
        })
    }
}

fn resolve_routine_caller(
    app: &AppHandle,
    context_override: Option<&IpcContextOverride>,
    request_context: Option<&ActiveProjectContext>,
) -> Result<
    (
        Option<RoutineCaller>,
        Option<svode_core::git::version_context::VersionWork>,
    ),
    ToolError,
> {
    let Some(token) = context_override
        .and_then(|context| context.routine_caller_token.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok((None, None));
    };
    let context = request_context.ok_or_else(|| {
        ToolError::new(
            "ROUTINE_CALLER_PROVENANCE_INVALID",
            "routine caller provenance has no frozen Svode project context",
        )
    })?;
    let project_path = Path::new(&context.project_path);
    app.state::<crate::routines::RoutineAcpLaunches>()
        .resolve_caller(token, project_path)
        .ok_or_else(|| {
            ToolError::new(
                "ROUTINE_CALLER_PROVENANCE_INVALID",
                "routine caller provenance is not attached to a live managed Routine launch in this project",
            )
        })
        .and_then(|(caller, work)| managed_version_work(caller, work))
}

/// A verified token is not permission to fabricate a host-author context
/// once that run's accepted Work is no longer available.
fn managed_version_work(
    caller: RoutineCaller,
    work: Option<svode_core::git::version_context::VersionWork>,
) -> Result<
    (
        Option<RoutineCaller>,
        Option<svode_core::git::version_context::VersionWork>,
    ),
    ToolError,
> {
    if svode_core::git::version_context::VERSION_AUTHORITY_ACTIVE && work.is_none() {
        return Err(ToolError::new(
            "ROUTINE_CALLER_PROVENANCE_INVALID",
            "the managed Routine launch no longer owns an accepted version context",
        ));
    }
    Ok((Some(caller), work))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(space_id: &str) -> ActiveProjectContext {
        ActiveProjectContext {
            project_path: "/project".to_string(),
            active_space_id: Some(space_id.to_string()),
            active_space_path: format!("/project/{space_id}"),
        }
    }

    #[test]
    fn desktop_selection_change_does_not_replace_frozen_request_context() {
        let state = ActiveProjectState::new();
        state.set(context("first"));
        let target = resolve_context(None, CallerPaths::default(), || state.get())
            .unwrap()
            .map(|context| request_target(&context, None))
            .unwrap();

        state.set(context("second"));

        assert_eq!(target.default_space_id.as_deref(), Some("first"));
        assert_eq!(target.default_space_path, "/project/first");
        assert_eq!(
            state.get().unwrap().active_space_id.as_deref(),
            Some("second")
        );
    }

    #[test]
    fn explicit_caller_context_wins_over_desktop_selection() {
        let state = ActiveProjectState::new();
        state.set(context("desktop"));

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        std::fs::create_dir_all(project.join(".svode")).unwrap();
        std::fs::write(project.join(".svode/config.json"), r#"{"name":"Caller"}"#).unwrap();
        let frozen = resolve_context(
            None,
            CallerPaths {
                project_path: Some(project),
                caller_cwd: None,
            },
            || state.get(),
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            frozen.project_path,
            svode_core::system_path::user_facing_path(&project.canonicalize().unwrap())
        );
        assert_eq!(frozen.active_space_id, None);
    }
}

#[cfg(test)]
mod authority_tests {
    use super::*;

    #[test]
    fn a_verified_routine_without_accepted_work_does_not_downgrade_to_host_config() {
        let result = managed_version_work(
            RoutineCaller::Launch {
                routine_run_id: "run".into(),
                launch_id: "launch".into(),
            },
            None,
        );
        assert!(matches!(result, Err(error) if error.code == "ROUTINE_CALLER_PROVENANCE_INVALID"));
    }
}
