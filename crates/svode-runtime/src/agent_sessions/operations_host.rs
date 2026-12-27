//! Shared connections, activity and catalogue calls. The placement supplies
//! its own client's holds and any observations from managed terminals.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use svode_agents::activity::{DetailOutcome, MediaOutcome};
use svode_agents::adapters::LaunchUnavailable;
use svode_agents::drafts::AgentDeclaration;
use svode_agents::host::AgentSetupHost;
use svode_agents::host::session_types::{DraftAgent, OpenIntent, SessionOpening};
use svode_agents::host::sessions::{
    AgentClientId, AgentSessionHost, FirstPromptObserver, SessionStart,
};
use svode_agents::identity::SessionKey;
use svode_agents::interaction::{AnswerOutcome, InteractionAnswer};
use svode_agents::prompt::{PromptAdmission, PromptPart};
use svode_agents::turns::{TurnHold, TurnMark};
use svode_agents::{
    AgentCheck, AgentRuntime, AgentRuntimeError, CanonicalPromptAcceptance, SessionTurnWitness,
    SettingValue,
};
use svode_core::agent_adapters::AgentId;

use crate::ChannelCallContext;
use crate::error::AppError;
use crate::identity::{AcceptedHostWorkWitness, RuntimeHost};
use crate::lifecycle::{Lifecycle, Work, WorkLease};
use crate::local::{LocalOwner, ProjectLease};
use crate::stream::Stream;
use svode_protocol::RuntimeError;

use super::catalog::{AgentSession, AgentSessionsHotStatusResult, AgentSessionsListResult};
use super::origins::begin_accepted_work_origin;
use super::{
    AgentRuntimeOperations, AgentSessionCatalog, AgentSessionsOperations, CatalogTerminals,
    RoutineCatalogTarget, StartedSession, begin_session_origin, catalog_session_id,
    normalize_project_path,
};

/// The existing host's exact physical claim and ordinary Work admission.
pub struct ManagedTurnAdmission {
    pub identity: Arc<RuntimeHost>,
    pub owner: LocalOwner,
    pub lifecycle: Lifecycle,
    pub work: WorkLease,
    pub claim: ProjectLease,
}

pub trait AgentHost: Sync + Send + Sized + 'static {
    fn queue_caller(&self) -> super::queue::QueueCaller {
        super::queue::QueueCaller {
            identity: self.identity_host().identity().owner(),
            local: true,
        }
    }
    fn queue_consumer(&self) -> &str {
        ""
    }
    fn queue_worker(&self, _caller: super::queue::QueueCaller) -> Option<Self> {
        None
    }
    fn queue_hold(&self, _project: &Path) -> Option<TurnHold> {
        None
    }
    fn queue_version(&self) -> Option<svode_core::git::version_context::VersionWork> {
        None
    }

    fn claim_managed_turn(
        &self,
        _cwd: &Path,
        _project: Option<&Path>,
        _agent: &str,
        _session: Option<&SessionKey>,
    ) -> impl Future<Output = Result<Option<ManagedTurnAdmission>, RuntimeError>> + Send {
        std::future::ready(Ok(None))
    }

    fn identity_host(&self) -> &RuntimeHost;
    fn sessions(&self) -> &Arc<AgentSessionHost>;
    fn setup(&self) -> &AgentSetupHost;
    fn session_catalog(&self) -> AgentSessionCatalog;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn routine_catalog_target(
        &self,
        _project: &Path,
        _target: &RoutineCatalogTarget,
        _context: Option<&ChannelCallContext>,
    ) -> impl Future<
        Output = Result<(SessionKey, crate::project_runtime::RoutineCatalogReadSource), AppError>,
    > + Send {
        std::future::ready(Err(AppError::RuntimeCapabilityUnavailable))
    }
    fn catalog_terminals(&self) -> Option<Arc<dyn CatalogTerminals>>;
    fn agent_client(&self) -> AgentClientId;
    fn activity_stream(&self) -> Option<Stream>;
    fn claim_turn(
        &self,
        cwd: &Path,
        project: Option<&Path>,
        agent: &str,
        session: Option<&SessionKey>,
    ) -> impl Future<Output = Result<Option<TurnHold>, AppError>> + Send;
    fn prepare_turn(
        &self,
        cwd: &Path,
        mark: Option<TurnMark>,
    ) -> impl Future<Output = Result<(), AppError>> + Send;
    fn repair_catalog_scope(&self, root: &Path) -> impl Future<Output = ()> + Send;
    fn observe_session_rows(&self, sessions: &[AgentSession]);
    fn begin_terminal_resume(
        &self,
        cwd: &Path,
        pty_id: &str,
        baseline_activity: &str,
    ) -> impl Future<Output = Result<(), AppError>> + Send;
    fn terminal_resume_command_delivered(&self, pty_id: &str);
    fn end_terminal_resume(&self, pty_id: &str);

    /// Embedded clients supply window context. Byte clients forward the
    /// authenticated project and Space paths, resolved together by the channel.
    fn session_project(
        &self,
        cwd: &Path,
        project: Option<&Path>,
    ) -> impl Future<Output = Result<Option<PathBuf>, AppError>> + Send;

    fn resolve_prompt(
        &self,
        parts: Vec<PromptPart>,
        _project: Option<&Path>,
    ) -> Result<Vec<PromptPart>, AppError> {
        Ok(parts)
    }

    fn authorize_session(
        &self,
        session: &SessionKey,
        project: Option<&str>,
    ) -> impl Future<Output = Result<(), AppError>> + Send;
}

pub(crate) async fn prompt_resolved(
    host: &impl AgentHost,
    session: &SessionKey,
    project: Option<&Path>,
    prompt: &[PromptPart],
    mark: Option<TurnMark>,
    admission: Option<&dyn PromptAdmission>,
) -> Result<String, RuntimeError> {
    let queue = project
        .map(|path| super::queue::scope(host, path, session))
        .transpose()?
        .map(|(_, q)| q);
    let _guard = if let Some(queue) = &queue {
        let gate = queue.gate.lock().await;
        if queue.running() {
            return Err(RuntimeError::TransportBusy);
        }
        if let Some(mut current) = host.sessions().runtime().interactive_session(session)
            && current.active.is_none()
            && let Some(receipt) = current.latest.as_mut()
        {
            super::queue::settled(receipt).await;
        }
        Some(gate)
    } else {
        None
    };
    prompt_admitted(host, session, project, prompt, mark, admission).await
}

pub(crate) async fn prompt_admitted(
    host: &impl AgentHost,
    session: &SessionKey,
    project: Option<&Path>,
    prompt: &[PromptPart],
    mark: Option<TurnMark>,
    admission: Option<&dyn PromptAdmission>,
) -> Result<String, RuntimeError> {
    let state = host.sessions();
    let cwd = state
        .runtime()
        .session_workdir(session)
        .map_err(AppError::from)?;
    if let Some(admission_work) = host
        .claim_managed_turn(&cwd, project, &session.agent, Some(session))
        .await?
    {
        let accepted = prompt_canonical_managed(
            host,
            &admission_work.lifecycle,
            &admission_work.owner,
            admission_work.work,
            admission_work.claim,
            prompt,
            mark,
            admission,
        )
        .await?;
        return Ok(accepted.turn_id().to_owned());
    }
    let claim = host
        .claim_turn(&cwd, project, &session.agent, Some(session))
        .await?;
    host.prepare_turn(&cwd, mark).await?;
    Ok(state
        .runtime()
        .prompt_holding_admitted(session, prompt, mark, claim, admission)
        .map_err(AppError::from)?)
}

/// Weak in-process provenance of one actual accepted canonical ACP turn.
/// The sole task retains the original Work and physical project claim in
/// the ordinary TurnHold instead. This is not a caller/transport credential
/// or permission to act on an addressed Space.
#[derive(Clone)]
pub struct AcceptedCanonicalTurn {
    work: AcceptedHostWorkWitness,
    turn: SessionTurnWitness,
}

impl AcceptedCanonicalTurn {
    pub fn session(&self) -> &SessionKey {
        self.turn.session()
    }

    pub fn turn_id(&self) -> &str {
        self.turn.turn_id()
    }

    pub fn work_id(&self) -> u64 {
        self.work.work_id()
    }

    pub fn work(&self) -> &AcceptedHostWorkWitness {
        &self.work
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn matches_managed_token(&self, runtime: &AgentRuntime, token: &str) -> bool {
        runtime.is_current_managed_token(&self.turn, token)
    }

    /// Re-observe the accepted physical work and actual writer/turn each
    /// time. The physical checks are done outside AgentRuntime's locks.
    /// Neither the previous turn ID nor the currently open session alone
    /// can revive this observation after the original work or turn ended.
    pub fn validate(
        &self,
        host: &RuntimeHost,
        lifecycle: &Lifecycle,
        owner: &LocalOwner,
        claim: &ProjectLease,
        runtime: &AgentRuntime,
    ) -> Result<(), RuntimeError> {
        host.validate_accepted_agent_work(lifecycle, owner, claim, &self.work)?;
        if !matches_canonical_work(&self.work, self.turn.session(), self.turn.workdir())
            || !runtime.is_current_session_turn(&self.turn)
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }
}

fn matches_canonical_work(
    witness: &AcceptedHostWorkWitness,
    session: &SessionKey,
    cwd: &Path,
) -> bool {
    let Work::AgentTurn {
        agent,
        session: Some(accepted),
        ..
    } = witness.work()
    else {
        return false;
    };
    if agent != &session.agent || accepted != session {
        return false;
    }
    // Work/source evidence includes the physical directory generation.
    // Accept an equivalent actual path spelling, never another directory.
    witness.matches_workdir(cwd)
}

/// Prepared canonical continuation: the accepting host supplies the actual
/// already-admitted, non-clone WorkLease and original ProjectLease it would
/// retain for this turn. Transfer them to the existing single task/observer
/// hold, never admit another Work or reconstruct one from a catalogue.
/// Deliberately not used by the existing transport or ordinary callers.
pub async fn prompt_canonical_managed(
    host: &impl AgentHost,
    lifecycle: &Lifecycle,
    owner: &LocalOwner,
    work: WorkLease,
    claim: ProjectLease,
    prompt: &[PromptPart],
    mark: Option<TurnMark>,
    admission: Option<&dyn PromptAdmission>,
) -> Result<AcceptedCanonicalTurn, RuntimeError> {
    let identity = host.identity_host();
    let runtime = host.sessions().runtime();
    let observed = identity.observe_accepted_agent_work(lifecycle, owner, &work, &claim)?;
    let Work::AgentTurn {
        session: Some(key), ..
    } = observed.work()
    else {
        return Err(RuntimeError::AddressDenied);
    };
    let writer = runtime
        .observe_canonical_session_writer(key)
        .ok_or(RuntimeError::AddressDenied)?;
    if !matches_canonical_work(&observed, writer.session(), writer.workdir()) {
        return Err(RuntimeError::AddressDenied);
    }
    host.prepare_turn(writer.workdir(), mark).await?;
    // Git preparation can await; the accepting host and actual source
    // must still agree before entering the prompt owner. The owner in turn
    // confirms the same writer generation, not a later route for this key.
    identity.validate_accepted_agent_work(lifecycle, owner, &claim, &observed)?;
    if !matches_canonical_work(&observed, writer.session(), writer.workdir()) {
        return Err(RuntimeError::AddressDenied);
    }
    let hold = Arc::new((claim, work));
    let observed = RefCell::new(Some(observed));
    let retired = Cell::new(false);
    let mut accepted = None;
    runtime
        .prompt_canonical_observed(
            &writer,
            prompt,
            mark,
            Some(hold.clone()),
            admission,
            || {
                // Source was checked before entering the prompt owner.
                // Recheck the exact in-process generations at actual
                // admission, including after prompt/custody preparation.
                let current = observed
                    .borrow()
                    .as_ref()
                    .is_some_and(|work| work.is_current_work(lifecycle, &hold.0));
                retired.set(!current);
                current
            },
            |turn| {
                // This callback runs inside actual prompt admission before
                // spawning the task. Only the two weak observations escape.
                accepted = observed
                    .borrow_mut()
                    .take()
                    .map(|work| AcceptedCanonicalTurn { work, turn });
                if let Some(turn) = accepted.as_ref()
                    && turn.turn.is_managed_connection()
                {
                    lifecycle.publish_exclusive_continuation(
                        AcceptedExclusiveTurn::tokenized_canonical(turn.clone()),
                    );
                }
            },
        )
        .map_err(|error| {
            if retired.get() {
                RuntimeError::AddressDenied
            } else {
                AppError::from(error).into()
            }
        })?;
    accepted.ok_or(RuntimeError::OperationOutcomeUnknown)
}

/// Prepared continuation of the original already-admitted canonical Work
/// on a newly acquired exclusive connection. Only its exact prior idle
/// exclusive writer may be retired. Neither the catalogue nor the caller
/// supplies an alternate session/Work, and no draft/new send is possible.
pub async fn prompt_canonical_managed_exclusive(
    host: &impl AgentHost,
    lifecycle: &Lifecycle,
    owner: &LocalOwner,
    work: WorkLease,
    claim: ProjectLease,
    intent: OpenIntent,
    settings: &[SettingValue],
    prompt: &[PromptPart],
    mark: Option<TurnMark>,
    admission: Option<&dyn PromptAdmission>,
) -> Result<AcceptedExclusiveManagedStart, RuntimeError> {
    let identity = host.identity_host();
    let sessions = host.sessions();
    let runtime = sessions.runtime();
    let observed = identity.observe_accepted_agent_work(lifecycle, owner, &work, &claim)?;
    let Work::AgentTurn {
        session: Some(key), ..
    } = observed.work()
    else {
        return Err(RuntimeError::AddressDenied);
    };
    if intent == OpenIntent::Read
        || !observed.is_current_unpublished_canonical_work(lifecycle, &claim)
    {
        return Err(RuntimeError::AddressDenied);
    }
    let key = key.clone();
    let source = observed.exclusive_source();
    // Freeze the actual old writer observation before awaited target and
    // launch resolution. A later writer under that key is not this owner.
    let prior = runtime
        .observe_idle_exclusive_writer(&key)
        .map_err(AppError::from)?;
    if prior.as_ref().is_some_and(|prior| {
        !prior.matches_source(&source)
            || !matches_canonical_work(&observed, prior.session(), prior.workdir())
    }) {
        return Err(RuntimeError::AddressDenied);
    }
    let project = identity
        .resolve_project(observed.project())
        .map_err(|_| RuntimeError::AddressDenied)?;
    let agent = AgentId::parse(&key.agent).map_err(|_| RuntimeError::AddressDenied)?;
    let session_id = catalog_session_id(&agent, &key);
    let catalogue = host.session_catalog();
    let read_target = async || {
        catalogue
            .read_chat_target(
                project.path.clone(),
                session_id.clone(),
                intent,
                sessions,
                host.catalog_terminals(),
                Some(&key),
            )
            .await
    };
    let (target, _) = read_target().await?.ok_or(RuntimeError::AddressDenied)?;
    identity.validate_accepted_agent_work(lifecycle, owner, &claim, &observed)?;
    if target.agent != key.agent || !matches_canonical_work(&observed, &target.key, &target.cwd) {
        return Err(RuntimeError::AddressDenied);
    }
    host.prepare_turn(&target.cwd, mark).await?;
    identity.validate_accepted_agent_work(lifecycle, owner, &claim, &observed)?;

    // One original claim/Work hold, transferred only to the actual accepted
    // task, and weak observations kept for the callbacks. No second Work.
    let hold = Arc::new((claim, work));
    let pending = Mutex::new(Some(observed));
    let accepted = Mutex::new(None);
    let denied = std::sync::atomic::AtomicBool::new(false);
    let refuse = || {
        denied.store(true, std::sync::atomic::Ordering::Relaxed);
        provisional_refused()
    };
    let verify = |key: &SessionKey, cwd: &Path| {
        let pending = pending.lock().unwrap();
        let work = pending.as_ref().ok_or_else(&refuse)?;
        identity
            .validate_accepted_agent_work(lifecycle, owner, &hold.0, work)
            .map_err(|_| refuse())?;
        if !matches_canonical_work(work, key, cwd) {
            return Err(refuse());
        }
        Ok(())
    };
    let recheck = async || {
        let (current, _) = read_target()
            .await
            .map_err(|_| refuse())?
            .ok_or_else(&refuse)?;
        // Liveness/turn-open evidence can change while a launch or close
        // awaits. Do not reinterpret the earlier one-attempt consent or
        // the directory/adapter mapping against a changed target.
        if current != target {
            return Err(refuse());
        }
        verify(&current.key, &current.cwd)
    };
    let result = sessions
        .send_exclusive_continuation_observed(
            &key,
            target.directory(),
            target.liveness,
            target.turn_open,
            intent,
            prior.as_ref(),
            source,
            settings,
            prompt,
            mark,
            Some(hold.clone()),
            admission,
            recheck,
            verify,
            || {
                let current = pending.lock().unwrap().as_ref().is_some_and(|work| {
                    work.is_current_unpublished_canonical_work(lifecycle, &hold.0)
                });
                if !current {
                    denied.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                current
            },
            |receipt| {
                *accepted.lock().unwrap() = pending.lock().unwrap().take().map(|work| {
                    let turn = AcceptedExclusiveTurn::new(work, receipt);
                    lifecycle.publish_exclusive_continuation(turn.clone());
                    turn
                });
            },
        )
        .await;
    let accepted = accepted.into_inner().unwrap();
    let accepted = match result {
        Ok(SessionStart::Started { session, turn_id }) => {
            let accepted = accepted.ok_or(RuntimeError::OperationOutcomeUnknown)?;
            if accepted.canonical().session() != &session
                || accepted.canonical().turn_id() != turn_id
            {
                return Err(RuntimeError::OperationOutcomeUnknown);
            }
            accepted
        }
        Ok(SessionStart::Unavailable { reason }) if accepted.is_none() => {
            return Ok(AcceptedExclusiveManagedStart::Unavailable { reason });
        }
        _ if accepted.is_some() => return Err(RuntimeError::OperationOutcomeUnknown),
        Err(_) if denied.load(std::sync::atomic::Ordering::Relaxed) => {
            return Err(RuntimeError::AddressDenied);
        }
        Err(error) => return Err(AppError::from(error).into()),
        Ok(_) => return Err(RuntimeError::OperationOutcomeUnknown),
    };

    // The actual accepted turn owns its original hold. Unknown native
    // evidence isn't a refused prompt or permission to replay. The one
    // observation was already published by the acceptance callback.
    Ok(AcceptedExclusiveManagedStart::Started(Box::new(accepted)))
}

/// Result of the prepared in-process first send. An unavailable launch
/// preserves the ordinary start reason and carries no managed observation.
pub enum AcceptedManagedStart {
    Started(Box<AcceptedCanonicalTurn>),
    Unavailable { reason: LaunchUnavailable },
}

/// Accepted first send of the same host Work on a non-reusable
/// connection. Native root evidence may be absent even when the turn
/// was genuinely accepted. Both observations are weak: this result is
/// not a hold, actual peer binding, cessation receipt or tool authority.
#[derive(Clone)]
pub struct AcceptedExclusiveTurn {
    publication: Arc<ExclusiveTurnPublication>,
}

struct ExclusiveTurnPublication {
    canonical: AcceptedCanonicalTurn,
}

impl AcceptedExclusiveTurn {
    fn tokenized_canonical(canonical: AcceptedCanonicalTurn) -> Self {
        Self {
            publication: Arc::new(ExclusiveTurnPublication { canonical }),
        }
    }

    // Only the existing accepting host callbacks construct this
    // observation, never an arbitrary caller, Work ID or late sample.
    fn new(work: AcceptedHostWorkWitness, receipt: CanonicalPromptAcceptance) -> Self {
        debug_assert!(receipt.is_exclusive());
        Self {
            publication: Arc::new(ExclusiveTurnPublication {
                canonical: AcceptedCanonicalTurn {
                    work,
                    turn: receipt.into_turn(),
                },
            }),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn same_publication(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.publication, &other.publication)
    }

    /// Preserve the actual accepted canonical Work and turn, even after
    /// terminal revocation.
    pub fn canonical(&self) -> &AcceptedCanonicalTurn {
        &self.publication.canonical
    }
}

/// The exclusive prepared first send has the same ordinary outcomes.
pub enum AcceptedExclusiveManagedStart {
    Started(Box<AcceptedExclusiveTurn>),
    Unavailable { reason: LaunchUnavailable },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreparedFirstMode {
    Shared,
    Exclusive,
}

enum PreparedAcceptedTurn {
    Shared(Box<AcceptedCanonicalTurn>),
    Exclusive(AcceptedExclusiveTurn),
}

impl PreparedAcceptedTurn {
    fn canonical(&self) -> &AcceptedCanonicalTurn {
        match self {
            Self::Shared(turn) => turn,
            Self::Exclusive(turn) => turn.canonical(),
        }
    }
}

enum PreparedProvisionalStart {
    Started(PreparedAcceptedTurn),
    Unavailable { reason: LaunchUnavailable },
}

struct FirstPromptState {
    pending: Option<AcceptedHostWorkWitness>,
    accepted: Option<PreparedAcceptedTurn>,
    denied: bool,
}

/// Lives only for the one first-send attempt (including its existing
/// blocking origin/custody path). The provider task/observer receives the
/// same original hold, not a second Work. The result carries weak evidence.
struct ManagedFirstPrompt {
    identity: Arc<RuntimeHost>,
    lifecycle: Lifecycle,
    owner: LocalOwner,
    hold: Arc<(ProjectLease, WorkLease)>,
    mode: PreparedFirstMode,
    state: Mutex<FirstPromptState>,
}

fn provisional_refused() -> AgentRuntimeError {
    AgentRuntimeError::SessionOrigin {
        message: "The accepted provisional host Work is no longer current".into(),
    }
}

impl FirstPromptObserver for ManagedFirstPrompt {
    fn exclusive_source(&self) -> Option<svode_agents::ExclusiveSourceStamp> {
        self.state
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .map(AcceptedHostWorkWitness::exclusive_source)
    }

    fn verify_selected(&self, session: &SessionKey, cwd: &Path) -> Result<(), AgentRuntimeError> {
        let mut state = self.state.lock().unwrap();
        let valid = state.pending.as_ref().is_some_and(|work| {
            matches!(work.work(), Work::AgentTurn { agent, session: None, .. }
                if agent == &session.agent)
                && work.matches_workdir(cwd)
                && self
                    .identity
                    .validate_accepted_agent_work(&self.lifecycle, &self.owner, &self.hold.0, work)
                    .is_ok()
                && work.is_current_provisional_work(&self.lifecycle, &self.hold.0)
        });
        if !valid {
            state.denied = true;
            return Err(provisional_refused());
        }
        Ok(())
    }

    fn current(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        let current = state
            .pending
            .as_ref()
            .is_some_and(|work| work.is_current_provisional_work(&self.lifecycle, &self.hold.0));
        state.denied |= !current;
        current
    }

    fn accept(
        &self,
        receipt: CanonicalPromptAcceptance,
        consume: &mut dyn FnMut() -> bool,
    ) -> Result<(), AgentRuntimeError> {
        let mut state = self.state.lock().unwrap();
        let work = state.pending.take().ok_or_else(provisional_refused)?;
        if receipt.is_exclusive() != (self.mode == PreparedFirstMode::Exclusive) {
            state.denied = true;
            return Err(provisional_refused());
        }
        let session = receipt.turn().session().clone();
        match work.promote_provisional(&self.lifecycle, &self.hold.0, &session, consume, |work| {
            // Under the same Lifecycle promotion lock, after consuming
            // the actual selected draft. Only weak evidence is moved.
            if self.mode == PreparedFirstMode::Exclusive {
                let turn = AcceptedExclusiveTurn::new(work, receipt);
                state.accepted = Some(PreparedAcceptedTurn::Exclusive(turn.clone()));
                Some(turn)
            } else {
                let canonical = AcceptedCanonicalTurn {
                    work,
                    turn: receipt.into_turn(),
                };
                let publication = canonical
                    .turn
                    .is_managed_connection()
                    .then(|| AcceptedExclusiveTurn::tokenized_canonical(canonical.clone()));
                state.accepted = Some(PreparedAcceptedTurn::Shared(Box::new(canonical)));
                publication
            }
        }) {
            Ok(true) => Ok(()),
            Ok(false) => Err(AgentRuntimeError::SessionOrigin {
                message: "The selected draft is no longer current".into(),
            }),
            Err(_) => {
                state.denied = true;
                Err(provisional_refused())
            }
        }
    }
}

/// Prepared selected-draft/fresh start of the accepting host's actual
/// provisional Work. The actual launch takes its agent, directory and
/// Project from that Work, never from a caller-supplied session key.
/// The existing selected first-prompt owner rechecks the same physical
/// source and promotes this Work before publishing or sending the turn.
/// Not yet connected to any transport or production start route.
pub async fn start_provisional_managed(
    host: &impl AgentHost,
    identity: Arc<RuntimeHost>,
    lifecycle: &Lifecycle,
    owner: &LocalOwner,
    work: WorkLease,
    claim: ProjectLease,
    settings: &[SettingValue],
    prompt: &[PromptPart],
    draft: Option<u64>,
    mark: Option<TurnMark>,
    admission: Option<Arc<dyn PromptAdmission>>,
) -> Result<AcceptedManagedStart, RuntimeError> {
    match start_provisional_managed_inner(
        host,
        identity,
        lifecycle,
        owner,
        work,
        claim,
        settings,
        prompt,
        draft,
        mark,
        admission,
        PreparedFirstMode::Shared,
    )
    .await?
    {
        PreparedProvisionalStart::Started(PreparedAcceptedTurn::Shared(canonical)) => {
            Ok(AcceptedManagedStart::Started(canonical))
        }
        PreparedProvisionalStart::Unavailable { reason } => {
            Ok(AcceptedManagedStart::Unavailable { reason })
        }
        _ => Err(RuntimeError::OperationOutcomeUnknown),
    }
}

/// The same prepared original Work owner, but exclusively on a draft
/// originally held in the explicit exclusive mode, or a genuinely fresh
/// one-work connection. No request/transport route invokes this mode.
pub async fn start_provisional_managed_exclusive(
    host: &impl AgentHost,
    identity: Arc<RuntimeHost>,
    lifecycle: &Lifecycle,
    owner: &LocalOwner,
    work: WorkLease,
    claim: ProjectLease,
    settings: &[SettingValue],
    prompt: &[PromptPart],
    draft: Option<u64>,
    mark: Option<TurnMark>,
    admission: Option<Arc<dyn PromptAdmission>>,
) -> Result<AcceptedExclusiveManagedStart, RuntimeError> {
    let prepared = start_provisional_managed_inner(
        host,
        identity,
        lifecycle,
        owner,
        work,
        claim,
        settings,
        prompt,
        draft,
        mark,
        admission,
        PreparedFirstMode::Exclusive,
    )
    .await?;
    match prepared {
        PreparedProvisionalStart::Started(PreparedAcceptedTurn::Exclusive(turn)) => {
            Ok(AcceptedExclusiveManagedStart::Started(Box::new(turn)))
        }
        PreparedProvisionalStart::Unavailable { reason } => {
            Ok(AcceptedExclusiveManagedStart::Unavailable { reason })
        }
        _ => Err(RuntimeError::OperationOutcomeUnknown),
    }
}

async fn start_provisional_managed_inner(
    host: &impl AgentHost,
    identity: Arc<RuntimeHost>,
    lifecycle: &Lifecycle,
    owner: &LocalOwner,
    work: WorkLease,
    claim: ProjectLease,
    settings: &[SettingValue],
    prompt: &[PromptPart],
    draft: Option<u64>,
    mark: Option<TurnMark>,
    admission: Option<Arc<dyn PromptAdmission>>,
    mode: PreparedFirstMode,
) -> Result<PreparedProvisionalStart, RuntimeError> {
    if !std::ptr::eq(host.identity_host(), identity.as_ref()) {
        return Err(RuntimeError::AddressDenied);
    }
    let observed = identity.observe_accepted_agent_work(lifecycle, owner, &work, &claim)?;
    let Work::AgentTurn {
        agent,
        session: None,
        cwd,
    } = observed.work()
    else {
        return Err(RuntimeError::AddressDenied);
    };
    if !observed.is_current_provisional_work(lifecycle, &claim) {
        return Err(RuntimeError::AddressDenied);
    }
    let agent = agent.clone();
    let cwd = cwd.clone();
    AgentId::parse(&agent)
        .map_err(|error| AppError::General(format!("invalid agent id: {error}")))?;
    // Preserve the ordinary first-send preparation and the same origin
    // store, binding to the exact accepted Project/Space.
    host.prepare_turn(&cwd, mark).await?;
    identity.validate_accepted_agent_work(lifecycle, owner, &claim, &observed)?;
    let origin = begin_accepted_work_origin(&identity, &observed).await?;
    identity.validate_accepted_agent_work(lifecycle, owner, &claim, &observed)?;
    if !observed.is_current_provisional_work(lifecycle, &claim) {
        return Err(RuntimeError::AddressDenied);
    }

    let producer = Arc::new(ManagedFirstPrompt {
        identity,
        lifecycle: lifecycle.clone(),
        owner: owner.clone(),
        hold: Arc::new((claim, work)),
        mode,
        state: Mutex::new(FirstPromptState {
            pending: Some(observed),
            accepted: None,
            denied: false,
        }),
    });
    let result = match mode {
        PreparedFirstMode::Shared => {
            Box::pin(host.sessions().start_session_observed(
                host.agent_client(),
                &agent,
                &cwd,
                settings,
                prompt,
                draft,
                mark,
                Some(origin),
                Some(producer.hold.clone()),
                admission,
                producer.clone(),
            ))
            .await
        }
        PreparedFirstMode::Exclusive => {
            Box::pin(host.sessions().start_session_exclusive_observed(
                host.agent_client(),
                &agent,
                &cwd,
                settings,
                prompt,
                draft,
                mark,
                Some(origin),
                Some(producer.hold.clone()),
                admission,
                producer.clone(),
            ))
            .await
        }
    };
    let mut state = producer.state.lock().unwrap();
    match result {
        Ok(SessionStart::Started { session, turn_id }) => {
            let accepted = state
                .accepted
                .take()
                .ok_or(RuntimeError::OperationOutcomeUnknown)?;
            if accepted.canonical().session() != &session
                || accepted.canonical().turn_id() != turn_id
            {
                return Err(RuntimeError::OperationOutcomeUnknown);
            }
            Ok(PreparedProvisionalStart::Started(accepted))
        }
        Ok(SessionStart::Unavailable { reason }) => {
            Ok(PreparedProvisionalStart::Unavailable { reason })
        }
        Err(_) if state.denied => Err(RuntimeError::AddressDenied),
        Err(error) => Err(AppError::from(error).into()),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_resolved(
    host: &impl AgentHost,
    agent: &str,
    cwd: &Path,
    settings: &[SettingValue],
    prompt: &[PromptPart],
    hold: Option<u64>,
    mark: Option<TurnMark>,
    project: Option<PathBuf>,
    admission: Option<Arc<dyn PromptAdmission>>,
) -> Result<StartedSession, RuntimeError> {
    session_dir(cwd)?;
    let source = AgentId::parse(agent)
        .map_err(|error| AppError::General(format!("invalid agent id: {error}")))?;
    if let Some(admission_work) = host
        .claim_managed_turn(cwd, project.as_deref(), agent, None)
        .await?
    {
        return match start_provisional_managed(
            host,
            admission_work.identity,
            &admission_work.lifecycle,
            &admission_work.owner,
            admission_work.work,
            admission_work.claim,
            settings,
            prompt,
            hold,
            mark,
            admission,
        )
        .await?
        {
            AcceptedManagedStart::Started(accepted) => Ok(StartedSession::Started {
                session_id: catalog_session_id(&source, accepted.session()),
                session: accepted.session().clone(),
                turn_id: accepted.turn_id().to_owned(),
            }),
            AcceptedManagedStart::Unavailable { reason } => {
                Ok(StartedSession::Unavailable { reason })
            }
        };
    }
    let claim = host
        .claim_turn(cwd, project.as_deref(), agent, None)
        .await?;
    host.prepare_turn(cwd, mark).await?;
    let origin = begin_session_origin(host.identity_host(), project, cwd.to_owned()).await?;
    match Box::pin(host.sessions().start_session_admitted(
        host.agent_client(),
        agent,
        cwd,
        settings,
        prompt,
        hold,
        mark,
        origin,
        claim,
        admission,
    ))
    .await
    .map_err(AppError::from)?
    {
        SessionStart::Started { session, turn_id } => Ok(StartedSession::Started {
            session_id: catalog_session_id(&source, &session),
            session,
            turn_id,
        }),
        SessionStart::Unavailable { reason } => Ok(StartedSession::Unavailable { reason }),
    }
}

impl<T: AgentHost> AgentRuntimeOperations for T {
    async fn agent_runtime_enable_delegation(&self) -> Result<(), AppError> {
        Ok(self.sessions().enable_delegation(self.agent_client())?)
    }

    async fn agent_runtime_queue(
        &self,
        session: SessionKey,
        request: super::queue::Request,
        project_path: String,
    ) -> Result<super::queue::Reply, RuntimeError> {
        super::queue::change(self, project_path, session, request).await
    }
    async fn agent_runtime_queue_snapshot(
        &self,
        session: SessionKey,
        project_path: String,
    ) -> Result<super::queue::Snapshot, RuntimeError> {
        self.authorize_session(&session, Some(&project_path))
            .await?;
        let mut snapshot = super::queue::scope(self, Path::new(&project_path), &session)?
            .1
            .snapshot();
        let runtime = self.sessions().runtime();
        snapshot.steer_turn = runtime
            .interactive_session(&session)
            .filter(|s| !s.pending && !s.cancelling)
            .and_then(|s| s.active)
            .filter(|turn| runtime.supports_steering(turn))
            .map(|turn| turn.turn_id().to_owned());
        Ok(snapshot)
    }

    /// Opens a delivery of the session's snapshot and deltas; returns its id.
    async fn agent_runtime_subscribe(&self, session: SessionKey) -> Result<u64, RuntimeError> {
        let state = self.sessions();
        let stream = self
            .activity_stream()
            .ok_or_else(|| RuntimeError::InvalidParameters {
                message: "A runtime stream channel is required".into(),
            })?;
        let project = match state.runtime().session_workdir(&session) {
            Ok(cwd) => self
                .session_project(&cwd, None)
                .await
                .ok()
                .flatten()
                .and_then(|project| {
                    crate::session_attachments::project_id(self.identity_host(), &project).ok()
                }),
            Err(_) => None,
        };
        let attachments = self.identity_host().session_attachments().clone();
        let key = session.clone();
        Ok(state
            .subscribe(self.agent_client(), &session, move |message| {
                let Ok(mut value) = serde_json::to_value(message) else {
                    return false;
                };
                if let Some(project) = &project {
                    attachments.project_history(project, &key, &mut value["value"]);
                }
                stream.send(value)
            })
            .map_err(AppError::from)?)
    }

    async fn agent_runtime_unsubscribe(&self, subscription: u64) -> Result<(), AppError> {
        let state = self.sessions();
        state.unsubscribe(self.agent_client(), subscription);
        Ok(())
    }

    async fn agent_runtime_detail(
        &self,
        session: SessionKey,
        item_id: String,
        project_path: Option<String>,
    ) -> Result<DetailOutcome, AppError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        let state = self.sessions();
        Ok(state.runtime().detail(&session, &item_id))
    }

    /// The data of a media segment the runtime holds for an item (Stage 10
    /// `08` R1).
    async fn agent_runtime_media(
        &self,
        session: SessionKey,
        item_id: String,
        segment_id: String,
        project_path: Option<String>,
    ) -> Result<MediaOutcome, AppError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        let state = self.sessions();
        Ok(state.runtime().media(&session, &item_id, &segment_id))
    }

    async fn agent_runtime_child_detail(
        &self,
        session: SessionKey,
        assignment: String,
        item_id: String,
        project_path: Option<String>,
    ) -> Result<DetailOutcome, AppError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        Ok(self
            .sessions()
            .runtime()
            .child_detail(&session, &assignment, &item_id)?)
    }

    async fn agent_runtime_child_media(
        &self,
        session: SessionKey,
        assignment: String,
        item_id: String,
        segment_id: String,
        project_path: Option<String>,
    ) -> Result<MediaOutcome, AppError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        Ok(self
            .sessions()
            .runtime()
            .child_media(&session, &assignment, &item_id, &segment_id)?)
    }

    async fn agent_runtime_child_cancel(
        &self,
        session: SessionKey,
        assignment: String,
        child: String,
        project_path: Option<String>,
    ) -> Result<bool, AppError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        Ok(self
            .sessions()
            .runtime()
            .cancel_child(&session, &child, &assignment)?)
    }

    async fn agent_runtime_fork_session(
        &self,
        project_path: String,
        session: SessionKey,
        item_id: String,
        seq: u64,
        fork_epoch: String,
    ) -> Result<super::ForkedSession, RuntimeError> {
        use super::ForkedSession;
        use svode_agents::ForkResult;

        self.authorize_session(&session, Some(&project_path))
            .await?;
        let agents = self.sessions();
        let runtime = agents.runtime();
        let cwd = runtime.session_workdir(&session).map_err(AppError::from)?;
        session_dir(&cwd)?;
        let source = AgentId::parse(&session.agent).map_err(|_| RuntimeError::AddressDenied)?;
        let project = self
            .session_project(&cwd, Some(Path::new(&project_path)))
            .await?;
        let origin = begin_session_origin(self.identity_host(), project, cwd.clone()).await?;
        self.authorize_session(&session, Some(&project_path))
            .await?;
        let key = match runtime
            .fork_session(&session, &cwd, &item_id, seq, &fork_epoch)
            .await
        {
            ForkResult::Created(key) => key,
            ForkResult::Refused => return Ok(ForkedSession::Refused),
            ForkResult::Unknown => return Ok(ForkedSession::Unknown),
        };
        let session_id = catalog_session_id(&source, &key);
        if super::bind_session_origin(origin, &key).await.is_err() {
            return Ok(ForkedSession::LoadFailed { session_id });
        }
        let Ok(Some((target, _))) = self
            .session_catalog()
            .read_chat_target(
                project_path,
                session_id.clone(),
                OpenIntent::Send,
                agents,
                self.catalog_terminals(),
                None,
            )
            .await
        else {
            return Ok(ForkedSession::LoadFailed { session_id });
        };
        // Catalogue aliases may point at a different conversation tip.
        if target.key != key || target.cwd != cwd {
            return Ok(ForkedSession::LoadFailed { session_id });
        }
        Ok(
            match agents
                .open_for_client(
                    Some(self.agent_client()),
                    &session.agent,
                    &key,
                    target.directory(),
                    target.liveness,
                    target.turn_open,
                    OpenIntent::Send,
                    &[],
                    None,
                )
                .await
            {
                Ok(SessionOpening::Opened { session, .. }) => ForkedSession::Opened {
                    session_id,
                    session,
                },
                Err(AgentRuntimeError::ForkHistoryMismatch) => {
                    ForkedSession::HistoryMismatch { session_id }
                }
                _ => ForkedSession::LoadFailed { session_id },
            },
        )
    }

    /// Returns the turn id once the runtime accepted the prompt. `mark` is the
    /// request of the composer draft the prompt was sent from, such as
    /// «Зафиксировать с агентом» (Stage 11 1.E); a plain prompt has none.
    async fn agent_runtime_prompt(
        &self,
        session: SessionKey,
        prompt: Vec<PromptPart>,
        mark: Option<TurnMark>,
        project_path: Option<String>,
    ) -> Result<String, RuntimeError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        let prompt = self.resolve_prompt(prompt, project_path.as_deref().map(Path::new))?;
        prompt_resolved(
            self,
            &session,
            project_path.as_deref().map(Path::new),
            &prompt,
            mark,
            None,
        )
        .await
    }

    /// Changes a declared setting of the session (C6); returns once the agent
    /// confirmed the value.
    async fn agent_runtime_set_setting(
        &self,
        session: SessionKey,
        value: SettingValue,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        let state = self.sessions();
        Ok(state.runtime().set_setting(&session, &value).await?)
    }

    async fn agent_runtime_cancel(
        &self,
        session: SessionKey,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        let state = self.sessions();
        if let Some(project) = &project_path
            && let Ok((_, queue)) = super::queue::scope(self, Path::new(project), &session)
        {
            let current = state.runtime().interactive_session(&session);
            queue.stop();
            if let Some(current) = current {
                if let Some(turn) = current.active {
                    state.runtime().cancel_current_turn(&turn);
                }
                return Ok(());
            }
        }
        Ok(state.runtime().cancel(&session)?)
    }

    async fn agent_runtime_answer(
        &self,
        session: SessionKey,
        interaction: String,
        answer: InteractionAnswer,
        project_path: Option<String>,
    ) -> Result<AnswerOutcome, AppError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        let state = self.sessions();
        Ok(state.runtime().answer(&session, &interaction, answer)?)
    }

    /// The user's explicit check of an agent: starts it, runs `initialize` and
    /// closes it unless something else needs the connection.
    async fn agent_runtime_check(&self, agent: String) -> Result<AgentCheck, AppError> {
        let connections = self.sessions();
        Ok(connections.check(&agent).await)
    }

    /// A draft chose `agent` in the Space `cwd` — a new session draft, an Actor
    /// binding or the device's default agent: its connection starts (a C1
    /// boundary) so its readiness shows before the first prompt, with the
    /// draft's session where the agent has evidence for it (Stage 11 `03`).
    async fn agent_runtime_hold_draft(
        &self,
        agent: String,
        cwd: PathBuf,
        project_path: Option<String>,
    ) -> Result<DraftAgent, AppError> {
        let connections = self.sessions();
        session_dir(&cwd)?;
        self.session_project(&cwd, project_path.as_deref().map(Path::new))
            .await?;
        Ok(connections
            .hold_draft(self.agent_client(), &agent, &cwd)
            .await)
    }

    /// What `agent` declared last on this device, per model, the latest first:
    /// the values a draft shows without a draft session (Stage 11 `03`).
    async fn agent_runtime_last_declarations(
        &self,
        agent: String,
    ) -> Result<Vec<AgentDeclaration>, AppError> {
        let state = self.sessions();
        Ok(state.runtime().last_declarations(&agent))
    }

    async fn agent_runtime_release_draft(&self, hold: u64) -> Result<(), AppError> {
        let connections = self.sessions();
        connections.release_draft(self.agent_client(), hold);
        Ok(())
    }

    /// The first send of a new session draft: the session the draft `hold`
    /// created, or a new one in `cwd` with the draft's setting values, takes the
    /// prompt.
    async fn agent_runtime_start_session(
        &self,
        agent: String,
        cwd: PathBuf,
        settings: Vec<SettingValue>,
        prompt: Vec<PromptPart>,
        hold: Option<u64>,
        mark: Option<TurnMark>,
        project_path: Option<String>,
    ) -> Result<StartedSession, RuntimeError> {
        session_dir(&cwd)?;
        let project = self
            .session_project(&cwd, project_path.as_deref().map(Path::new))
            .await?;
        let prompt = self.resolve_prompt(prompt, project.as_deref())?;
        start_resolved(
            self, &agent, &cwd, &settings, &prompt, hold, mark, project, None,
        )
        .await
    }

    /// Opens a listed session of the project in the chat (Stage 10 `04`,
    /// opening and continuing) for `intent`: reading its history, attaching
    /// it for the first send or attaching it as the user confirmed. Liveness
    /// and the open turn are read now, so a send decides on what holds when it
    /// attaches (DF-231 R2). `settings` are the values the user chose before
    /// it, applied before any prompt. Never sends a prompt.
    async fn agent_runtime_open_session(
        &self,
        project_path: String,
        session_id: String,
        intent: OpenIntent,
        settings: Vec<SettingValue>,
    ) -> Result<SessionOpening, AppError> {
        let catalog = self.session_catalog();
        let agents = self.sessions();
        catalog
            .open_chat(
                self.agent_client(),
                project_path,
                session_id,
                intent,
                settings,
                agents,
                self.catalog_terminals(),
            )
            .await
    }

    /// The chat stops driving the session between turns, so the terminal can
    /// continue it.
    async fn agent_runtime_release_session(
        &self,
        session: SessionKey,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        self.authorize_session(&session, project_path.as_deref())
            .await?;
        let connections = self.sessions();
        if let Some(project) = &project_path
            && let Ok((_, queue)) = super::queue::scope(self, Path::new(project), &session)
        {
            let _guard = queue.gate.lock().await;
            connections.release_session(&session).await?;
            queue.writer_lost();
            return Ok(());
        }
        Ok(connections.release_session(&session).await?)
    }
}

impl<T: AgentHost + crate::terminal::TerminalPlacement> AgentSessionsOperations for T {
    async fn agent_sessions_reenter(
        &self,
        project_path: String,
        session_id: String,
    ) -> Result<super::AgentSessionReentryResult, AppError> {
        use super::reentry::{self, ReentryDecision};
        use crate::terminal::operations::{blocking, project};
        use std::ffi::OsStr;
        let origin = project(self, &project_path).await?;
        if !self.terminal_project_current(origin.project_id()) {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        let manager = self.terminal_manager().clone();
        let _admission = manager.lock_reentry().await;
        let root = origin.root().to_path_buf();
        self.repair_catalog_scope(&root).await;
        let catalog = self.session_catalog();
        let selected = manager.clone();
        let search_path = svode_agents::environment::ProcessPath::session()
            .get()
            .await
            .map(OsStr::to_os_string);
        // Re-read the same host catalog (including native rebind) before selecting a live or resumable session.
        let current = catalog
            .list(
                root.clone(),
                self.sessions(),
                self.setup(),
                self.catalog_terminals(),
            )
            .await?;
        self.observe_session_rows(&current.sessions);
        let decision = blocking(move || {
            let surfaces = match selected.list_agent_surfaces() {
                Ok(surfaces) => surfaces,
                Err(error) => {
                    return Ok(ReentryDecision::Complete(
                        reentry::terminal_unavailable_result(
                            session_id,
                            format!("Failed to read managed terminal surfaces: {error}"),
                        ),
                    ));
                }
            };
            let home = catalog.home_dir().to_path_buf();
            reentry::select_reentry(
                &catalog,
                project_path,
                session_id,
                surfaces,
                selected.writers(),
                |session, scope| {
                    reentry::resolve_agent_cli_binary(
                        &session.source,
                        scope,
                        &home,
                        search_path.as_deref(),
                    )
                },
            )
        })
        .await?;
        let (spawn, claim, baseline_activity) = match decision {
            ReentryDecision::Complete(result) => {
                if let Some(id) = &result.pty_id {
                    manager.require_panel(&origin, id)?;
                }
                return Ok(result);
            }
            ReentryDecision::Spawn {
                spawn,
                claim,
                baseline_activity,
            } => (spawn, claim, baseline_activity),
        };
        let result =
            svode_core::git::version_context::scope_project(origin.root().to_path_buf(), async {
                let cwd = PathBuf::from(&spawn.cwd);
                self.prepare_turn(&cwd, None).await?;
                if !self.terminal_project_current(origin.project_id()) {
                    return Err(AppError::RuntimeCapabilityUnavailable);
                }
                let (project_hold, work) = self
                    .terminal_hold(&spawn.mcp_project_path.as_ref().expect("resolved project"))
                    .await?;
                let host = self.terminal_host();
                let spawn_on_host = spawn.clone();
                let terminal_manager = manager.clone();
                let session = blocking(move || {
                    terminal_manager.spawn_agent_shell_session(
                        host,
                        origin,
                        &spawn_on_host,
                        claim,
                        project_hold,
                        work,
                    )
                })
                .await?;
                let id = session.pty_id.clone();
                if let Err(error) = self
                    .begin_terminal_resume(&cwd, &id, &baseline_activity)
                    .await
                {
                    let manager = manager.clone();
                    let id = id.clone();
                    let _ = blocking(move || manager.kill(&id)).await;
                    self.end_terminal_resume(&session.pty_id);
                    return Err(error);
                }
                let terminal_manager = manager.clone();
                let command = spawn.clone();
                if let Err(error) =
                    blocking(move || terminal_manager.start_agent_command(session, command)).await
                {
                    let manager = manager.clone();
                    let stop = id.clone();
                    let _ = blocking(move || manager.kill(&stop)).await;
                    self.end_terminal_resume(&id);
                    return Err(error);
                }
                self.terminal_resume_command_delivered(&id);
                Ok(id)
            })
            .await;
        // Keep structured authority refusal for the existing Git recovery UI.
        if matches!(&result, Err(AppError::GitVersionAuthorConflict)) {
            return Err(AppError::GitVersionAuthorConflict);
        }
        Ok(reentry::spawn_result(&spawn, result))
    }

    async fn terminal_register_agent_session(
        &self,
        project_path: String,
        pty_id: String,
        agent_session_id: String,
    ) -> Result<(), AppError> {
        use crate::terminal::operations::{blocking, project};
        let origin = project(self, &project_path).await?;
        if !self.terminal_project_current(origin.project_id()) {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        let manager = self.terminal_manager().clone();
        let _admission = manager.lock_reentry().await;
        manager.require_panel(&origin, &pty_id)?;
        let catalog = self.session_catalog();
        let current = catalog
            .list(
                origin.root().to_path_buf(),
                self.sessions(),
                self.setup(),
                self.catalog_terminals(),
            )
            .await?;
        let session = current
            .sessions
            .iter()
            .find(|session| session.is_addressed_by(&agent_session_id))
            .ok_or_else(|| AppError::General("Session is not in the addressed project".into()))?;
        if session.runtime.as_ref().is_some_and(|runtime| {
            runtime.pty_id.as_deref() == Some(pty_id.as_str()) && runtime.live
        }) {
            return Ok(());
        }
        let (pending, listed) = manager.terminal_for_registration(&origin, &pty_id)?;
        // Preserve the existing pending-session recognition rule, but verify the
        // candidate against host times, physical cwd and the actual pending PTY.
        let matching = super::reentry::match_pending_session(
            &pending,
            listed,
            origin.root(),
            &current.sessions,
        );
        if matching.is_none_or(|matched| matched.id != session.id) {
            return Err(AppError::General(
                "Session does not match the pending terminal".into(),
            ));
        }
        let session = session.clone();
        let manager = manager.clone();
        blocking(move || manager.register_addressed_session(&origin, &pty_id, &session)).await
    }

    async fn agent_sessions_list(
        &self,
        project_path: String,
    ) -> Result<AgentSessionsListResult, AppError> {
        let catalog = self.session_catalog();
        let agents = self.sessions();
        let setup = self.setup();
        let root = normalize_project_path(&project_path)?;
        self.repair_catalog_scope(&root).await;
        let mut result = catalog
            .list(root, agents, setup, self.catalog_terminals())
            .await?;
        result.owner = Some(project_owner(self.identity_host(), &mut result.sessions));
        let terminal_project =
            crate::terminal::operations::project(self, &result.project_path).await?;
        result.pending_terminals = self
            .terminal_manager()
            .pending_sessions(&terminal_project)?;
        result.terminal_instance_id = Some(self.identity_host().identity().instance_id);
        self.observe_session_rows(&result.sessions);
        Ok(result)
    }

    /// A passive read of existing lists and the saved snapshot.
    async fn agent_sessions_list_saved(
        &self,
        project_path: String,
    ) -> Result<AgentSessionsListResult, AppError> {
        let catalog = self.session_catalog();
        let agents = self.sessions();
        let root = normalize_project_path(&project_path)?;
        let mut result = catalog
            .list_saved(root, agents, self.catalog_terminals())
            .await?;
        result.owner = Some(project_owner(self.identity_host(), &mut result.sessions));
        let terminal_project =
            crate::terminal::operations::project(self, &result.project_path).await?;
        result.pending_terminals = self
            .terminal_manager()
            .pending_sessions(&terminal_project)?;
        result.terminal_instance_id = Some(self.identity_host().identity().instance_id);
        Ok(result)
    }

    async fn agent_sessions_refresh(
        &self,
        project_path: String,
        routine_target: Option<RoutineCatalogTarget>,
        context: Option<&ChannelCallContext>,
    ) -> Result<AgentSessionsListResult, AppError> {
        let catalog = self.session_catalog();
        let agents = self.sessions();
        let root = normalize_project_path(&project_path)?;
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        if routine_target.is_some() {
            let _ = context;
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(target) = routine_target {
            let (key, source) = self.routine_catalog_target(&root, &target, context).await?;
            catalog
                .require_routine_origin(&root, source.space_id(), &key)
                .await?;
            let mut result = catalog
                .refresh_routine_target(&root, &key, agents, self.catalog_terminals())
                .await?;
            let (current_key, current_source) =
                self.routine_catalog_target(&root, &target, context).await?;
            if current_key != key || !source.same_source(&current_source) {
                return Err(AppError::RuntimeCapabilityUnavailable);
            }
            catalog
                .require_routine_origin(&root, current_source.space_id(), &key)
                .await?;
            result.owner = Some(project_owner(self.identity_host(), &mut result.sessions));
            return Ok(result);
        }
        self.repair_catalog_scope(&root).await;
        let mut result = catalog
            .refresh(root, agents, self.setup(), self.catalog_terminals())
            .await?;
        result.owner = Some(project_owner(self.identity_host(), &mut result.sessions));
        let terminal_project =
            crate::terminal::operations::project(self, &result.project_path).await?;
        result.pending_terminals = self
            .terminal_manager()
            .pending_sessions(&terminal_project)?;
        result.terminal_instance_id = Some(self.identity_host().identity().instance_id);
        self.observe_session_rows(&result.sessions);
        Ok(result)
    }

    async fn agent_sessions_hold_catalog(&self) -> Result<u64, AppError> {
        let catalog = self.session_catalog();
        let agents = self.sessions();
        catalog.hold(agents, self.agent_client())
    }

    async fn agent_sessions_raise_catalog(&self) -> Result<(), AppError> {
        let catalog = self.session_catalog();
        let agents = self.sessions();
        catalog.raise(agents);
        Ok(())
    }

    async fn agent_sessions_release_catalog(&self, hold: u64) -> Result<(), AppError> {
        let agents = self.sessions();
        agents.release_catalog(self.agent_client(), hold);
        Ok(())
    }

    async fn agent_sessions_hot_status(
        &self,
        project_path: String,
        session_ids: Vec<String>,
    ) -> Result<AgentSessionsHotStatusResult, AppError> {
        let catalog = self.session_catalog();
        let agents = self.sessions();
        let root = normalize_project_path(&project_path)?;
        self.repair_catalog_scope(&root).await;
        let mut result = catalog
            .hot_status(root, session_ids, agents, self.catalog_terminals())
            .await?;
        result.owner = Some(project_owner(self.identity_host(), &mut result.sessions));
        self.observe_session_rows(&result.sessions);
        Ok(result)
    }
}

/// A session works in an existing absolute directory.
fn session_dir(cwd: &std::path::Path) -> Result<(), AppError> {
    if cwd.is_absolute() && cwd.is_dir() {
        Ok(())
    } else {
        Err(AppError::PathNotAccessible(
            cwd.to_string_lossy().into_owned(),
        ))
    }
}

fn project_owner(host: &RuntimeHost, rows: &mut [AgentSession]) -> super::CatalogOwner {
    project_owner_rows(super::CatalogOwner::for_host(host), rows)
}

pub(super) fn project_owner_rows(
    owner: super::CatalogOwner,
    rows: &mut [AgentSession],
) -> super::CatalogOwner {
    for row in rows {
        row.owner = Some(owner);
    }
    owner
}
