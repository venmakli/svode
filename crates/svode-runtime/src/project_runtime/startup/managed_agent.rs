//! The actual accepted native producer is the only authority of a managed
//! Agent connection. Keep just the frozen weak publication and source.

use super::*;
use crate::agent_sessions::operations_host::AcceptedExclusiveTurn;
use crate::local::AcceptedAgent;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::local::AcceptedNativeCandidate;
use crate::mcp::context::ActiveProjectContext;
use crate::routine_execution::boot_witness::RoutinePromptProducer;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::terminal::AcceptedTerminalPublication;
use crate::terminal::{CurrentManagedPty, PreparedTerminalHost, TerminalManager};
use svode_agents::AgentRuntime;
use svode_core::git::{version_context::VersionWork, versions::turns};
use svode_tools::host::RoutineCaller;

#[derive(Clone)]
enum FrozenProducer {
    Ordinary(AcceptedExclusiveTurn),
    Routine(Arc<RoutinePromptProducer>),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Terminal(AcceptedTerminalPublication),
    ManagedPty(CurrentManagedPty),
}

impl FrozenProducer {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn from_candidate(candidate: AcceptedNativeCandidate<'_>) -> Self {
        match candidate {
            AcceptedNativeCandidate::Ordinary(value) => Self::Ordinary(value.clone()),
            AcceptedNativeCandidate::Routine(value) => Self::Routine(Arc::new(value.clone())),
            AcceptedNativeCandidate::Terminal(value) => Self::Terminal(value.clone()),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn matches(&self, candidate: AcceptedNativeCandidate<'_>) -> bool {
        match (self, candidate) {
            (Self::Ordinary(a), AcceptedNativeCandidate::Ordinary(b)) => a.same_publication(b),
            (Self::Routine(a), AcceptedNativeCandidate::Routine(b)) => a.same_publication(b),
            (Self::Terminal(a), AcceptedNativeCandidate::Terminal(b)) => a.same_publication(b),
            _ => false,
        }
    }

    fn same_producer(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ordinary(a), Self::Ordinary(b)) => a.same_publication(b),
            (Self::Routine(a), Self::Routine(b)) => a.same_publication(b),
            (Self::ManagedPty(a), Self::ManagedPty(b)) => a == b,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            (Self::Terminal(a), Self::Terminal(b)) => a.same_publication(b),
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
            Self::ManagedPty(publication) => Some((
                publication.project.clone(),
                publication.space_id.clone(),
                None,
                turns::work_for_turn_at(
                    &format!("terminal:{}", publication.pty_id),
                    Path::new(&publication.cwd),
                )?,
            )),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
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
    proof: ManagedProof,
    producer: FrozenProducer,
    project: ProjectAddress,
    target: ActiveProjectContext,
    routine: Option<RoutineCaller>,
    agents: AgentRuntime,
    terminals: TerminalManager,
}

#[derive(Clone)]
enum ManagedProof {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Native(Arc<AcceptedAgent>),
    Token(Arc<str>),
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
    pub fn supports_managed_agent_tokens(&self, lifecycle: &Lifecycle) -> bool {
        self.startup
            .as_ref()
            .is_some_and(|gate| lifecycle.has_startup_gate(gate))
    }

    pub fn admit_managed_ordinary_turn(
        &self,
        lifecycle: &Lifecycle,
        project: &Path,
        cwd: &Path,
        agent: &str,
        session: Option<&svode_agents::identity::SessionKey>,
    ) -> Result<crate::agent_sessions::operations_host::ManagedTurnAdmission, RuntimeError> {
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(unverified)?;
        let held = self
            .hold_project(project)
            .ok_or(RuntimeError::AddressDenied)?;
        if !held.belongs_to(self, project) {
            return Err(RuntimeError::AddressDenied);
        }
        let registered = registry::find_by_path(gate.host.config_dir(), project)
            .map_err(|_| RuntimeError::AddressDenied)?;
        let address = gate.host.local_project_address(registered.id);
        let work = lifecycle.admit_in_project(
            Work::AgentTurn {
                agent: agent.to_owned(),
                session: session.cloned(),
                cwd: cwd.to_owned(),
            },
            Some(address),
        )?;
        let claim = held.lease().clone();
        gate.host
            .observe_accepted_agent_work(lifecycle, &gate.owner, &work, &claim)?;
        Ok(
            crate::agent_sessions::operations_host::ManagedTurnAdmission {
                identity: gate.host.clone(),
                owner: gate.owner.clone(),
                lifecycle: lifecycle.clone(),
                work,
                claim,
            },
        )
    }

    pub fn has_current_managed_pty_token(
        &self,
        lifecycle: &Lifecycle,
        terminals: &TerminalManager,
        token: &str,
    ) -> bool {
        self.startup.as_ref().is_some_and(|gate| {
            lifecycle.has_startup_gate(gate)
                && terminals
                    .current_managed_pty(
                        token,
                        PreparedTerminalHost::new(&gate.host, &gate.owner, self, lifecycle),
                    )
                    .is_some()
        })
    }

    pub fn accepts_contextual_agent(
        &self,
        accepted: &AcceptedAgent,
        lifecycle: &Lifecycle,
    ) -> bool {
        self.startup.as_ref().is_some_and(|gate| {
            lifecycle.has_startup_gate(gate)
                && accepted.matches_prepared_owner(&gate.host, lifecycle, &gate.owner)
        })
    }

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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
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
            proof: ManagedProof::Native(accepted),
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

    /// Each invocation observes the current publication of the exact
    /// runtime-issued connection token. The connection itself does not
    /// retain a Work across the idle interval between calls.
    pub async fn bind_managed_token_origin(
        &self,
        token: Arc<str>,
        lifecycle: &Lifecycle,
        agents: &AgentRuntime,
        terminals: &TerminalManager,
    ) -> Result<ManagedAgentOrigin, RuntimeError> {
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(unverified)?;
        let producer = self
            .current_token_producer(lifecycle, agents, terminals, &token)
            .await?;
        let (project, space, routine, _) = producer
            .current_source(lifecycle)
            .await
            .ok_or_else(unverified)?;
        let target = exact_target(&gate.host, &project, space.as_deref())?;
        let origin = ManagedAgentOrigin {
            proof: ManagedProof::Token(token),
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

    async fn current_token_producer(
        &self,
        lifecycle: &Lifecycle,
        agents: &AgentRuntime,
        terminals: &TerminalManager,
        token: &str,
    ) -> Result<FrozenProducer, RuntimeError> {
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(unverified)?;
        let mut matched = Vec::new();
        for publication in lifecycle.accepted_exclusive_turns() {
            let canonical = publication.canonical();
            if !canonical.matches_managed_token(agents, token) {
                continue;
            }
            let root = gate
                .host
                .resolve_project(canonical.work().project())
                .map_err(|_| unverified())?;
            let root = Path::new(&root.path)
                .canonicalize()
                .map_err(|_| unverified())?;
            let claim = self.hold_project(&root).ok_or_else(unverified)?;
            if !claim.belongs_to(self, &root)
                || !lifecycle.matches_exclusive_publication(&publication)
            {
                return Err(unverified());
            }
            canonical
                .validate(&gate.host, lifecycle, &gate.owner, claim.lease(), agents)
                .map_err(|_| unverified())?;
            matched.push(FrozenProducer::Ordinary(publication));
        }
        for publication in lifecycle.accepted_routine_prompts() {
            if !publication.matches_managed_token(agents, token) {
                continue;
            }
            let (custody, claim) = lifecycle
                .current_routine_custody(&publication)
                .ok_or_else(unverified)?;
            let custody = custody.lock().await;
            publication
                .validate(&custody.execution, &gate.host, &gate.owner, &claim, self)
                .await
                .map_err(|_| unverified())?;
            matched.push(FrozenProducer::Routine(Arc::new(publication)));
        }
        if let Some(terminal) = terminals.current_managed_pty(
            token,
            PreparedTerminalHost::new(&gate.host, &gate.owner, self, lifecycle),
        ) {
            matched.push(FrozenProducer::ManagedPty(terminal));
        }
        if matched.len() != 1 {
            return Err(unverified());
        }
        Ok(matched.pop().expect("one matched producer"))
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
            let matches = match &self.proof {
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                ManagedProof::Native(accepted) => {
                    let current = runtime
                        .classify_automatic_agent_origin(
                            accepted,
                            lifecycle,
                            &self.agents,
                            &self.terminals,
                        )
                        .await?;
                    self.producer.matches(current)
                }
                ManagedProof::Token(token) => {
                    let current = runtime
                        .current_token_producer(lifecycle, &self.agents, &self.terminals, token)
                        .await?;
                    self.producer.same_producer(&current)
                }
            };
            matches.then_some(()).ok_or_else(unverified)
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
