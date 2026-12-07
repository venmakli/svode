//! Host composition for agent sessions and connection holds (Stage 10 `02` C1/C3, `03` A1). An
//! agent's ACP entrypoint starts only at a lifecycle boundary and only for
//! an available agent: an open Sessions collection for the agents whose
//! catalogue is their ACP list, a process of such an agent running in a
//! terminal of Svode (DF-225 R1), the user's explicit check, an agent chosen
//! in a new session draft (with the session it creates early where the
//! agent has evidence for it), the creation of a session and opening one in
//! the chat; a Routine launch acquires a connection of its own provenance
//! through the same host. Sharing by launch plan, the provenance split
//! and closing for idleness belong to the runtime. The draft hold is the one
//! draft-session seam: a new session draft, an Actor binding and the
//! device's default agent hold an agent in a Space this way (Stage 11 `03`).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use svode_core::process::execution_scope::{ExecutionScopePlan, ExecutionScopeWitness};
use svode_core::runtime::session_origin::PendingSessionOrigin;

use super::AgentSetupHost;
use crate::activity::WriterState;
use crate::adapters::LaunchUnavailable;
use crate::custom::CustomAgentDefinition;
use crate::identity::SessionKey;
use crate::native_settings::{NativeSessionSettings, SessionValues, session_values};
use crate::prompt::PromptPart;
use crate::runtime::FirstPromptSelection;
use crate::turns::{TurnHold, TurnMark};
use crate::writer::{ExternalLiveness, UnknownLiveness, Writer, WriterRefusal};
use crate::{
    AcpLaunch, AgentCheck, AgentInfo, AgentRuntime, AgentRuntimeError, ConnectionLease,
    ExistingSessionDirectory, LaunchRefused, LaunchValues, SessionSubscription, SessionTurnWitness,
    SettingValue,
};
use svode_core::agent_adapters::AgentAdapterKind;
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

use super::drafts::DraftStore;
use super::session_types::{ActivityMessage, DraftAgent, OpenIntent, SessionOpening};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AgentClientId(u64);

pub type PlanFuture<'a> =
    Pin<Box<dyn Future<Output = Result<AcpLaunch, LaunchUnavailable>> + Send + 'a>>;
pub type KeepFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// What the host knows about agents: which ones list their catalogue over
/// ACP, how an available one launches and what it keeps of what agents
/// declared.
pub trait LaunchPlanner: Send + Sync {
    /// Agents whose `session/list` is their declared catalogue source.
    fn catalog_agents(&self) -> Vec<String>;
    /// The launch plan of an available agent, or why it is not available;
    /// starts nothing.
    fn plan<'a>(&'a self, agent: &'a str) -> PlanFuture<'a>;
    /// The launch plan of a custom agent's definition before it is saved;
    /// what it declares is no saved agent's.
    fn plan_draft(&self, definition: CustomAgentDefinition) -> PlanFuture<'_>;
    /// What the host keeps of what agents declared: the runtime knows it
    /// before they start.
    fn declarations(&self) -> Vec<(String, AgentInfo)>;
    /// The agent declared `info` in an `initialize` of `launch`; a host that
    /// keeps it does so while `launch` is still the agent's plan.
    fn keep_declared<'a>(&'a self, launch: &'a AcpLaunch, info: &'a AgentInfo) -> KeepFuture<'a>;
}

impl LaunchPlanner for AgentSetupHost {
    fn catalog_agents(&self) -> Vec<String> {
        AgentSetupHost::catalog_agents(self)
    }

    fn plan<'a>(&'a self, agent: &'a str) -> PlanFuture<'a> {
        Box::pin(AgentSetupHost::plan(self, agent))
    }

    fn plan_draft(&self, definition: CustomAgentDefinition) -> PlanFuture<'_> {
        Box::pin(AgentSetupHost::plan_draft(self, definition))
    }

    fn declarations(&self) -> Vec<(String, AgentInfo)> {
        AgentSetupHost::declarations(self)
    }

    fn keep_declared<'a>(&'a self, launch: &'a AcpLaunch, info: &'a AgentInfo) -> KeepFuture<'a> {
        Box::pin(AgentSetupHost::keep_declared(self, launch, info))
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConnectRefusal {
    #[error(transparent)]
    Unavailable(LaunchUnavailable),
    #[error(transparent)]
    Failed(AgentRuntimeError),
}

pub struct AgentSessionHost {
    runtime: AgentRuntime,
    planner: Box<dyn LaunchPlanner>,
    next_id: AtomicU64,
    executor: Handle,
    resources: Arc<Mutex<ClientResources>>,
}

#[derive(Default)]
struct ClientResources {
    clients: HashSet<AgentClientId>,
    catalog: CatalogDemand,
    drafts: HashMap<u64, DraftHold>,
    deliveries: HashMap<u64, Delivery>,
}

struct Delivery {
    client: AgentClientId,
    task: JoinHandle<()>,
}

struct DraftHold {
    client: AgentClientId,
    agent: String,
    _lease: ConnectionLease,
    cwd: PathBuf,
    /// The session the draft created before its first prompt. A consumed
    /// entry retains only its metadata until the existing hold is released.
    session: Option<Arc<DraftSession>>,
}

const DRAFT_READY: u8 = 0;
const DRAFT_SELECTED: u8 = 1;
const DRAFT_CONSUMED: u8 = 2;
const DRAFT_RETIRED: u8 = 3;

struct DraftSession {
    key: SessionKey,
    selected: Option<Arc<FirstPromptSelection>>,
    // Part of this one existing draft entry, not another owner. The
    // prompt owner need not acquire the host resources mutex under the
    // writer/connection locks. Release or actual acceptance wins once.
    disposition: AtomicU8,
}

impl DraftSession {
    fn ready(&self) -> bool {
        self.disposition.load(Ordering::Acquire) == DRAFT_READY
    }

    fn selected(&self) -> bool {
        self.disposition.load(Ordering::Acquire) == DRAFT_SELECTED
    }

    fn transition(&self, from: u8, to: u8) -> bool {
        self.disposition
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn reserve(self: &Arc<Self>) -> Option<Arc<DraftAttempt>> {
        self.transition(DRAFT_READY, DRAFT_SELECTED)
            .then(|| Arc::new(DraftAttempt(self.clone())))
    }

    fn consume_selected(&self) -> bool {
        self.transition(DRAFT_SELECTED, DRAFT_CONSUMED)
    }

    fn retire(&self) {
        // Release wins over either an idle draft or a selected attempt.
        // A prompt that already consumed the draft owns the user session.
        let _ = self
            .disposition
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                matches!(state, DRAFT_READY | DRAFT_SELECTED).then_some(DRAFT_RETIRED)
            });
    }

    fn consumed(&self) -> bool {
        self.disposition.load(Ordering::Acquire) == DRAFT_CONSUMED
    }
}

/// A single prepared start owns the existing draft selection through
/// awaited settings/origin/custody. Keep this metadata reservation with
/// the already-running blocking admission too: dropping its async caller
/// cannot let another attempt reuse the same selection while it runs.
/// Cancellation/refusal returns it only if release/acceptance did not win.
struct DraftAttempt(Arc<DraftSession>);

impl Drop for DraftAttempt {
    fn drop(&mut self) {
        self.0.transition(DRAFT_SELECTED, DRAFT_READY);
    }
}

/// In-process hook of the selected first-prompt owner, never a transport
/// credential. The verification runs outside writer/RPC locks. Currentness
/// and acceptance run inside the actual prompt boundary: only synchronous
/// in-process owner checks and the existing atomic draft selection commit
/// are permitted there. The hook must not re-enter the agent runtime.
pub trait FirstPromptObserver: Send + Sync {
    fn verify_selected(&self, _session: &SessionKey, _cwd: &Path) -> Result<(), AgentRuntimeError> {
        Ok(())
    }

    fn current(&self) -> bool {
        true
    }

    /// The callback must consume the exact selection only when its own
    /// checks agree, and commit its remaining in-process state without a
    /// fallible step after consumption. Returning Ok without consuming
    /// is refused by the runtime.
    fn accept(
        &self,
        witness: SessionTurnWitness,
        consume: &mut dyn FnMut() -> bool,
    ) -> Result<(), AgentRuntimeError>;
}

impl<F: Fn(SessionTurnWitness) + Send + Sync> FirstPromptObserver for F {
    fn accept(
        &self,
        witness: SessionTurnWitness,
        consume: &mut dyn FnMut() -> bool,
    ) -> Result<(), AgentRuntimeError> {
        if !consume() {
            return Err(selection_refused());
        }
        self(witness);
        Ok(())
    }
}

struct PreparedFirstPrompt {
    selected: Arc<FirstPromptSelection>,
    accepted: Arc<dyn FirstPromptObserver>,
}

/// What creating a session from a draft did.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SessionStart {
    /// The agent created the session and the runtime accepted its first
    /// prompt as turn `turn_id`.
    Started {
        session: SessionKey,
        turn_id: String,
    },
    /// The agent is no longer available; nothing started.
    Unavailable { reason: LaunchUnavailable },
}

/// Open Sessions collections, the agents running in terminals of Svode and
/// the catalogue connections they keep, one per agent.
#[derive(Default)]
struct CatalogDemand {
    /// Hold id → client.
    holds: HashMap<u64, AgentClientId>,
    /// Agents whose process runs in a terminal of Svode (DF-225 R1).
    terminals: HashSet<String>,
    leases: HashMap<String, ConnectionLease>,
}

impl CatalogDemand {
    /// An open collection keeps every catalogue agent, a terminal its own.
    fn holds_agent(&self, agent: &str) -> bool {
        !self.holds.is_empty() || self.terminals.contains(agent)
    }

    fn release_unheld(&mut self) {
        let collection = !self.holds.is_empty();
        let terminals = &self.terminals;
        self.leases
            .retain(|agent, _| collection || terminals.contains(agent));
    }
}

impl AgentSessionHost {
    /// Compose the installation's agent runtime with its existing draft store.
    pub fn for_installation(data_dir: &Path, planner: AgentSetupHost, executor: Handle) -> Self {
        let runtime = AgentRuntime::default();
        let (drafts, kept) = DraftStore::load(data_dir);
        runtime.host_drafts(Arc::new(drafts), kept.declarations, kept.pending_deletions);
        Self::new(runtime, planner, executor)
    }

    pub fn new(
        runtime: AgentRuntime,
        planner: impl LaunchPlanner + 'static,
        executor: Handle,
    ) -> Self {
        for (agent, info) in planner.declarations() {
            runtime.restore_declared(&agent, Some(info));
        }
        Self {
            runtime,
            planner: Box::new(planner),
            next_id: AtomicU64::new(0),
            executor,
            resources: Arc::default(),
        }
    }

    pub fn runtime(&self) -> &AgentRuntime {
        &self.runtime
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn open_client(&self) -> AgentClientId {
        let client = AgentClientId(self.next_id());
        self.resources.lock().unwrap().clients.insert(client);
        client
    }

    /// Start a separately attributed launch. The caller keeps the lease while
    /// recording its run and sends the first prompt through this same runtime.
    pub async fn launch_session(
        &self,
        launch_id: &str,
        launch: AcpLaunch,
        cwd: &Path,
        values: &LaunchValues,
    ) -> Result<(SessionKey, ConnectionLease), LaunchRefused> {
        self.launch_session_with(launch_id, cwd, values, self.runtime.acquire(launch))
            .await
    }

    /// The same writer claim and session promotion as an ordinary launch,
    /// but using the fresh prepared process owner and the host's durable
    /// admission binding before any external program can run.
    pub async fn launch_prepared_session<F, Fut>(
        &self,
        launch_id: &str,
        launch: AcpLaunch,
        cwd: &Path,
        values: &LaunchValues,
        plan: ExecutionScopePlan,
        commit_binding: F,
    ) -> Result<(SessionKey, ConnectionLease), LaunchRefused>
    where
        F: FnOnce(ExecutionScopeWitness) -> Fut,
        Fut: Future<Output = Result<(), AgentRuntimeError>>,
    {
        self.launch_session_with(
            launch_id,
            cwd,
            values,
            self.runtime.connect_prepared(launch, plan, commit_binding),
        )
        .await
    }

    async fn launch_session_with(
        &self,
        launch_id: &str,
        cwd: &Path,
        values: &LaunchValues,
        acquire: impl Future<Output = Result<ConnectionLease, AgentRuntimeError>>,
    ) -> Result<(SessionKey, ConnectionLease), LaunchRefused> {
        let before_session = |error| LaunchRefused { error, left: None };
        let claim = self
            .runtime
            .writers()
            .claim_launch(launch_id, Writer::Acp)
            .map_err(|refusal| before_session(AgentRuntimeError::WriterRefused { refusal }))?;
        let lease = acquire.await.map_err(before_session)?;
        match self
            .runtime
            .new_launch_session(lease.connection(), cwd, values, claim)
            .await
        {
            Ok(session) => Ok((session, lease)),
            Err(refused) => {
                if lease.execution_scope().is_some() {
                    let _ = self.runtime.close_connection(lease.connection()).await;
                }
                Err(refused)
            }
        }
    }

    pub async fn shutdown(&self) {
        // The runtime owns the final stop and any session outcome. Client
        // deliveries stay alive long enough to see it.
        self.runtime.shutdown().await;
        let resources = std::mem::take(&mut *self.resources.lock().unwrap());
        for delivery in resources.deliveries.into_values() {
            delivery.task.abort();
        }
    }

    async fn acquire(&self, agent: &str) -> Result<ConnectionLease, ConnectRefusal> {
        Ok(self.acquire_launch(agent).await?.0)
    }

    /// The lease and the evidence of the launch plan it was acquired for.
    async fn acquire_launch(
        &self,
        agent: &str,
    ) -> Result<(ConnectionLease, AcpLaunch), ConnectRefusal> {
        let launch = self
            .planner
            .plan(agent)
            .await
            .map_err(ConnectRefusal::Unavailable)?;
        let lease = self
            .runtime
            .acquire(launch.clone())
            .await
            .map_err(ConnectRefusal::Failed)?;
        if let Some(info) = self
            .runtime
            .connection_status(lease.connection())
            .and_then(|status| status.agent)
        {
            self.planner.keep_declared(&launch, &info).await;
        }
        Ok((lease, launch))
    }

    /// The user's explicit check: start, `initialize`, close unless the
    /// connection has another reason to live.
    pub async fn check(&self, agent: &str) -> AgentCheck {
        let launch = match self.planner.plan(agent).await {
            Ok(launch) => launch,
            Err(reason) => return AgentCheck::Unavailable { reason },
        };
        let check = self.runtime.check(launch.clone()).await;
        if let AgentCheck::Ready { agent: info } = &check {
            self.planner.keep_declared(&launch, info).await;
        }
        check
    }

    /// A new session draft chose `agent` (Stage 10 `04`, a C1 boundary): its
    /// connection starts and stays while the hold lives, and the outcome is
    /// what the draft shows before the first prompt. Only a ready agent
    /// gets a hold. For an agent with evidence that `session/new` without a
    /// prompt leaves nothing in its native store, the draft's session is
    /// created in `cwd` now, so its settings and commands show in the
    /// draft; the catalogue lists it only after its first prompt.
    pub async fn hold_draft(&self, client: AgentClientId, agent: &str, cwd: &Path) -> DraftAgent {
        let refused = |check| DraftAgent {
            hold: None,
            check,
            session: None,
            keeps_values_until_send: false,
        };
        let closed = || {
            refused(AgentCheck::FailedToStart {
                message: AgentRuntimeError::ConnectionClosed.to_string(),
            })
        };
        if !self.resources.lock().unwrap().clients.contains(&client) {
            return closed();
        }
        let (lease, launch) = match self.acquire_launch(agent).await {
            Ok(acquired) => acquired,
            Err(ConnectRefusal::Unavailable(reason)) => {
                return refused(AgentCheck::Unavailable { reason });
            }
            Err(ConnectRefusal::Failed(AgentRuntimeError::AuthRequired { message })) => {
                return refused(AgentCheck::AuthRequired { message });
            }
            Err(ConnectRefusal::Failed(error)) => {
                return refused(AgentCheck::FailedToStart {
                    message: error.to_string(),
                });
            }
        };
        let Some(info) = self
            .runtime
            .connection_status(lease.connection())
            .and_then(|status| status.agent)
        else {
            return refused(AgentCheck::FailedToStart {
                message: AgentRuntimeError::ConnectionClosed.to_string(),
            });
        };
        let mut session = None;
        if launch.draft_session.opens() {
            match self
                .runtime
                .new_draft_session_selected(lease.connection(), cwd)
                .await
            {
                Ok((key, selected)) => {
                    session = Some(Arc::new(DraftSession {
                        key,
                        selected: selected.map(Arc::new),
                        disposition: AtomicU8::new(DRAFT_READY),
                    }))
                }
                Err(AgentRuntimeError::AuthRequired { message }) => {
                    return refused(AgentCheck::AuthRequired { message });
                }
                // The agent no longer declares the deletion its draft needs.
                Err(AgentRuntimeError::DraftUnsupported) => {}
                // The settings then show from the last declarations or
                // after the first send.
                Err(error) => {
                    tracing::warn!("the draft session of {agent} was not created: {error}")
                }
            }
        }
        let key = session.as_ref().map(|session| session.key.clone());
        let hold = self.next_id();
        let draft = DraftHold {
            client,
            agent: agent.to_string(),
            _lease: lease,
            cwd: cwd.to_path_buf(),
            session,
        };
        let mut resources = self.resources.lock().unwrap();
        if !resources.clients.contains(&client) {
            drop(resources);
            self.close_draft(draft);
            return closed();
        }
        resources.drafts.insert(hold, draft);
        DraftAgent {
            keeps_values_until_send: key.is_some() && !launch.draft_session.changes_values(),
            hold: Some(hold),
            check: AgentCheck::Ready { agent: info },
            session: key,
        }
    }

    /// The draft closed, chose another agent or Space, or became a session.
    pub fn release_draft(&self, client: AgentClientId, hold: u64) {
        let mut resources = self.resources.lock().unwrap();
        if let Some(draft) = resources.drafts.get(&hold)
            && draft.client == client
            && let Some(draft) = resources.drafts.remove(&hold)
        {
            if let Some(session) = &draft.session {
                session.retire();
            }
            drop(resources);
            self.close_draft(draft);
        }
    }

    /// A draft session that never got its prompt is closed, and deleted
    /// where the agent's evidence needs it; one that became the user's
    /// session is not the draft's any more.
    fn close_draft(&self, draft: DraftHold) {
        let Some(session) = draft.session else {
            return;
        };
        session.retire();
        if session.consumed() {
            return;
        }
        let runtime = self.runtime.clone();
        self.executor.spawn(async move {
            let _lease = draft._lease;
            let closed = match &session.selected {
                Some(selected) => runtime.release_selected_first(selected).await,
                None => runtime.release_session(&session.key).await,
            };
            if let Err(error) = closed {
                tracing::warn!("a draft session was not closed: {error}");
            }
        });
    }

    /// Creates a session of `agent` in `cwd` with the draft's setting values
    /// and sends its first prompt: the first send of a new session draft.
    /// A session the draft `hold` created for this agent and `cwd` takes the
    /// prompt instead, once the draft's values it does not have yet apply —
    /// all of them for an agent whose draft keeps its values until the first
    /// prompt; a refused value keeps it without a prompt. If it is gone, a
    /// new one is created. The session enters the catalogue
    /// once the prompt is accepted; a prompt linking a missing file creates
    /// no session. The first turn carries `mark`, the request of the draft
    /// such as «Зафиксировать с агентом» (Stage 11 1.E).
    pub async fn start_session_with(
        &self,
        client: AgentClientId,
        agent: &str,
        cwd: &Path,
        settings: &[SettingValue],
        prompt: &[PromptPart],
        hold: Option<u64>,
        mark: Option<TurnMark>,
        origin: Option<PendingSessionOrigin>,
    ) -> Result<SessionStart, AgentRuntimeError> {
        self.start_session_holding(
            client, agent, cwd, settings, prompt, hold, mark, origin, None,
        )
        .await
    }

    pub async fn start_session_holding(
        &self,
        client: AgentClientId,
        agent: &str,
        cwd: &Path,
        settings: &[SettingValue],
        prompt: &[PromptPart],
        hold: Option<u64>,
        mark: Option<TurnMark>,
        origin: Option<PendingSessionOrigin>,
        turn_hold: Option<TurnHold>,
    ) -> Result<SessionStart, AgentRuntimeError> {
        self.start_session_admitted(
            client, agent, cwd, settings, prompt, hold, mark, origin, turn_hold, None,
        )
        .await
    }

    pub async fn start_session_admitted(
        &self,
        client: AgentClientId,
        agent: &str,
        cwd: &Path,
        settings: &[SettingValue],
        prompt: &[PromptPart],
        hold: Option<u64>,
        mark: Option<TurnMark>,
        origin: Option<PendingSessionOrigin>,
        turn_hold: Option<TurnHold>,
        admission: Option<Arc<dyn crate::prompt::PromptAdmission>>,
    ) -> Result<SessionStart, AgentRuntimeError> {
        Box::pin(self.start_session_inner(
            client, agent, cwd, settings, prompt, hold, mark, origin, turn_hold, admission, None,
        ))
        .await
    }

    /// Selects the same existing client-owned draft or actual fresh
    /// session/new path. Only this internal prepared producer receives
    /// the real first-turn witness, never an arbitrary unprompted key.
    pub async fn start_session_observed(
        &self,
        client: AgentClientId,
        agent: &str,
        cwd: &Path,
        settings: &[SettingValue],
        prompt: &[PromptPart],
        hold: Option<u64>,
        mark: Option<TurnMark>,
        origin: Option<PendingSessionOrigin>,
        turn_hold: Option<TurnHold>,
        admission: Option<Arc<dyn crate::prompt::PromptAdmission>>,
        accepted: Arc<dyn FirstPromptObserver>,
    ) -> Result<SessionStart, AgentRuntimeError> {
        Box::pin(self.start_session_inner(
            client,
            agent,
            cwd,
            settings,
            prompt,
            hold,
            mark,
            origin,
            turn_hold,
            admission,
            Some(accepted),
        ))
        .await
    }

    async fn start_session_inner(
        &self,
        client: AgentClientId,
        agent: &str,
        cwd: &Path,
        settings: &[SettingValue],
        prompt: &[PromptPart],
        hold: Option<u64>,
        mark: Option<TurnMark>,
        origin: Option<PendingSessionOrigin>,
        turn_hold: Option<TurnHold>,
        admission: Option<Arc<dyn crate::prompt::PromptAdmission>>,
        accepted: Option<Arc<dyn FirstPromptObserver>>,
    ) -> Result<SessionStart, AgentRuntimeError> {
        crate::prompt::check(prompt)?;
        let origin = origin.map(Arc::new);
        // Both ordinary and prepared consumers select the same existing
        // draft generation before awaited values. A simultaneous exact
        // selection is the ordinary busy-turn refusal, never a second
        // fresh dispatch merely because the first holds the reservation.
        let attempt = self.reserve_draft_for(client, hold, agent, cwd, accepted.is_some())?;
        if let Some(draft) = attempt.as_ref().map(|attempt| attempt.0.clone()) {
            let session = draft.key.clone();
            let prepared = if let Some(accepted) = &accepted {
                Some(PreparedFirstPrompt {
                    selected: draft.selected.clone().ok_or_else(selection_refused)?,
                    accepted: accepted.clone(),
                })
            } else {
                None
            };
            let values = match &prepared {
                Some(prepared) => {
                    self.runtime
                        .apply_selected_first_values(&prepared.selected, settings, &|| {
                            attempt.as_ref().is_some_and(|attempt| attempt.0.selected())
                        })
                        .await
                }
                None => {
                    self.runtime
                        .apply_before_first_prompt(&session, settings)
                        .await
                }
            };
            let started = match values {
                Ok(()) => {
                    self.prompt_first(
                        &session,
                        prompt,
                        mark,
                        origin.clone(),
                        turn_hold.clone(),
                        admission.clone(),
                        prepared,
                        attempt.clone(),
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            match started {
                Ok(turn_id) => return Ok(SessionStart::Started { session, turn_id }),
                Err(
                    error @ (AgentRuntimeError::ConnectionClosed
                    | AgentRuntimeError::ConnectionNotFound
                    | AgentRuntimeError::SessionNotFound
                    | AgentRuntimeError::WriterRequired),
                ) => {
                    let closed = draft
                        .selected
                        .as_ref()
                        .is_some_and(|selected| self.runtime.selected_draft_closed(selected));
                    if accepted.is_some() {
                        if !closed || !draft.consume_selected() {
                            return Err(error);
                        }
                    } else if closed {
                        // Ordinary fallback remains available; a known
                        // closed old selection cannot later be revived as
                        // the prepared draft of another start.
                        draft.consume_selected();
                    }
                }
                Err(error) => return Err(error),
            }
        }
        let lease = match self.acquire(agent).await {
            Ok(lease) => lease,
            Err(ConnectRefusal::Unavailable(reason)) => {
                return Ok(SessionStart::Unavailable { reason });
            }
            Err(ConnectRefusal::Failed(error)) => return Err(error),
        };
        let prepared = if let Some(accepted) = accepted {
            Some(PreparedFirstPrompt {
                selected: Arc::new(
                    self.runtime
                        .create_selected_session(lease.connection(), cwd, settings, origin.clone())
                        .await?,
                ),
                accepted,
            })
        } else {
            None
        };
        let session = match &prepared {
            Some(prepared) => prepared.selected.session().clone(),
            None => {
                self.runtime
                    .create_session(lease.connection(), cwd, settings, origin)
                    .await?
            }
        };
        // Keep the caller's existing claim through cleanup when the
        // prompt is refused. Origin/settings are already applied to a
        // fresh session. Never close a replacement of a selected key.
        let selected = prepared.as_ref().map(|prepared| prepared.selected.clone());
        match self
            .prompt_first(
                &session,
                prompt,
                mark,
                None,
                turn_hold.clone(),
                admission,
                prepared,
                None,
            )
            .await
        {
            Ok(turn_id) => Ok(SessionStart::Started { session, turn_id }),
            Err(error) => {
                match selected {
                    Some(selected) => {
                        let _ = self.runtime.release_selected_first(&selected).await;
                    }
                    None => {
                        let _ = self.runtime.release_session(&session).await;
                    }
                }
                Err(error)
            }
        }
    }

    async fn prompt_first(
        &self,
        session: &SessionKey,
        prompt: &[PromptPart],
        mark: Option<TurnMark>,
        origin: Option<Arc<PendingSessionOrigin>>,
        turn_hold: Option<TurnHold>,
        admission: Option<Arc<dyn crate::prompt::PromptAdmission>>,
        prepared: Option<PreparedFirstPrompt>,
        attempt: Option<Arc<DraftAttempt>>,
    ) -> Result<String, AgentRuntimeError> {
        let version_work = svode_core::git::version_context::VersionWork::current();
        let Some(origin) = origin else {
            return Self::admit_first(
                &self.runtime,
                session,
                prompt,
                mark,
                None,
                turn_hold,
                version_work,
                admission.as_deref(),
                prepared,
                attempt,
            );
        };
        let runtime = self.runtime.clone();
        let session = session.clone();
        let prompt = prompt.to_vec();
        self.executor
            .spawn_blocking(move || {
                Self::admit_first(
                    &runtime,
                    &session,
                    &prompt,
                    mark,
                    Some(&origin),
                    turn_hold,
                    version_work,
                    admission.as_deref(),
                    prepared,
                    attempt,
                )
            })
            .await
            .map_err(crate::runtime::origin_error)?
    }

    fn admit_first(
        runtime: &AgentRuntime,
        session: &SessionKey,
        prompt: &[PromptPart],
        mark: Option<TurnMark>,
        origin: Option<&PendingSessionOrigin>,
        turn_hold: Option<TurnHold>,
        version_work: Option<svode_core::git::version_context::VersionWork>,
        admission: Option<&dyn crate::prompt::PromptAdmission>,
        prepared: Option<PreparedFirstPrompt>,
        attempt: Option<Arc<DraftAttempt>>,
    ) -> Result<String, AgentRuntimeError> {
        if let Some(prepared) = prepared {
            runtime.prompt_selected_first(
                &prepared.selected,
                prompt,
                mark,
                origin,
                turn_hold,
                version_work,
                admission,
                || {
                    prepared
                        .accepted
                        .verify_selected(prepared.selected.session(), prepared.selected.workdir())
                },
                || {
                    prepared.accepted.current()
                        && attempt.as_ref().is_none_or(|draft| draft.0.selected())
                },
                || {
                    attempt
                        .as_ref()
                        .is_none_or(|draft| draft.0.consume_selected())
                },
                |witness, consume| prepared.accepted.accept(witness, consume),
            )
        } else {
            let result = runtime.prompt_admitted(
                session,
                prompt,
                mark,
                origin,
                turn_hold,
                version_work,
                admission,
            );
            if result.is_ok()
                && let Some(attempt) = attempt
            {
                // Even if an async caller dropped while the existing
                // blocking origin path ran, the accepted ordinary send
                // consumes its actual draft. No prepared attempt can
                // reuse it or interleave its values.
                attempt.0.consume_selected();
            }
            result
        }
    }

    fn draft_for(
        &self,
        client: AgentClientId,
        hold: u64,
        agent: &str,
        cwd: &Path,
    ) -> Option<Arc<DraftSession>> {
        let resources = self.resources.lock().unwrap();
        let draft = resources.drafts.get(&hold)?;
        let session = draft.session.as_ref()?;
        (draft.client == client && draft.agent == agent && draft.cwd == cwd && session.ready())
            .then(|| session.clone())
    }

    fn reserve_draft_for(
        &self,
        client: AgentClientId,
        hold: Option<u64>,
        agent: &str,
        cwd: &Path,
        prepared: bool,
    ) -> Result<Option<Arc<DraftAttempt>>, AgentRuntimeError> {
        let resources = self.resources.lock().unwrap();
        if prepared && !resources.clients.contains(&client) {
            return Err(AgentRuntimeError::ConnectionClosed);
        }
        let Some(hold) = hold else {
            return Ok(None);
        };
        let Some(draft) = resources
            .drafts
            .get(&hold)
            .filter(|draft| draft.client == client && draft.agent == agent && draft.cwd == cwd)
        else {
            return if prepared {
                Err(selection_refused())
            } else {
                Ok(None)
            };
        };
        let Some(session) = &draft.session else {
            return Ok(None);
        };
        if session.selected() {
            return Err(AgentRuntimeError::TurnActive);
        }
        if !session.ready() {
            return if prepared {
                Err(selection_refused())
            } else {
                Ok(None)
            };
        }
        session
            .reserve()
            .map(Some)
            .ok_or(AgentRuntimeError::TurnActive)
    }

    /// The session the draft `hold` created for `agent` in `cwd`.
    pub fn draft_session_for(
        &self,
        client: AgentClientId,
        hold: u64,
        agent: &str,
        cwd: &Path,
    ) -> Option<SessionKey> {
        self.draft_for(client, hold, agent, cwd)
            .map(|draft| draft.key.clone())
    }

    /// Opens an existing session of `agent` in the chat, a C1 boundary: a
    /// session the runtime drives is followed as it is; otherwise its
    /// history is read without a writer where the agent has evidence for
    /// it, also while another process may run a turn of it (`turn_open` by
    /// the native status, DF-177 R1), else the session is attached with the
    /// writer. `intent` other than reading attaches it right away; with
    /// unknown liveness a send attaches it unless a turn is open, and a
    /// confirmation always does (DF-231). `liveness` and `turn_open` are
    /// read for this call. `settings` is the plan the session
    /// is attached with (DF-171 R1); reading it takes none, and a session
    /// read without a writer carries the values its `native` settings match
    /// (R2). Opening never sends a prompt, and a session a managed terminal
    /// drives is left to it.
    pub async fn open_session<'a>(
        &self,
        agent: &str,
        session: &SessionKey,
        directory: impl Into<ExistingSessionDirectory<'a>>,
        liveness: ExternalLiveness,
        turn_open: bool,
        intent: OpenIntent,
        settings: &[SettingValue],
        native: Option<&NativeSessionSettings>,
    ) -> Result<SessionOpening, AgentRuntimeError> {
        let directory = directory.into();
        if self.runtime.writers().writer(session) == Some(Writer::Pty) {
            return Ok(SessionOpening::TerminalActive);
        }
        let lease = match self.acquire(agent).await {
            Ok(lease) => lease,
            Err(ConnectRefusal::Unavailable(reason)) => {
                return Ok(SessionOpening::Unavailable { reason });
            }
            Err(ConnectRefusal::Failed(error)) => {
                return opening(Err(error), session, liveness, turn_open);
            }
        };
        if intent == OpenIntent::Read {
            match self
                .runtime
                .read_session(lease.connection(), session, directory, liveness, turn_open)
                .await
            {
                Err(AgentRuntimeError::ReadOnlyUnsupported) => {}
                read => {
                    let read = opening(read, session, liveness, turn_open)?;
                    return Ok(self.with_session_values(read, agent, native));
                }
            }
        }
        let unknown = match intent {
            OpenIntent::Read => UnknownLiveness::NotConfirmed,
            // A turn another process may still run is attached only once
            // the user confirms it.
            OpenIntent::Send if turn_open => UnknownLiveness::NotConfirmed,
            OpenIntent::Send | OpenIntent::Confirmed => UnknownLiveness::Confirmed,
        };
        let attached = self
            .runtime
            .open_session(
                lease.connection(),
                session,
                directory,
                liveness,
                unknown,
                settings,
            )
            .await;
        opening(attached, session, liveness, turn_open)
    }

    /// A session the opening read without a writer, with the declared values
    /// its native settings match by the agent's dialect.
    fn with_session_values(
        &self,
        opening: SessionOpening,
        agent: &str,
        native: Option<&NativeSessionSettings>,
    ) -> SessionOpening {
        let (
            SessionOpening::Opened {
                session, liveness, ..
            },
            Some(native),
            Some(adapter),
        ) = (&opening, native, AgentAdapterKind::from_id(agent))
        else {
            return opening;
        };
        let Ok(read) = self.runtime.watch(session) else {
            return opening;
        };
        if read.snapshot.writer != WriterState::None {
            return opening;
        }
        let values = session_values(adapter, &read.snapshot.settings, native);
        SessionOpening::Opened {
            session: session.clone(),
            liveness: *liveness,
            session_values: (values != SessionValues::default()).then_some(values),
        }
    }

    /// The chat no longer drives the session, e.g. to continue it in the
    /// terminal; refused during a turn.
    pub async fn release_session(&self, session: &SessionKey) -> Result<(), AgentRuntimeError> {
        self.runtime.release_session(session).await
    }

    /// The user's check of a custom agent's definition before it is saved.
    pub async fn check_draft(&self, definition: CustomAgentDefinition) -> AgentCheck {
        match self.planner.plan_draft(definition).await {
            Ok(launch) => self.runtime.check(launch).await,
            Err(reason) => AgentCheck::Unavailable { reason },
        }
    }

    /// Holds catalogue connections for one open Sessions collection.
    pub fn hold_catalog(&self, client: AgentClientId) -> Result<u64, AgentRuntimeError> {
        let mut resources = self.resources.lock().unwrap();
        if !resources.clients.contains(&client) {
            return Err(AgentRuntimeError::ConnectionClosed);
        }
        let hold = self.next_id();
        resources.catalog.holds.insert(hold, client);
        Ok(hold)
    }

    /// Releases a collection's hold. Other collections and managed terminal
    /// processes retain their own reasons to hold the same connection.
    pub fn release_catalog(&self, client: AgentClientId, hold: u64) {
        let mut resources = self.resources.lock().unwrap();
        let catalog = &mut resources.catalog;
        if catalog.holds.get(&hold) == Some(&client) {
            catalog.holds.remove(&hold);
            catalog.release_unheld();
        }
    }

    /// The agents whose process runs in a terminal of Svode now (DF-225 R1):
    /// each keeps its catalogue connection as an open collection does, one
    /// however many terminals run it, and an agent no terminal runs any more
    /// is left to close after its idle time unless a collection keeps it.
    /// Returns the agents held from now on whose connection is not open, for
    /// the caller to raise; an agent that does not list its catalogue or
    /// declared no list is not held.
    pub fn hold_terminal_agents(&self, agents: impl IntoIterator<Item = String>) -> Vec<String> {
        let listing = self.listing_catalog_agents();
        let agents = agents
            .into_iter()
            .filter(|agent| listing.contains(agent))
            .collect::<HashSet<_>>();
        let mut resources = self.resources.lock().unwrap();
        let catalog = &mut resources.catalog;
        let previous = std::mem::replace(&mut catalog.terminals, agents);
        catalog.release_unheld();
        let mut raised = catalog
            .terminals
            .iter()
            .filter(|agent| !previous.contains(*agent))
            .filter(|agent| {
                !catalog
                    .leases
                    .get(*agent)
                    .is_some_and(ConnectionLease::is_open)
            })
            .cloned()
            .collect::<Vec<_>>();
        raised.sort();
        raised
    }

    /// Detach a client and its interests. Active turns and interactions
    /// remain in the runtime for any client that next follows the session.
    pub fn release_client(&self, client: AgentClientId) {
        let drafts = {
            let mut resources = self.resources.lock().unwrap();
            resources.clients.remove(&client);
            resources.deliveries.retain(|_, delivery| {
                if delivery.client == client {
                    delivery.task.abort();
                    false
                } else {
                    true
                }
            });
            resources.catalog.holds.retain(|_, owner| *owner != client);
            resources.catalog.release_unheld();
            let drafts = &mut resources.drafts;
            let holds: Vec<_> = drafts
                .iter()
                .filter_map(|(hold, draft)| (draft.client == client).then_some(*hold))
                .collect();
            holds
                .into_iter()
                .filter_map(|hold| {
                    let draft = drafts.remove(&hold)?;
                    if let Some(session) = &draft.session {
                        session.retire();
                    }
                    Some(draft)
                })
                .collect::<Vec<_>>()
        };
        for draft in drafts {
            self.close_draft(draft);
        }
    }

    /// Deliver a session snapshot, followed by its deltas in sequence order.
    pub fn subscribe(
        &self,
        client: AgentClientId,
        session: &SessionKey,
        send: impl FnMut(ActivityMessage) -> bool + Send + 'static,
    ) -> Result<u64, AgentRuntimeError> {
        self.deliver(client, self.runtime.subscribe(session)?, send)
    }

    fn deliver(
        &self,
        client: AgentClientId,
        subscription: SessionSubscription,
        send: impl FnMut(ActivityMessage) -> bool + Send + 'static,
    ) -> Result<u64, AgentRuntimeError> {
        let mut resources = self.resources.lock().unwrap();
        if !resources.clients.contains(&client) {
            return Err(AgentRuntimeError::ConnectionClosed);
        }

        let id = self.next_id();
        let registry = Arc::downgrade(&self.resources);
        // Register under the same lock used by the task on completion.
        let task = self.executor.spawn(async move {
            forward(subscription, send).await;
            if let Some(registry) = registry.upgrade() {
                registry.lock().unwrap().deliveries.remove(&id);
            }
        });
        resources.deliveries.insert(id, Delivery { client, task });
        Ok(id)
    }

    pub fn unsubscribe(&self, client: AgentClientId, id: u64) {
        let mut resources = self.resources.lock().unwrap();
        if resources
            .deliveries
            .get(&id)
            .is_some_and(|delivery| delivery.client == client)
            && let Some(delivery) = resources.deliveries.remove(&id)
        {
            delivery.task.abort();
        }
    }

    #[cfg(test)]
    fn subscription_count(&self) -> usize {
        self.resources.lock().unwrap().deliveries.len()
    }

    /// A disabled agent's catalogue is no longer kept.
    pub fn forget_agent(&self, agent: &str) {
        self.resources.lock().unwrap().catalog.leases.remove(agent);
    }

    /// Agents whose catalogue connection an open collection or a terminal
    /// of Svode running them needs; none while neither is. An agent that
    /// declared no list, in this process or as the host keeps it, is not
    /// started for it again.
    pub fn held_catalog_agents(&self) -> Vec<String> {
        let resources = self.resources.lock().unwrap();
        let catalog = &resources.catalog;
        if catalog.holds.is_empty() && catalog.terminals.is_empty() {
            return Vec::new();
        }
        let collection = !catalog.holds.is_empty();
        let terminals = catalog.terminals.clone();
        drop(resources);
        self.listing_catalog_agents()
            .into_iter()
            .filter(|agent| collection || terminals.contains(agent))
            .collect()
    }

    /// Agents whose list is their catalogue, but for those that declared
    /// no list.
    fn listing_catalog_agents(&self) -> Vec<String> {
        self.planner
            .catalog_agents()
            .into_iter()
            .filter(|agent| {
                self.runtime
                    .declared(agent)
                    .is_none_or(|info| info.capabilities.list_sessions)
            })
            .collect()
    }

    /// Starts the agent's catalogue connection unless it is open: `true`
    /// when it is open for an open collection or a terminal running the
    /// agent, `false` when nothing holds it or the agent is not available,
    /// and the error when its connection failed to start.
    pub async fn raise_catalog_agent(&self, agent: &str) -> Result<bool, AgentRuntimeError> {
        {
            let resources = self.resources.lock().unwrap();
            let catalog = &resources.catalog;
            if !catalog.holds_agent(agent) {
                return Ok(false);
            }
            if catalog
                .leases
                .get(agent)
                .is_some_and(ConnectionLease::is_open)
            {
                return Ok(true);
            }
        }
        match self.acquire(agent).await {
            Ok(lease) => {
                let mut resources = self.resources.lock().unwrap();
                let catalog = &mut resources.catalog;
                // The collection may have closed or the process exited
                // meanwhile.
                if !catalog.holds_agent(agent) {
                    return Ok(false);
                }
                catalog.leases.insert(agent.to_string(), lease);
                Ok(true)
            }
            Err(ConnectRefusal::Unavailable(reason)) => {
                tracing::debug!("catalogue connection of {agent} is not available: {reason}");
                Ok(false)
            }
            Err(ConnectRefusal::Failed(error)) => {
                tracing::warn!("catalogue connection of {agent} was not started: {error}");
                Err(error)
            }
        }
    }
}

fn selection_refused() -> AgentRuntimeError {
    AgentRuntimeError::SessionOrigin {
        message: "The selected draft is no longer current".into(),
    }
}

/// The opening outcome of a runtime call; refusals the chat shows as states
/// are outcomes, other errors stay errors.
fn opening(
    result: Result<(), AgentRuntimeError>,
    session: &SessionKey,
    liveness: ExternalLiveness,
    turn_open: bool,
) -> Result<SessionOpening, AgentRuntimeError> {
    match result {
        Ok(()) => Ok(SessionOpening::Opened {
            session: session.clone(),
            liveness,
            session_values: None,
        }),
        Err(AgentRuntimeError::WriterRefused { refusal }) => Ok(match refusal {
            WriterRefusal::ConfirmationRequired => {
                SessionOpening::ConfirmationRequired { turn_open }
            }
            WriterRefusal::ExternalActive => SessionOpening::ExternalActive,
            WriterRefusal::WriterActive {
                writer: Writer::Pty,
            } => SessionOpening::TerminalActive,
            // Another connection of the runtime drives it; the chat follows
            // it by its key.
            WriterRefusal::WriterActive {
                writer: Writer::Acp,
            } => SessionOpening::Opened {
                session: session.clone(),
                liveness,
                session_values: None,
            },
        }),
        Err(AgentRuntimeError::OpenUnsupported | AgentRuntimeError::SessionNotFound) => {
            Ok(SessionOpening::Unsupported)
        }
        Err(AgentRuntimeError::AuthRequired { message }) => {
            Ok(SessionOpening::AuthRequired { message })
        }
        Err(error) => Err(error),
    }
}

async fn forward(subscription: SessionSubscription, mut send: impl FnMut(ActivityMessage) -> bool) {
    let SessionSubscription {
        snapshot,
        mut deltas,
    } = subscription;
    if !send(ActivityMessage::Snapshot(Box::new(snapshot))) {
        return;
    }
    loop {
        match deltas.recv().await {
            Ok(delta) => {
                if !send(ActivityMessage::Delta(delta)) {
                    return;
                }
            }
            // A seq gap tells the consumer to open a fresh snapshot.
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
