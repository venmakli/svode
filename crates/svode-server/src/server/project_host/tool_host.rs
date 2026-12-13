//! Prepared in-process Stage 9 tools on the actual elected server owner.
//! The prepared native Agent projection binds the original caller before
//! invoking this host; ordinary production startup does not publish it.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use serde_json::{Value, json};
use svode_core::agent_adapters::AgentId;
use svode_core::attachments::import::{LfsReadiness, ManagedImportDelivery};
use svode_core::git::version_context::{VERSION_AUTHORITY_ACTIVE, VersionWork, scope_project};
use svode_core::index::{
    CurrentShortSourceGuard, freshness::IndexFreshness, knowledge::KnowledgeScope,
};
use svode_core::routines::{
    model::{
        ResolvedRoutineOwner, RoutineDispatchResult, RoutineInvalidationPayload,
        RoutineLiveEvidence, RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunReasonCode,
        RoutineRunRecord, RoutineRunTerminalStatus,
    },
    operational::{RoutineRunAdmitResult, RoutineRunChangeResult},
};
use svode_runtime::mcp::agent::{FrozenToolTarget, is_topology_tool};
use svode_runtime::mcp::context::{ActiveProjectContext, CallerPaths, resolve_context};
use svode_runtime::project_runtime::{
    CurrentManualAdmissionRefusal, CurrentManualDispatchError, CurrentRoutineDispatch,
    CurrentRoutinePreflightError, ManagedAgentOrigin, PreparedCurrentManualDispatch,
    PreparedLocalMcpClaim,
};
use svode_runtime::project_sessions::{
    AdmittedLocalMcpRequest, AdmittedShortSource, ProtectedSessionError,
};
use svode_tools::{
    error::ToolError,
    host::{
        AppControlOutcome, AppProcessAction, AppProcessHost, AppProcessReport, AppProcessTarget,
        ContentRelocation, MutationRuntime, NextRequests, ReadRuntime, RequestTarget,
        RoutineCaller, RoutineRunner, RoutineRuntime, ToolHost,
    },
    result::ToolCallResult,
};

use super::*;
use crate::server::access::ProjectAccess;

fn source_error(error: ProtectedSessionError) -> ToolError {
    match error {
        ProtectedSessionError::Index(error) => error.into(),
        ProtectedSessionError::IndexUnavailable(error) => error.into(),
        ProtectedSessionError::Work(svode_runtime::RuntimeError::Operation { code, .. })
            if code == "AGENT_CALLER_ORIGIN_UNVERIFIED" =>
        {
            ToolError::new(
                "AGENT_CALLER_ORIGIN_UNVERIFIED",
                "The origin of this automatic Agent call could not be verified.",
            )
        }
        error => ToolError::new("RUNTIME_UNAVAILABLE", error.to_string()),
    }
}

fn source_error_for_key(error: ProtectedSessionError, public_key: &IndexKey) -> ToolError {
    match error {
        ProtectedSessionError::IndexUnavailable(error) => {
            let mut diagnostics = error.diagnostics;
            for diagnostic in &mut diagnostics {
                diagnostic.space_id =
                    svode_core::index::state::IndexRuntimeState::space_id_for_key(public_key);
            }
            svode_core::index::freshness::IndexUnavailable::new(diagnostics).into()
        }
        error => source_error(error),
    }
}

fn is_alias_target(request: &AdmittedLocalMcpRequest) -> bool {
    request.target().project_path
        != svode_core::system_path::user_facing_path(request.owner_project())
}

fn path_within(child: &Path, parent: &Path) -> bool {
    child.starts_with(parent)
        || Path::new(&svode_core::system_path::user_facing_path(child))
            .starts_with(svode_core::system_path::user_facing_path(parent))
}

fn manual_dispatch_error(error: CurrentManualDispatchError) -> ToolError {
    match error {
        CurrentManualDispatchError::CallerUnavailable => ToolError::new(
            "AGENT_CALLER_ORIGIN_UNVERIFIED",
            "The origin of this automatic Agent call could not be verified.",
        ),
        CurrentManualDispatchError::Work(svode_runtime::RuntimeError::Operation {
            code, ..
        }) if code == "AGENT_CALLER_ORIGIN_UNVERIFIED" => ToolError::new(
            "AGENT_CALLER_ORIGIN_UNVERIFIED",
            "The origin of this automatic Agent call could not be verified.",
        ),
        CurrentManualDispatchError::Preflight(CurrentRoutinePreflightError::SourceUnavailable) => {
            ToolError::new(
                "PROJECT_UNAVAILABLE",
                "Routine execution requires an open, registered Svode project on this server.",
            )
        }
        CurrentManualDispatchError::Preflight(CurrentRoutinePreflightError::Owner(error)) => {
            error.into()
        }
        CurrentManualDispatchError::Preflight(CurrentRoutinePreflightError::Store(error)) => {
            error.into()
        }
        error => ToolError::new("RUNTIME_UNAVAILABLE", error.to_string()),
    }
}

fn routine_fenced_error() -> ToolError {
    ToolError::new(
        "ROUTINE_EXECUTION_FENCED",
        "Routine execution is fenced until the previous execution scope clears.",
    )
}

fn settled_failed_dispatch(record: &RoutineRunRecord) -> Option<RoutineDispatchResult> {
    if record.first_prompt_at.is_none()
        && record.terminal_status == Some(RoutineRunTerminalStatus::Failed)
        && matches!(
            record.reason_code,
            Some(RoutineRunReasonCode::LaunchRefused { .. } | RoutineRunReasonCode::DispatchFailed)
        )
        && !record.agent_session_id.is_empty()
    {
        return Some(RoutineDispatchResult::Failed {
            routine_id: record.routine_id.clone(),
            routine_run_id: record.routine_run_id.clone(),
            launch_id: record.launch_id.clone(),
            agent_session_id: record.agent_session_id.clone(),
            source_session_id: record.source_session_id.clone(),
            message: record.terminal_reason.clone().unwrap_or_default(),
            refusal: record.launch_refusal.clone(),
        });
    }
    None
}

// Only the four targetless/topology tools avoid the short data session.
// Topology must close that session before changing its ready-source set.
fn provisioning_or_guidance(name: &str) -> bool {
    matches!(
        name,
        "create_project" | "create_space" | "get_svode_guide" | "validate_app_manifest"
    )
}

enum ToolAuthority<'a> {
    Data(&'a AdmittedLocalMcpRequest),
    Provisioning {
        access: &'a ProjectAccess,
        target: Option<&'a ActiveProjectContext>,
        origin: Option<&'a ManagedAgentOrigin>,
        external: Option<&'a PreparedLocalMcpClaim>,
        work: &'a VersionWork,
        short_session: Option<bool>,
    },
}

struct ServerToolHost<'a> {
    placement: &'a ProjectPlacement,
    authority: ToolAuthority<'a>,
    runtime: MutationRuntime<'a>,
    short_sources: Option<&'a [AdmittedShortSource<'a>]>,
    path_change: Mutex<Option<svode_runtime::navigation::state::PathChange>>,
}

impl ProjectPlacement {
    // Accept the original admitted request, not a raw project argument.
    // Caller provenance and VersionWork must already have been verified
    // by the native caller admission that will consume this prepared host.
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
        if let Err(error) = self
            .projects()
            .recheck_admitted_managed_invocation(&self.0.lifecycle, request)
            .await
        {
            return ToolCallResult::business_error(source_error(error));
        }
        // An alias may use only the sources proved by its own candidate.
        // A nested ready source without an exact physical mapping must not
        // silently turn into a parent/sibling source. The common Space
        // resolver enforces canonical *direct* children, so a child-as-root
        // alias's nested ready directory is outside its owner's ready tree.
        let public_keys = request.requested_keys();
        if is_alias_target(request) {
            for key in &public_keys {
                if let Err(error) = request.current_requested_source(key) {
                    return ToolCallResult::business_error(source_error(error));
                }
            }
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
        // Explicit `run_routine` requires an already open, registered project
        // and never opens or creates a short index/Routine store.
        let needs_short_sources = !request.uses_served_index()
            && ((mutating && name != "run_routine")
                || matches!(name, "get_routine" | "list_routines"));
        let mut short_sources = Vec::new();
        if needs_short_sources {
            for key in public_keys {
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
        let updates = short_updates.as_ref().unwrap_or(runtime.updates);
        let is_alias = is_alias_target(request);
        let alias_source = if is_alias && short_sources.is_empty() {
            let public = IndexKey::Root(PathBuf::from(&request.target().project_path));
            match self
                .projects()
                .guard_admitted_local_mcp_key(&self.0.lifecycle, request, Some(public))
                .await
            {
                Ok(source) => Some(source),
                Err(error) => return ToolCallResult::business_error(source_error(error)),
            }
        } else {
            None
        };
        let alias_updates = if is_alias {
            // Exactly one source can map for a child-as-root alias under
            // the direct-ready source invariant. Borrow the existing
            // operation guard for scoped structural planning too.
            match alias_source.as_ref().or_else(|| short_sources.first()) {
                Some(source) => Some(updates.with_addressed_source(source)),
                None => {
                    return ToolCallResult::business_error(ToolError::new(
                        "RUNTIME_UNAVAILABLE",
                        "The original addressed source is unavailable",
                    ));
                }
            }
        } else {
            None
        };
        let runtime = MutationRuntime {
            updates: alias_updates.as_ref().unwrap_or(updates),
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
            authority: ToolAuthority::Data(request),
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

    async fn call_prepared_provisioning_tool(
        &self,
        access: &ProjectAccess,
        external: Option<&PreparedLocalMcpClaim>,
        origin: Option<&ManagedAgentOrigin>,
        work: &VersionWork,
        name: &str,
        args: Value,
        short_session: Option<bool>,
    ) -> ToolCallResult {
        let target = origin
            .map(ManagedAgentOrigin::target)
            .or_else(|| external.map(PreparedLocalMcpClaim::target));
        let host = ServerToolHost {
            placement: self,
            authority: ToolAuthority::Provisioning {
                access,
                target,
                origin,
                external,
                work,
                short_session,
            },
            runtime: MutationRuntime {
                index: self.projects().index(),
                updates: self.projects().index_updates(),
                nonces: self.write_nonces(),
            },
            short_sources: None,
            path_change: Mutex::new(None),
        };
        if !provisioning_or_guidance(name) {
            return ToolCallResult::business_error(ToolError::new(
                "MODE_UNAVAILABLE",
                "This call requires an admitted data request",
            ));
        }
        if let Err(error) = host.recheck().await {
            return ToolCallResult::business_error(error);
        }
        // Host tools have no target argument. The explicit Space creator
        // retains the original verified Project (including its Space ID in
        // the request context), not any directory selected by the params.
        let project = target.map(|target| PathBuf::from(&target.project_path));
        let target = target
            .filter(|_| name == "create_space")
            .map(|target| RequestTarget {
                project_path: target.project_path.clone(),
                default_space_id: target.active_space_id.clone(),
                default_space_path: target.active_space_path.clone(),
                routine_caller: origin.and_then(ManagedAgentOrigin::routine),
            });
        let call = Box::pin(svode_tools::dispatch::call_tool(
            &host,
            target.as_ref(),
            name,
            args,
        ));
        match project {
            Some(project) => scope_project(project, work.scope(call)).await,
            None => work.scope(call).await,
        }
    }
}

impl ServerToolHost<'_> {
    fn data_request(&self) -> Result<&AdmittedLocalMcpRequest, ToolError> {
        match self.authority {
            ToolAuthority::Data(request) => Ok(request),
            ToolAuthority::Provisioning { .. } => Err(ToolError::new(
                "MODE_UNAVAILABLE",
                "No admitted data request",
            )),
        }
    }

    fn physical_app_target(
        &self,
        mut target: AppProcessTarget,
    ) -> Result<AppProcessTarget, ToolError> {
        let key = match target.space_id.take() {
            Some(space_id) => IndexKey::Space {
                project: target.project_path.clone(),
                space_id,
            },
            None => IndexKey::Root(target.project_path.clone()),
        };
        let (physical, path) = self
            .data_request()?
            .current_requested_source(&key)
            .map_err(source_error)?;
        if !path_within(&target.owner_path, &path) {
            return Err(AppError::AppProjectNotOpen.into());
        }
        target.project_path = physical.project().to_path_buf();
        target.space_id = svode_core::index::state::IndexRuntimeState::space_id_for_key(&physical);
        Ok(target)
    }

    async fn recheck(&self) -> Result<(), ToolError> {
        match self.authority {
            ToolAuthority::Data(request) => self
                .placement
                .projects()
                .recheck_admitted_managed_invocation(&self.placement.0.lifecycle, request)
                .await
                .map_err(source_error),
            ToolAuthority::Provisioning {
                origin: Some(origin),
                work,
                ..
            } => {
                let current = origin
                    .current_work(self.placement.projects(), &self.placement.0.lifecycle)
                    .await
                    .map_err(|_| {
                        ToolError::new(
                            "AGENT_CALLER_ORIGIN_UNVERIFIED",
                            "The original Agent work is no longer current",
                        )
                    })?;
                if !current.same_work(work) {
                    return Err(ToolError::new(
                        "AGENT_CALLER_ORIGIN_UNVERIFIED",
                        "The original Agent work is no longer current",
                    ));
                }
                Ok(())
            }
            ToolAuthority::Provisioning {
                origin: None,
                external,
                ..
            } => {
                if let Some(claim) = external {
                    // The topology transaction already holds this project's
                    // lifecycle and scan locks. Recheck the retained claim
                    // without acquiring them again or selecting a new one.
                    self.placement
                        .projects()
                        .recheck_local_mcp_claim(claim)
                        .map_err(|error| {
                            ToolError::new("RUNTIME_UNAVAILABLE", error.to_string())
                        })?;
                }
                Ok(())
            }
        }
    }

    async fn prepare_key(&self, key: &IndexKey) -> Result<(), ToolError> {
        let physical = self.physical_index_key(key)?;
        let observation = if let Some(sources) = self.short_sources {
            let source = sources
                .iter()
                .find(|source| source.key() == &physical)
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
                .map_err(|error| source_error_for_key(error, key))?
        } else {
            self.placement
                .projects()
                .prepare_admitted_local_mcp_key(
                    &self.placement.0.lifecycle,
                    self.data_request()?,
                    Some(key.clone()),
                )
                .await
                .map_err(|error| source_error_for_key(error, key))?
        };
        if observation.key != physical {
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
        match self.authority {
            ToolAuthority::Data(_) => !matches!(name, "create_project" | "create_space"),
            ToolAuthority::Provisioning { .. } => provisioning_or_guidance(name),
        }
    }

    fn physical_index_key(&self, key: &IndexKey) -> Result<IndexKey, ToolError> {
        self.data_request()?
            .current_requested_source(key)
            .map(|(key, _)| key)
            .map_err(source_error)
    }

    async fn prepare_index(
        &self,
        project: &Path,
        scope: &KnowledgeScope,
    ) -> Result<IndexFreshness, ToolError> {
        self.recheck().await?;
        let request = self.data_request()?;
        if project != Path::new(&request.target().project_path) {
            return Err(ToolError::new(
                "PROJECT_UNAVAILABLE",
                "The request addresses another project",
            ));
        }
        let public_keys = if !is_alias_target(request) {
            self.runtime
                .index
                .keys_for_scope(request.owner_project(), scope)
                .await?
        } else {
            match scope {
                KnowledgeScope::Project => request.requested_keys(),
                KnowledgeScope::Space { space_id } => vec![match space_id {
                    Some(space_id) => IndexKey::Space {
                        project: project.to_path_buf(),
                        space_id: space_id.clone(),
                    },
                    None => IndexKey::Root(project.to_path_buf()),
                }],
                _ => {
                    return Err(ToolError::new(
                        "INVALID_KNOWLEDGE_SCOPE",
                        "The scope must be public",
                    ));
                }
            }
        };
        let mut keys = Vec::new();
        for key in &public_keys {
            self.prepare_key(key).await?;
            keys.push(self.physical_index_key(key)?);
        }
        let project_diagnostics =
            |mut diagnostics: Vec<svode_core::index::knowledge::KnowledgeDiagnostic>| {
                for diagnostic in &mut diagnostics {
                    if let Some(public) =
                        public_keys
                            .iter()
                            .zip(&keys)
                            .find_map(|(public, physical)| {
                                (svode_core::index::state::IndexRuntimeState::space_id_for_key(
                                    physical,
                                ) == diagnostic.space_id)
                                    .then_some(public)
                            })
                    {
                        diagnostic.space_id =
                            svode_core::index::state::IndexRuntimeState::space_id_for_key(public);
                    }
                }
                diagnostics
            };
        let mut freshness = self.runtime.index.freshness(&keys).await.map_err(|error| {
            svode_core::index::freshness::IndexUnavailable::new(project_diagnostics(
                error.diagnostics,
            ))
        })?;
        freshness.diagnostics = project_diagnostics(freshness.diagnostics);
        Ok(freshness)
    }

    async fn index_pool(&self, key: &IndexKey, space_path: &Path) -> Option<sqlx::SqlitePool> {
        self.recheck().await.ok()?;
        let (key, expected_path) = self
            .data_request()
            .ok()?
            .current_requested_source(key)
            .ok()?;
        if svode_core::system_path::user_facing_path(&expected_path)
            != svode_core::system_path::user_facing_path(space_path)
            || self.runtime.index.dir_for_key(&key).await.ok()? != expected_path
        {
            return None;
        }
        self.runtime.index.existing_pool(&key).await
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
        let request = self.data_request()?;
        let public = Path::new(&request.target().project_path);
        let route_policy = if is_alias_target(request) {
            let (physical, dir) = request
                .current_requested_source(&IndexKey::Root(public.to_path_buf()))
                .map_err(source_error)?;
            let repository = svode_core::git::access::local_repository_root(&dir)?;
            let files = svode_core::storage::routes::managed_attachment_policy_paths(
                &dir.to_string_lossy(),
                Some(&physical.project().to_string_lossy()),
            );
            Some((repository, files))
        } else {
            None
        };
        let mut keys = Vec::new();
        for path in paths {
            let (key, _) = self
                .runtime
                .index
                .resolve(request.owner_project(), path)
                .await?;
            let public_key = request.requested_keys().into_iter().find(|public| {
                self.physical_index_key(public)
                    .is_ok_and(|physical| physical == key)
            });
            let Some(public_key) = public_key else {
                // The core's exact managed-attachment route files belong
                // to the selected source's *actual* Git repository (inline
                // Spaces share it with the root). Their already authorized
                // VersionWork/access is not authority to open a parent pool
                // or to mutate arbitrary parent content.
                if let Some((repository, files)) = &route_policy
                    && files.contains(path)
                    && path.parent().is_some_and(|parent| {
                        parent
                            .canonicalize()
                            .is_ok_and(|parent| &parent == repository)
                    })
                    && !path
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.file_type().is_symlink())
                    && svode_core::git::access::local_repository_root(path)
                        .is_ok_and(|actual| actual == *repository)
                {
                    continue;
                }
                return Err(ToolError::new(
                    "PATH_NOT_ACCESSIBLE",
                    "The mutation touches a source outside the original candidate",
                ));
            };
            if !keys.contains(&public_key) {
                keys.push(public_key);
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
        matches!(self.authority, ToolAuthority::Data(_)).then_some(self)
    }

    fn app_process(&self) -> Option<&dyn AppProcessHost> {
        Some(self)
    }

    fn git_host(&self) -> Option<&dyn svode_core::git::host::GitHost> {
        matches!(self.authority, ToolAuthority::Provisioning { .. })
            .then(|| self.placement.git_service().as_ref() as &dyn svode_core::git::host::GitHost)
    }

    async fn create_project(
        &self,
        request: svode_core::project::root::ProjectCreate,
    ) -> Result<svode_core::project::root::ProjectCreated, ToolError> {
        self.recheck().await?;
        let ToolAuthority::Provisioning { access, .. } = self.authority else {
            return Err(ToolError::new(
                "MODE_UNAVAILABLE",
                "The Project provisioning request was not admitted",
            ));
        };
        access
            .create_project_result::<ToolError>(request, self.recheck())
            .await
    }

    async fn create_space(
        &self,
        request: svode_core::project::space::SpaceCreate,
    ) -> Result<svode_core::project::space::SpaceCreated, ToolError> {
        self.recheck().await?;
        let ToolAuthority::Provisioning {
            target: Some(target),
            external,
            short_session,
            ..
        } = self.authority
        else {
            return Err(ToolError::new(
                "MODE_UNAVAILABLE",
                "The Space provisioning request was not admitted",
            ));
        };
        if svode_core::system_path::user_facing_path(&request.project) != target.project_path {
            return Err(ToolError::new(
                "PROJECT_UNAVAILABLE",
                "The request addresses another project",
            ));
        }
        svode_runtime::spaces::create_space::<ToolError>(
            self.placement,
            self.placement.git_runtime(),
            self.placement.autocommit(),
            request,
            if short_session.is_some() {
                svode_core::project::space::CreationVersioning::Manual
            } else {
                svode_core::project::space::CreationVersioning::ProjectPolicy
            },
            external.filter(|claim| claim.is_ephemeral()),
            self.recheck(),
        )
        .await
    }

    async fn project_created(
        &self,
        _target: Option<&RequestTarget>,
        _created: &svode_core::project::root::ProjectCreated,
    ) -> NextRequests {
        match self.authority {
            ToolAuthority::Provisioning {
                target,
                short_session,
                ..
            } if short_session != Some(false) => {
                NextRequests::KeptProject(target.map(|target| PathBuf::from(&target.project_path)))
            }
            _ => NextRequests::PerCommand,
        }
    }

    fn content_relocating(&self, space: &Path) {
        let Ok(request) = self.data_request() else {
            return;
        };
        let space = svode_core::system_path::user_facing_path(space);
        *self.path_change.lock().unwrap() =
            Some(svode_runtime::navigation::state::path_change_in_project(
                Some(request.owner_project()),
                &space,
            ));
        self.placement
            .publish_signal(&Signal::relocation(space, None));
    }

    fn content_relocated(&self, space: &Path, relocations: &[ContentRelocation]) {
        let Ok(request) = self.data_request() else {
            return;
        };
        for relocation in relocations {
            crate::server::connection::notify_navigation(
                self.placement.signals(),
                svode_runtime::navigation::state::retarget_in_project(
                    Some(request.owner_project()),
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

impl RoutineRunner for ServerToolHost<'_> {
    fn run(
        &self,
        owner: ResolvedRoutineOwner,
        routine_id: String,
        expected_fingerprint: String,
    ) -> Pin<Box<dyn Future<Output = Result<RoutineDispatchResult, ToolError>> + Send + '_>> {
        Box::pin(async move {
            self.recheck().await?;
            let request = self.data_request()?;
            if !request.uses_served_index() || !self.placement.serves(request.owner_project()) {
                return Err(ToolError::new(
                    "PROJECT_UNAVAILABLE",
                    "Routine execution requires an open, registered Svode project on this server.",
                ));
            }
            // Resolve the public owner (including a child-as-root alias) to the
            // exact physical Space proved by this admitted request.
            let (physical_key, physical_space) = request
                .current_requested_source(&owner.index_key)
                .map_err(source_error)?;
            if svode_core::system_path::user_facing_path(&physical_space)
                != svode_core::system_path::user_facing_path(&owner.space_path)
            {
                return Err(ToolError::new(
                    "PROJECT_UNAVAILABLE",
                    "The Routine owner does not match the admitted Space source.",
                ));
            }
            let physical_space_id =
                svode_core::index::state::IndexRuntimeState::space_id_for_key(&physical_key);
            let descriptor = RoutineOwnerDescriptor {
                kind: match owner.descriptor.kind {
                    RoutineOwnerKind::Collection => RoutineOwnerKind::Collection,
                    RoutineOwnerKind::Project | RoutineOwnerKind::Space => {
                        if physical_space_id.is_some() {
                            RoutineOwnerKind::Space
                        } else {
                            RoutineOwnerKind::Project
                        }
                    }
                },
                space_id: physical_space_id.unwrap_or_else(|| "root".to_owned()),
                owner_path: owner.descriptor.owner_path.clone(),
            };
            // Run protected dispatch outside the caller's VersionWork: the new
            // Routine owns its own independent Git turn and Work lifecycle.
            // As in the Interface path, box before entering the task-local
            // scope so it does not carry the full dispatch futures by value.
            let prepare = Box::pin(self.placement.prepare_current_agent_manual_dispatch(
                request,
                &descriptor,
                &routine_id,
                &expected_fingerprint,
            ));
            let prepared = VersionWork::unscoped(prepare)
                .await
                .map_err(manual_dispatch_error)?;
            match prepared {
                PreparedCurrentManualDispatch::NotReady(CurrentRoutineDispatch::Blocked {
                    code,
                    message,
                    current_fingerprint,
                    refusal,
                }) => Ok(RoutineDispatchResult::Blocked {
                    routine_id,
                    code,
                    message,
                    current_fingerprint,
                    refusal,
                }),
                PreparedCurrentManualDispatch::NotReady(
                    CurrentRoutineDispatch::AlreadyRunning(record),
                ) => Ok(RoutineDispatchResult::AlreadyRunning {
                    routine_id: record.routine_id,
                    routine_run_id: record.routine_run_id,
                    launch_id: record.launch_id,
                    agent_session_id: record.agent_session_id,
                    source_session_id: record.source_session_id,
                }),
                PreparedCurrentManualDispatch::NotReady(CurrentRoutineDispatch::Fenced(_)) => {
                    Err(routine_fenced_error())
                }
                PreparedCurrentManualDispatch::Refused {
                    refusal,
                    never_started_cleared,
                } => {
                    if !never_started_cleared {
                        return Err(ToolError::new(
                            "RUNTIME_UNAVAILABLE",
                            "Routine dispatch outcome could not be confirmed.",
                        ));
                    }
                    match refusal {
                        CurrentManualAdmissionRefusal::Ordinary(result) => match *result {
                            RoutineRunAdmitResult::Fenced(_)
                            | RoutineRunAdmitResult::Unsettled(_) => Err(routine_fenced_error()),
                            _ => Err(ToolError::new(
                                "RUNTIME_UNAVAILABLE",
                                "Routine dispatch was refused before launch.",
                            )),
                        },
                        CurrentManualAdmissionRefusal::ClearancePending(_) => {
                            Err(routine_fenced_error())
                        }
                    }
                }
                PreparedCurrentManualDispatch::ScopePrepared(handoff) => {
                    let run = handoff.record().clone();
                    let start = Box::pin(self.placement.start_current_routine_task(handoff));
                    let started = VersionWork::unscoped(start).await.map_err(|error| {
                        ToolError::new("RUNTIME_UNAVAILABLE", error.to_string())
                    })?;
                    match started {
                        CurrentRoutineTaskStart::Accepted { publication, .. } => {
                            let session = publication.session();
                            let agent = AgentId::parse(&session.agent).map_err(|error| {
                                ToolError::new("RUNTIME_UNAVAILABLE", error.to_string())
                            })?;
                            Ok(RoutineDispatchResult::Started {
                                routine_id: run.routine_id,
                                routine_run_id: run.routine_run_id,
                                launch_id: run.launch_id,
                                agent_session_id: svode_runtime::agent_sessions::catalog_session_id(
                                    &agent, session,
                                ),
                                source_session_id: Some(session.session_id.clone()),
                            })
                        }
                        CurrentRoutineTaskStart::Refused(refusal) => {
                            if matches!(
                                refusal.ready_abort,
                                Some(Ok(RoutineRunChangeResult::Applied))
                            ) {
                                let record = refusal.record().clone();
                                Ok(RoutineDispatchResult::Failed {
                                    routine_id: record.routine_id,
                                    routine_run_id: record.routine_run_id,
                                    launch_id: record.launch_id,
                                    agent_session_id: record.agent_session_id,
                                    source_session_id: record.source_session_id,
                                    message: refusal.detail,
                                    refusal: record.launch_refusal,
                                })
                            } else {
                                Err(ToolError::new("RUNTIME_UNAVAILABLE", refusal.detail))
                            }
                        }
                    }
                }
                PreparedCurrentManualDispatch::StartUnconfirmed { record, refusal } => {
                    settled_failed_dispatch(&record).ok_or_else(|| {
                        ToolError::new("RUNTIME_UNAVAILABLE", refusal.error.to_string())
                    })
                }
                PreparedCurrentManualDispatch::Existing(_)
                | PreparedCurrentManualDispatch::NotReady(CurrentRoutineDispatch::Ready(_)) => {
                    Err(ToolError::new(
                        "RUNTIME_UNAVAILABLE",
                        "Routine dispatch did not produce a launch outcome.",
                    ))
                }
            }
        })
    }
}

impl AppProcessHost for ServerToolHost<'_> {
    fn project_open<'a>(
        &'a self,
        project: &'a Path,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let Ok(request) = self.data_request() else {
                return false;
            };
            self.recheck().await.is_ok()
                && project == Path::new(&request.target().project_path)
                && request.uses_served_index()
                && self.placement.serves(request.owner_project())
        })
    }

    fn retained_app<'a>(
        &'a self,
        project: &'a Path,
        owner: &'a Path,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let Ok(request) = self.data_request() else {
                return false;
            };
            self.recheck().await.is_ok()
                && project == Path::new(&request.target().project_path)
                && request.requested_keys().iter().any(|key| {
                    request
                        .current_requested_source(key)
                        .is_ok_and(|(_, path)| path_within(owner, &path))
                })
                && self
                    .placement
                    .projects()
                    .apps()
                    .retained_app(request.owner_project(), owner)
        })
    }

    fn status(
        &self,
        target: AppProcessTarget,
    ) -> Pin<Box<dyn Future<Output = Result<AppProcessReport, ToolError>> + Send + '_>> {
        Box::pin(async move {
            if !self.project_open(&target.project_path).await
                && !self
                    .retained_app(&target.project_path, &target.owner_path)
                    .await
            {
                return Err(AppError::AppProjectNotOpen.into());
            }
            let target = self.physical_app_target(target)?;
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
            if !self.project_open(&target.project_path).await
                && (action != AppProcessAction::Stop
                    || !self
                        .retained_app(&target.project_path, &target.owner_path)
                        .await)
            {
                return Err(AppError::AppProjectNotOpen.into());
            }
            let target = self.physical_app_target(target)?;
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

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ProjectPlacement {
    /// The actual server's prepared native Agent route. It authenticates
    /// the original accepted producer and binds the existing R2 Agent
    /// group to its exact ToolHost. No ordinary startup caller selects
    /// this route until all parity and cutover gates are satisfied.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "prepared native Agent route; cutover pending")
    )]
    pub(super) async fn serve_prepared_agent(
        &self,
        accepted: svode_runtime::local::AcceptedAgent,
        access: ProjectAccess,
    ) -> Result<(), svode_runtime::channel::ChannelError> {
        use svode_runtime::ChannelRegistry;
        use svode_runtime::channel::RequestAddress;
        // Freeze on the exact serving lifetime, not a late candidate cut
        // from an older/pool-shared/native process.
        let placement = self.clone();
        accepted
            .serve_prepared(env!("CARGO_PKG_VERSION"), move |accepted| async move {
                let bound = placement
                    .projects()
                    .bind_managed_agent_origin(
                        accepted,
                        &placement.0.lifecycle,
                        placement.agents().runtime(),
                        placement.terminals(),
                    )
                    .await
                    .ok();
                let address = bound.as_ref().map(|origin| origin.project().clone());
                let registry = match bound {
                    Some(origin) => {
                        let project = origin.project().clone();
                        let target = origin.target().clone();
                        placement.agent_tool_registry(
                            AgentCallAuthority::Native(std::sync::Arc::new(origin)),
                            Some(target),
                            access,
                            Some(project),
                        )
                    }
                    None => ChannelRegistry::refused_agent_origin(),
                };
                let may_serve =
                    move |_: &svode_runtime::Connection,
                          request: &RequestAddress,
                          _: &svode_core::project::registry::RegistryEntry| {
                        match request {
                            RequestAddress::Project { project } => {
                                address.as_ref() == Some(project)
                            }
                            _ => false,
                        }
                    };
                (registry, may_serve)
            })
            .await
    }
}

#[derive(Clone)]
enum AgentCallAuthority {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Native(std::sync::Arc<ManagedAgentOrigin>),
    Token(std::sync::Arc<str>),
    External,
    ShortTopology {
        session: bool,
        frozen: Option<FrozenToolTarget>,
    },
}

impl ProjectPlacement {
    /// New contextual Agent route, prepared without changing the default
    /// serving path. An invalid nonempty token is never treated as external.
    pub(in crate::server) async fn serve_contextual_prepared_agent(
        &self,
        accepted: svode_runtime::local::AcceptedAgent,
        access: ProjectAccess,
    ) -> Result<(), svode_runtime::channel::ChannelError> {
        use svode_runtime::ChannelRegistry;
        let proved_owner = self
            .projects()
            .accepts_contextual_agent(&accepted, &self.0.lifecycle);
        let placement = self.clone();
        accepted
            .serve_contextual(env!("CARGO_PKG_VERSION"), move |context| async move {
                if !proved_owner {
                    return ChannelRegistry::refused_agent_origin();
                }
                if let Some(token) = context.managed_token.filter(|token| !token.is_empty()) {
                    let token: std::sync::Arc<str> = token.into();
                    if context.short_topology.is_some() {
                        return ChannelRegistry::refused_agent_origin();
                    }
                    if !placement.agents().runtime().is_live_managed_token(&token)
                        && !placement.projects().has_current_managed_pty_token(
                            &placement.0.lifecycle,
                            placement.terminals(),
                            &token,
                        )
                    {
                        return ChannelRegistry::refused_agent_origin();
                    }
                    return placement.agent_tool_registry(
                        AgentCallAuthority::Token(token),
                        None,
                        access,
                        None,
                    );
                }
                if let Some(short) = context.short_topology {
                    let target = short.target;
                    let verified = tokio::task::spawn_blocking(move || {
                        let frozen = target.as_ref().map(|target| {
                            FrozenToolTarget::new(RequestTarget {
                                project_path: target.project_path.clone(),
                                default_space_id: target.active_space_id.clone(),
                                default_space_path: target.active_space_path.clone(),
                                routine_caller: None,
                            })
                        }).transpose()?;
                        Ok::<_, ToolError>((target, frozen))
                    }).await;
                    return match verified {
                        Ok(Ok((target, frozen))) => placement.agent_tool_registry(
                            AgentCallAuthority::ShortTopology { session: short.session, frozen },
                            target,
                            access,
                            None,
                        ),
                        _ => ChannelRegistry::refused_agent_context(
                            svode_runtime::RuntimeError::Operation {
                                code: "PROJECT_UNAVAILABLE".into(),
                                evidence: json!({"message":"The caller's frozen project or Space is no longer available."}),
                            },
                        ),
                    };
                }
                let active = placement
                    .projects()
                    .current_local_mcp_active_context()
                    .await;
                let config = placement.identity().config_dir().to_owned();
                let target = tokio::task::spawn_blocking(move || {
                    resolve_context(
                        Some(&config),
                        CallerPaths::from_text(
                            context.project_path.as_deref(),
                            context.caller_cwd.as_deref(),
                        ),
                        || active,
                    )
                })
                .await;
                match target {
                    Ok(Ok(target)) => placement.agent_tool_registry(
                        AgentCallAuthority::External,
                        target,
                        access,
                        None,
                    ),
                    Ok(Err(error)) => {
                        let error = ToolError::from(error);
                        ChannelRegistry::refused_agent_context(
                            svode_runtime::RuntimeError::Operation {
                                code: error.code,
                                evidence: json!({"message":error.message}),
                            },
                        )
                    }
                    Err(_) => ChannelRegistry::refused_agent_context(
                        svode_runtime::RuntimeError::RuntimeUnavailable,
                    ),
                }
            })
            .await
    }

    fn agent_tool_registry(
        &self,
        authority: AgentCallAuthority,
        target: Option<ActiveProjectContext>,
        access: ProjectAccess,
        legacy_address: Option<svode_runtime::identity::ProjectAddress>,
    ) -> svode_runtime::ChannelRegistry {
        use svode_runtime::channel::ResolvedAddress;
        use svode_runtime::{ChannelCapability, ChannelRegistry, RuntimeError};
        let managed = matches!(&authority, AgentCallAuthority::Token(_));
        let root = target
            .as_ref()
            .map(|target| PathBuf::from(&target.project_path));
        let owner = self.clone();
        let short_session = match authority {
            AgentCallAuthority::ShortTopology { session, .. } => Some(session),
            _ => None,
        };
        let group = ChannelCapability::bind_prepared_agent_tools(
            |name| short_session.is_none() || is_topology_tool(name),
            move |name, params, address| {
                let owner = owner.clone();
                let authority = authority.clone();
                let target = target.clone();
                let access = access.clone();
                async move {
                    let addressed = match address {
                        ResolvedAddress::Host => !svode_tools::dispatch::requires_project(&name),
                        ResolvedAddress::Project(root) => {
                            svode_tools::dispatch::requires_project(&name)
                                && target
                                    .as_ref()
                                    .is_some_and(|target| root == Path::new(&target.project_path))
                        }
                        ResolvedAddress::ManagedAgentProject => {
                            matches!(&authority, AgentCallAuthority::Token(_))
                                && svode_tools::dispatch::requires_project(&name)
                        }
                        ResolvedAddress::Space { .. } => false,
                    };
                    if !addressed {
                        return Err(RuntimeError::AddressDenied);
                    }
                    let frozen = match &authority {
                        AgentCallAuthority::ShortTopology { frozen, .. } => frozen.clone(),
                        _ => None,
                    };
                    let origin = match authority {
                        #[cfg(any(target_os = "macos", target_os = "linux"))]
                        AgentCallAuthority::Native(origin) => Some((*origin).clone()),
                        AgentCallAuthority::Token(token) => Some(
                            owner
                                .projects()
                                .bind_managed_token_origin(
                                    token,
                                    &owner.0.lifecycle,
                                    owner.agents().runtime(),
                                    owner.terminals(),
                                )
                                .await?,
                        ),
                        AgentCallAuthority::External | AgentCallAuthority::ShortTopology { .. } => {
                            None
                        }
                    };
                    if let Some(origin) = origin.as_ref()
                        && target.as_ref().is_some_and(|target| !{
                            target.project_path == origin.target().project_path
                                && target.active_space_id == origin.target().active_space_id
                                && target.active_space_path == origin.target().active_space_path
                        })
                    {
                        return Err(RuntimeError::Operation {
                            code: "AGENT_CALLER_ORIGIN_UNVERIFIED".into(),
                            evidence: json!({"message":"The original Agent source is no longer current."}),
                        });
                    }
                    let target = origin
                        .as_ref()
                        .map(|origin| origin.target().clone())
                        .or(target);
                    let work = match &origin {
                        Some(origin) => {
                            origin
                                .current_work(owner.projects(), &owner.0.lifecycle)
                                .await?
                        }
                        None => owner.git_runtime().version_work(
                            svode_core::git::version_context::AuthorSource::GitConfig,
                        ),
                    };
                    let unavailable = |error: &dyn std::fmt::Display| RuntimeError::Operation {
                        code: "RUNTIME_UNAVAILABLE".into(),
                        evidence: json!({"message":error.to_string()}),
                    };
                    if provisioning_or_guidance(&name) {
                        // The existing topology owner uses the same work
                        // fence and does not hold a blocking short session.
                        use svode_runtime::channel::RequestAddress;
                        use svode_runtime::lifecycle::Work;
                        let external = match (&origin, &target) {
                            (None, Some(target)) => Some(Arc::new(
                                owner
                                    .projects()
                                    .prepare_local_mcp_claim(target)
                                    .await
                                    .map_err(|error| unavailable(&error))?,
                            )),
                            _ => None,
                        };
                        if let Some(frozen) = frozen {
                            frozen.current().map_err(|error| RuntimeError::Operation {
                                code: error.code,
                                evidence: json!({"message":error.message}),
                            })?;
                        }
                        let lifecycle = &owner.0.lifecycle;
                        let admitted = match (name.as_str(), &origin) {
                            ("create_project", _) => Some(lifecycle.admit(Work::Operation {
                                operation: name.clone(),
                                address: RequestAddress::Host,
                            })?),
                            ("create_space", Some(origin)) => {
                                Some(lifecycle.admit(Work::Operation {
                                    operation: name.clone(),
                                    address: RequestAddress::Project {
                                        project: origin.project().clone(),
                                    },
                                })?)
                            }
                            ("create_space", None) => Some(
                                lifecycle
                                    .admit_local_mcp_space_creation(
                                        owner.projects(),
                                        external.clone().ok_or(RuntimeError::AddressDenied)?,
                                    )
                                    .map_err(|error| match error {
                                        ProtectedSessionError::Work(error) => error,
                                        error => unavailable(&error),
                                    })?,
                            ),
                            _ => None,
                        };
                        let task = tokio::spawn(async move {
                            let _admitted = admitted;
                            owner
                                .call_prepared_provisioning_tool(
                                    &access,
                                    external.as_deref(),
                                    origin.as_ref(),
                                    &work,
                                    &name,
                                    Value::Object(params),
                                    short_session,
                                )
                                .await
                        });
                        let result = task
                            .await
                            .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                        return serde_json::to_value(result)
                            .map_err(|_| RuntimeError::OperationOutcomeUnknown);
                    }
                    let target = target.as_ref().ok_or(RuntimeError::AddressDenied)?;
                    let claim = owner
                        .projects()
                        .prepare_local_mcp_claim(target)
                        .await
                        .map_err(|error| unavailable(&error))?;
                    let prepared = owner
                        .prepare_local_mcp_request(claim)
                        .await
                        .map_err(|error| unavailable(&error))?;
                    if let Some(ref origin) = origin {
                        origin
                            .current_work(owner.projects(), &owner.0.lifecycle)
                            .await?;
                    }
                    let mut request = owner
                        .admit_local_mcp_request(prepared)
                        .await
                        .map_err(|error| unavailable(&error))?;
                    let routine = origin.as_ref().and_then(ManagedAgentOrigin::routine);
                    let work = match origin {
                        Some(origin) => {
                            owner
                                .projects()
                                .bind_admitted_managed_agent(
                                    &owner.0.lifecycle,
                                    &mut request,
                                    origin,
                                )
                                .await?
                        }
                        None => work,
                    };
                    // The same admitted request stays with its actual
                    // source outcome even when the client disconnects.
                    let task = tokio::spawn(async move {
                        owner
                            .call_admitted_local_tool(
                                &request,
                                routine,
                                Some(&work),
                                &name,
                                Value::Object(params),
                            )
                            .await
                    });
                    let result = task
                        .await
                        .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                    serde_json::to_value(result).map_err(|_| RuntimeError::OperationOutcomeUnknown)
                }
            },
        );
        match legacy_address {
            Some(project) => ChannelRegistry::new(group).with_agent_project(project),
            None if managed => ChannelRegistry::new(group)
                .with_managed_agent_target(self.identity().identity().machine.id),
            None => ChannelRegistry::new(group)
                .with_agent_local_target(self.identity().identity().machine.id, root),
        }
    }
}
