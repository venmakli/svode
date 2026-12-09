//! The actual accepted native producer is the only authority of a managed
//! Agent connection. Keep just the frozen weak publication and source.

use super::*;
use crate::agent_sessions::operations_host::AcceptedExclusiveTurn;
use crate::local::{AcceptedAgent, AcceptedNativeCandidate};
use crate::mcp::context::ActiveProjectContext;
use crate::routine_execution::boot_witness::RoutinePromptProducer;
use crate::terminal::{AcceptedTerminalPublication, TerminalManager};
use svode_agents::AgentRuntime;
use svode_core::git::{version_context::VersionWork, versions::turns};
use svode_tools::host::RoutineCaller;

#[derive(Clone)]
enum FrozenProducer {
    Ordinary(AcceptedExclusiveTurn),
    Routine(Arc<RoutinePromptProducer>),
    Terminal(AcceptedTerminalPublication),
}

impl FrozenProducer {
    fn from_candidate(candidate: AcceptedNativeCandidate<'_>) -> Self {
        match candidate {
            AcceptedNativeCandidate::Ordinary(value) => Self::Ordinary(value.clone()),
            AcceptedNativeCandidate::Routine(value) => Self::Routine(Arc::new(value.clone())),
            AcceptedNativeCandidate::Terminal(value) => Self::Terminal(value.clone()),
        }
    }

    fn matches(&self, candidate: AcceptedNativeCandidate<'_>) -> bool {
        match (self, candidate) {
            (Self::Ordinary(a), AcceptedNativeCandidate::Ordinary(b)) => a.same_publication(b),
            (Self::Routine(a), AcceptedNativeCandidate::Routine(b)) => a.same_publication(b),
            (Self::Terminal(a), AcceptedNativeCandidate::Terminal(b)) => a.same_publication(b),
            _ => false,
        }
    }

    async fn current_source(
        &self,
        lifecycle: &Lifecycle,
    ) -> Option<(
        ProjectAddress,
        Option<String>,
        Option<RoutineCaller>,
        VersionWork,
    )> {
        match self {
            Self::Ordinary(publication) => {
                let accepted = publication.canonical();
                let source = accepted.work();
                let key = format!("acp:{}:{}", accepted.session().agent, accepted.turn_id());
                let Work::AgentTurn { cwd, .. } = source.work() else {
                    return None;
                };
                Some((
                    source.project().clone(),
                    source.space_id().map(str::to_owned),
                    None,
                    turns::work_for_turn_at(&key, cwd)?,
                ))
            }
            Self::Routine(publication) => {
                let (custody, _) = lifecycle.current_routine_custody(publication)?;
                let custody = custody.lock().await;
                let source = custody.execution.accepted_agent_work();
                Some((
                    source.project().clone(),
                    source.space_id().map(str::to_owned),
                    Some(RoutineCaller::Launch {
                        routine_run_id: publication.scope().routine_run_id.clone(),
                        launch_id: publication.scope().launch_id.clone(),
                    }),
                    custody.version_work.clone()?,
                ))
            }
            Self::Terminal(publication) => {
                let command = publication.command();
                let facts = command.facts()?;
                Some((
                    facts.project,
                    facts.space_id,
                    None,
                    turns::work_for_turn_at(
                        &format!("terminal:{}", command.pty_id()),
                        Path::new(&facts.cwd),
                    )?,
                ))
            }
        }
    }
}

/// The frozen native producer of this exact accepted stream. No strong
/// Work/VersionWork or project lease is held by the connection. Each
/// request must re-observe them from the original current owner.
#[derive(Clone)]
pub struct ManagedAgentOrigin {
    accepted: Arc<AcceptedAgent>,
    producer: FrozenProducer,
    project: ProjectAddress,
    target: ActiveProjectContext,
    routine: Option<RoutineCaller>,
    agents: AgentRuntime,
    terminals: TerminalManager,
}

fn unverified() -> RuntimeError {
    RuntimeError::operation(
        "AGENT_CALLER_ORIGIN_UNVERIFIED",
        serde_json::json!({"message": "The origin of this automatic Agent call could not be verified."}),
    )
}

fn exact_target(
    host: &RuntimeHost,
    project: &ProjectAddress,
    space: Option<&str>,
) -> Result<ActiveProjectContext, RuntimeError> {
    let target = host
        .resolve_space(project, space)
        .map_err(|_| unverified())?;
    let root = target
        .project_path
        .canonicalize()
        .map_err(|_| unverified())?;
    let path = target.space_path.canonicalize().map_err(|_| unverified())?;
    Ok(ActiveProjectContext {
        project_path: svode_core::system_path::user_facing_path(&root),
        active_space_id: target.space_id,
        active_space_path: svode_core::system_path::user_facing_path(&path),
    })
}

impl ProjectRuntime {
    /// Bind the same frozen native caller to the actual admitted short
    /// request before any index or ToolHost operation. This extends the
    /// existing request source guard, not a second Work or executor.
    pub async fn bind_admitted_managed_agent(
        &self,
        lifecycle: &Lifecycle,
        request: &mut crate::project_sessions::AdmittedLocalMcpRequest,
        origin: ManagedAgentOrigin,
    ) -> Result<VersionWork, RuntimeError> {
        if request.managed_origin().is_some()
            || request.target().project_path != origin.target.project_path
            || request.target().active_space_id != origin.target.active_space_id
            || request.target().active_space_path != origin.target.active_space_path
        {
            return Err(unverified());
        }
        let work = origin.current_work(self, lifecycle).await?;
        request.bind_managed_origin(origin, work.clone());
        self.recheck_admitted_managed_invocation(lifecycle, request)
            .await
            .map_err(|_| unverified())?;
        Ok(work)
    }

    /// Recheck the native caller at invocation/pre-effect boundaries. Once
    /// the source phase is admitted, its existing short Work and physical
    /// guards remain the owner of the actual outcome and rollback. A reader
    /// disconnect cannot revoke that already accepted source custody.
    pub async fn recheck_admitted_managed_invocation(
        &self,
        lifecycle: &Lifecycle,
        request: &crate::project_sessions::AdmittedLocalMcpRequest,
    ) -> Result<(), crate::project_sessions::ProtectedSessionError> {
        use crate::project_sessions::ProtectedSessionError;
        if let Some((origin, work)) = request.managed_origin() {
            origin
                .recheck_work(self, lifecycle, work)
                .await
                .map_err(ProtectedSessionError::Work)?;
        }
        self.recheck_admitted_local_mcp_request(lifecycle, request)
            .await?;
        if let Some((origin, work)) = request.managed_origin() {
            origin
                .recheck_work(self, lifecycle, work)
                .await
                .map_err(ProtectedSessionError::Work)?;
        }
        Ok(())
    }

    /// Freeze exactly one positive native candidate at the actual accept.
    /// Any subsequent transition to a different publication is a refusal.
    pub async fn bind_managed_agent_origin(
        &self,
        accepted: Arc<AcceptedAgent>,
        lifecycle: &Lifecycle,
        agents: &AgentRuntime,
        terminals: &TerminalManager,
    ) -> Result<ManagedAgentOrigin, RuntimeError> {
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(unverified)?;
        let producer = FrozenProducer::from_candidate(
            self.classify_automatic_agent_origin(&accepted, lifecycle, agents, terminals)
                .await?,
        );
        let (project, space, routine, _) = producer
            .current_source(lifecycle)
            .await
            .ok_or_else(unverified)?;
        let target = exact_target(&gate.host, &project, space.as_deref())?;
        let origin = ManagedAgentOrigin {
            accepted,
            producer,
            project,
            target,
            routine,
            agents: agents.clone(),
            terminals: terminals.clone(),
        };
        origin.current_work(self, lifecycle).await?;
        Ok(origin)
    }
}

impl ManagedAgentOrigin {
    pub fn project(&self) -> &ProjectAddress {
        &self.project
    }
    pub fn target(&self) -> &ActiveProjectContext {
        &self.target
    }
    pub fn routine(&self) -> Option<RoutineCaller> {
        self.routine.clone()
    }

    pub(crate) async fn recheck_work(
        &self,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
        original: &VersionWork,
    ) -> Result<(), RuntimeError> {
        let current = self.current_work(runtime, lifecycle).await?;
        current
            .same_work(original)
            .then_some(())
            .ok_or_else(unverified)
    }

    /// Use the exact original native publication and its current existing
    /// Git owner. A lost turn/custody never synthesizes GitConfig authority.
    pub async fn current_work(
        &self,
        runtime: &ProjectRuntime,
        lifecycle: &Lifecycle,
    ) -> Result<VersionWork, RuntimeError> {
        let gate = runtime
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(unverified)?;
        let classify = async || {
            let current = runtime
                .classify_automatic_agent_origin(
                    &self.accepted,
                    lifecycle,
                    &self.agents,
                    &self.terminals,
                )
                .await?;
            self.producer
                .matches(current)
                .then_some(())
                .ok_or_else(unverified)
        };
        classify().await?;
        let (project, space, routine, work) = self
            .producer
            .current_source(lifecycle)
            .await
            .ok_or_else(unverified)?;
        let target = exact_target(&gate.host, &project, space.as_deref())?;
        if project != self.project
            || routine != self.routine
            || target.project_path != self.target.project_path
            || target.active_space_id != self.target.active_space_id
            || target.active_space_path != self.target.active_space_path
        {
            return Err(unverified());
        }
        classify().await?;
        Ok(work)
    }
}
