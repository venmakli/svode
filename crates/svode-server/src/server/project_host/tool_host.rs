//! Prepared in-process Stage 9 tools on the actual elected server owner.
//! The Agent projection must still bind native caller authority before it
//! can invoke this host; no channel capability is published here.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use serde_json::Value;
use svode_core::attachments::import::{LfsReadiness, ManagedImportDelivery};
use svode_core::git::version_context::{VERSION_AUTHORITY_ACTIVE, VersionWork, scope_project};
use svode_core::index::{
    CurrentShortSourceGuard, freshness::IndexFreshness, knowledge::KnowledgeScope,
};
use svode_core::routines::model::{
    ResolvedRoutineOwner, RoutineInvalidationPayload, RoutineLiveEvidence,
};
use svode_runtime::project_sessions::{
    AdmittedLocalMcpRequest, AdmittedShortSource, ProtectedSessionError,
};
use svode_tools::{
    error::ToolError,
    host::{
        AppControlOutcome, AppProcessAction, AppProcessHost, AppProcessReport, AppProcessTarget,
        ContentRelocation, MutationRuntime, ReadRuntime, RequestTarget, RoutineCaller,
        RoutineRunner, RoutineRuntime, ToolHost,
    },
    result::ToolCallResult,
};

use super::*;

fn source_error(error: ProtectedSessionError) -> ToolError {
    match error {
        ProtectedSessionError::Index(error) => error.into(),
        ProtectedSessionError::IndexUnavailable(error) => error.into(),
        error => ToolError::new("RUNTIME_UNAVAILABLE", error.to_string()),
    }
}

struct ServerToolHost<'a> {
    placement: &'a ProjectPlacement,
    request: &'a AdmittedLocalMcpRequest,
    runtime: MutationRuntime<'a>,
    short_sources: Option<&'a [AdmittedShortSource<'a>]>,
    path_change: Mutex<Option<svode_runtime::navigation::state::PathChange>>,
}

impl ProjectPlacement {
    // Accept the original admitted request, not a raw project argument.
    // Caller provenance and VersionWork must already have been verified
    // by the native caller admission that will consume this prepared host.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "prepared tool host; native Agent route follows")
    )]
    pub(super) async fn call_admitted_local_tool(
        &self,
        request: &AdmittedLocalMcpRequest,
        caller: Option<RoutineCaller>,
        work: Option<&VersionWork>,
        name: &str,
        args: Value,
    ) -> ToolCallResult {
        if matches!(caller, Some(RoutineCaller::Claimed))
            || (VERSION_AUTHORITY_ACTIVE && work.is_none())
        {
            return ToolCallResult::business_error(ToolError::new(
                "ROUTINE_CALLER_PROVENANCE_INVALID",
                "The original caller no longer owns an accepted version context",
            ));
        }
        // Public selectors retain the original target meaning. Until the
        // shared alias index projection is wired, a child addressed as a
        // root cannot use its parent's keys as a replacement project.
        if Path::new(&request.target().project_path) != request.owner_project() {
            return ToolCallResult::business_error(ToolError::new(
                "MODE_UNAVAILABLE",
                "The addressed alias is not yet served by this prepared tool host",
            ));
        }
        let runtime = match self
            .projects()
            .bind_admitted_local_mcp_cache(&self.0.lifecycle, request)
            .await
        {
            Ok(runtime) => runtime,
            Err(error) => return ToolCallResult::business_error(source_error(error)),
        };
        // Short sessions borrow the same request's ready-source guards at
        // the call boundary; no shared handle keeps the borrowed authority.
        // Mutations require the complete ready-source snapshot; a definition
        // read may omit an unavailable unrelated source, never adopt it on demand.
        let mutating = svode_tools::catalog::is_mutating_tool(name) == Some(true);
        let needs_short_sources = !request.uses_served_index()
            && (mutating || matches!(name, "get_routine" | "list_routines"));
        let mut short_sources = Vec::new();
        if needs_short_sources {
            for key in runtime
                .index
                .keys_for_project(request.owner_project())
                .await
            {
                match self
                    .projects()
                    .guard_admitted_local_mcp_key(&self.0.lifecycle, request, Some(key))
                    .await
                {
                    Ok(source) => short_sources.push(source),
                    Err(error) if mutating => {
                        return ToolCallResult::business_error(source_error(error));
                    }
                    Err(_) => {}
                }
            }
        }
        let scoped = short_sources
            .iter()
            .map(|source| source as &dyn CurrentShortSourceGuard)
            .collect::<Vec<_>>();
        let short_updates =
            needs_short_sources.then(|| runtime.updates.with_current_short_sources(&scoped));
        let runtime = MutationRuntime {
            updates: short_updates.as_ref().unwrap_or(runtime.updates),
            ..runtime
        };
        let target = RequestTarget {
            project_path: request.target().project_path.clone(),
            default_space_id: request.target().active_space_id.clone(),
            default_space_path: request.target().active_space_path.clone(),
            routine_caller: caller,
        };
        let host = ServerToolHost {
            placement: self,
            request,
            runtime,
            short_sources: needs_short_sources.then_some(short_sources.as_slice()),
            path_change: Mutex::new(None),
        };
        let call = Box::pin(svode_tools::dispatch::call_tool(
            &host,
            Some(&target),
            name,
            args,
        ));
        let result = scope_project(request.owner_project().to_path_buf(), async {
            match work {
                Some(work) => work.scope(call).await,
                None => call.await,
            }
        })
        .await;
        // Filesystem-only source tools may have used the optional indexed
        // dates fallback after an awaited pool lookup. Do not return a
        // read from a replaced target. Preserve source outcomes for writes.
        if svode_tools::catalog::is_mutating_tool(name) == Some(false)
            && let Err(error) = async {
                host.recheck().await?;
                host.runtime.updates.recheck_current_short_sources().await?;
                Ok::<(), ToolError>(())
            }
            .await
        {
            return ToolCallResult::business_error(error);
        }
        result
    }
}

impl ServerToolHost<'_> {
    async fn recheck(&self) -> Result<(), ToolError> {
        self.placement
            .projects()
            .recheck_admitted_local_mcp_request(&self.placement.0.lifecycle, self.request)
            .await
            .map_err(source_error)
    }

    async fn prepare_key(&self, key: &IndexKey) -> Result<(), ToolError> {
        let observation = if let Some(sources) = self.short_sources {
            let source = sources
                .iter()
                .find(|source| source.key() == key)
                .ok_or_else(|| {
                    ToolError::new(
                        "RUNTIME_UNAVAILABLE",
                        "The original short source is unavailable",
                    )
                })?;
            self.placement
                .projects()
                .prepare_guarded_local_mcp_source(source)
                .await
                .map_err(source_error)?
        } else {
            self.placement
                .projects()
                .prepare_admitted_local_mcp_key(
                    &self.placement.0.lifecycle,
                    self.request,
                    Some(key.clone()),
                )
                .await
                .map_err(source_error)?
        };
        if observation.key != *key {
            return Err(ToolError::new(
                "MODE_UNAVAILABLE",
                "The original alias index is not available",
            ));
        }
        Ok(())
    }
}

impl ToolHost for ServerToolHost<'_> {
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn serves_tool(&self, name: &str) -> bool {
        // No partial public catalog is advertised. Topology mutations
        // need the current startup/physical source handoff. Routine
        // launch uses the downstream owner; retained Apps need the
        // existing process admission on unserved sources.
        if matches!(name, "create_project" | "create_space" | "run_routine") {
            return false;
        }
        self.request.uses_served_index() || !matches!(name, "get_app_status" | "control_app")
    }

    async fn prepare_index(
        &self,
        project: &Path,
        scope: &KnowledgeScope,
    ) -> Result<IndexFreshness, ToolError> {
        self.recheck().await?;
        if project != self.request.owner_project() {
            return Err(ToolError::new(
                "PROJECT_UNAVAILABLE",
                "The request addresses another project",
            ));
        }
        let keys = self.runtime.index.keys_for_scope(project, scope).await?;
        for key in &keys {
            self.prepare_key(key).await?;
        }
        Ok(self.runtime.index.freshness(&keys).await?)
    }

    async fn index_pool(&self, key: &IndexKey, space_path: &Path) -> Option<sqlx::SqlitePool> {
        self.recheck().await.ok()?;
        if key.project() != self.request.owner_project()
            || self.runtime.index.dir_for_key(key).await.ok()?.as_path() != space_path
        {
            return None;
        }
        self.runtime.index.existing_pool(key).await
    }

    async fn repository_access(
        &self,
        space_path: &Path,
    ) -> Result<RepositoryAccessSnapshot, ToolError> {
        self.recheck().await?;
        Ok(self.placement.repository_access(space_path).await?)
    }

    async fn require_mutation_access(&self, repository: &Path) -> Result<(), ToolError> {
        self.recheck().await?;
        self.placement.authorize_repository(repository).await?;
        self.recheck().await
    }

    async fn prepare_mutation(&self, paths: &[PathBuf]) -> Result<(), ToolError> {
        self.recheck().await?;
        let mut keys = Vec::new();
        for path in paths {
            let (key, _) = self
                .runtime
                .index
                .resolve(self.request.owner_project(), path)
                .await?;
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        if self.short_sources.is_some() {
            for key in &keys {
                self.prepare_key(key).await?;
            }
        }
        self.recheck().await
    }

    fn mutation_runtime(&self) -> MutationRuntime<'_> {
        self.runtime
    }

    fn read_runtime(&self) -> ReadRuntime<'_> {
        ReadRuntime {
            index: self.runtime.index,
            actors: self.placement.actor_catalog(),
            git: self.placement.git_runtime(),
        }
    }

    fn lfs_readiness(&self) -> Option<&dyn LfsReadiness> {
        Some(self.placement.git_runtime())
    }

    fn deliver_managed_import(&self, delivery: &ManagedImportDelivery) {
        for signal in svode_runtime::attachment_import::managed_import_signals(delivery) {
            self.placement.publish_signal(&signal);
        }
    }

    fn routine_runtime(&self) -> Result<RoutineRuntime<'_>, ToolError> {
        Ok(RoutineRuntime {
            stores: self.placement.projects().routines(),
            // For scoped admissions, persisted protection, not volatile
            // old terminal/ACP launch bookkeeping, controls relaunch.
            live_evidence: RoutineLiveEvidence::default(),
        })
    }

    fn deliver_routine_invalidation(&self, owner: &ResolvedRoutineOwner) {
        self.placement
            .publish_signal(&Signal::routine(RoutineInvalidationPayload::from_owner(
                owner,
            )));
    }

    fn routine_runner(&self) -> Option<&dyn RoutineRunner> {
        None
    }

    fn app_process(&self) -> Option<&dyn AppProcessHost> {
        Some(self)
    }

    fn content_relocating(&self, space: &Path) {
        let space = svode_core::system_path::user_facing_path(space);
        *self.path_change.lock().unwrap() =
            Some(svode_runtime::navigation::state::path_change_in_project(
                Some(self.request.owner_project()),
                &space,
            ));
        self.placement
            .publish_signal(&Signal::relocation(space, None));
    }

    fn content_relocated(&self, space: &Path, relocations: &[ContentRelocation]) {
        for relocation in relocations {
            crate::server::connection::notify_navigation(
                self.placement.signals(),
                svode_runtime::navigation::state::retarget_in_project(
                    Some(self.request.owner_project()),
                    space,
                    &relocation.from,
                    &relocation.to,
                ),
            );
        }
        self.path_change.lock().unwrap().take();
        self.placement.publish_signal(&Signal::relocation(
            svode_core::system_path::user_facing_path(space),
            Some(relocations),
        ));
    }
}

impl AppProcessHost for ServerToolHost<'_> {
    fn project_open<'a>(
        &'a self,
        project: &'a Path,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            self.recheck().await.is_ok()
                && project == self.request.owner_project()
                && self.request.uses_served_index()
                && self.placement.serves(project)
        })
    }

    fn retained_app<'a>(
        &'a self,
        project: &'a Path,
        owner: &'a Path,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            self.project_open(project).await
                && self
                    .placement
                    .projects()
                    .apps()
                    .retained_app(project, owner)
        })
    }

    fn status(
        &self,
        target: AppProcessTarget,
    ) -> Pin<Box<dyn Future<Output = Result<AppProcessReport, ToolError>> + Send + '_>> {
        Box::pin(async move {
            if !self.project_open(&target.project_path).await {
                return Err(AppError::AppProjectNotOpen.into());
            }
            let _admission = self
                .placement
                .admit_process_control(&self.placement.0.lifecycle, &target, None)
                .await?;
            Ok(
                svode_runtime::apps::bridge::status(self.placement.projects().apps(), &target)
                    .await,
            )
        })
    }

    fn control(
        &self,
        target: AppProcessTarget,
        action: AppProcessAction,
    ) -> Pin<Box<dyn Future<Output = Result<AppControlOutcome, ToolError>> + Send + '_>> {
        Box::pin(async move {
            if !self.project_open(&target.project_path).await {
                return Err(AppError::AppProjectNotOpen.into());
            }
            let placement = self.placement;
            let admission = placement
                .admit_process_control(&placement.0.lifecycle, &target, Some(action.into()))
                .await?;
            let notify = placement.app_process_notifier();
            let (project, space, owner) = (
                target.project_path.clone(),
                target.space_id.clone(),
                target.owner_path.clone(),
            );
            let (changed_project, changed_owner) = (project.clone(), owner.clone());
            Ok(svode_runtime::apps::bridge::control(
                placement.projects().apps(),
                target,
                svode_runtime::apps::launch::LaunchAuthority::Admitted(admission),
                action,
                |runtime| {
                    let runtime = runtime.clone();
                    async move {
                        let resolved = svode_runtime::apps::launch::resolve_runtime_environment(
                            placement.variables(),
                            placement.identity().config_dir().to_path_buf(),
                            &project,
                            space.as_deref(),
                            &owner,
                            &runtime,
                        )
                        .await?;
                        if resolved.usage_changed {
                            placement.publish_signal(&Signal::variables(
                                svode_runtime::signals::VariablesChange::Unspecified(()),
                            ));
                        }
                        Ok(resolved.environment)
                    }
                },
                svode_runtime::apps::bridge::CONTROL_SETTLE_TIMEOUT,
                || notify(&changed_project, &changed_owner),
            )
            .await?)
        })
    }
}
