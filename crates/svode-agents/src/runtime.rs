//! Session runtime: agent connections and their sessions, turns, cancel and
//! pending interactions, independent of any mounted UI surface or window.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;
use svode_core::agent_adapters::AgentAdapterKind;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use svode_core::process::ProcessTreeRootObservation;
use svode_core::process::{
    ProcessTree, TreeStop,
    execution_scope::{ExecutionScopeObservation, ExecutionScopePlan, ExecutionScopeWitness},
};
use svode_core::runtime::session_origin::PendingSessionOrigin;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;

use crate::acp::normalize::{self, Normalized};
use crate::acp::rpc::{AUTH_REQUIRED, Incoming, RpcClient, RpcError};
use crate::acp::{self};
use crate::activity::{
    Change, ConnectionState, DetailOutcome, HistorySource, HistoryState, InteractionOption,
    InteractionState, MediaOutcome, PendingInteraction, QuestionField, SessionDelta,
    SessionSnapshot, SettingCategory, TurnPhase, WriterState,
};
use crate::adapters::LaunchUnavailable;
use crate::catalog::{
    self, CatalogChanged, CatalogConnection, CatalogNotices, ListBounds, RuntimeSession,
    SessionList,
};
use crate::drafts::{AgentDeclaration, DraftHost, DraftSession, LastDeclarations, PendingDeletion};
use crate::error::{AgentRuntimeError, SettingRefusal};
use crate::identity::SessionKey;
use crate::interaction::{self, AnswerOutcome, InteractionAnswer};
use crate::process;
use crate::projection::Projection;
use crate::prompt::{self, PromptPart};
use crate::registry::AdapterRuntimeRegistry;
use crate::status::{InteractionKind, StopReason};
use crate::turns::{TurnBoundary, TurnEnded, TurnHold, TurnMark, TurnObserver};
use crate::writer::{
    ExternalLiveness, UnknownLiveness, Writer, WriterClaim, WriterClaimWitness, WriterRefusal,
    WriterRegistry, WriterTarget,
};

/// Kept stderr of a starting agent, shown only when it fails to initialize.
const STDERR_TAIL_BYTES: usize = 4 * 1024;

/// How long the output an agent's root wrote before it exited is still
/// read when a descendant keeps that output open (DF-218 R2).
const ROOT_EXIT_DRAIN: Duration = Duration::from_millis(100);

/// Tunables of the runtime, not part of its contract.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Bound for every agent call except a prompt, which runs until the agent
    /// answers or the user cancels.
    pub request_timeout: Duration,
    /// Bound of the whole stop sequence when the host process exits.
    pub shutdown_budget: Duration,
    pub retention: Retention,
    pub list: ListBounds,
    /// How long a connection nothing needs stays open before it closes: no
    /// lease, no live turn and no session open in a surface. An agent
    /// process with an open session takes 0.5–1.1 GiB (E01).
    pub connection_idle: Duration,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(60),
            shutdown_budget: Duration::from_secs(3),
            retention: Retention::default(),
            list: ListBounds::default(),
            connection_idle: Duration::from_secs(2 * 60),
        }
    }
}

/// Retention bounds of session activity (Stage 10 `02` C4). Tunables with
/// provisional values until E01 measures real replays.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    /// Items one session keeps; beyond it the oldest turns are evicted.
    pub session_items: usize,
    /// Bytes of the compact items one session keeps.
    pub session_bytes: usize,
    /// Detail of one item; beyond it text keeps its head and tail and other
    /// detail is `too_large`. The text of an agent message is held whole.
    pub item_detail: usize,
    /// Data of one media segment without a file; beyond it the segment
    /// stays and its data is `too_large`.
    pub media_item: usize,
    /// Detail of all open sessions; beyond it the least recently opened
    /// sessions release theirs, except the text of agent messages.
    pub process_detail: usize,
    /// How long a session without a writer, a live turn or a subscriber is
    /// kept before it is released; opening it again replays it anew.
    pub idle_release: Duration,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            session_items: 2_000,
            session_bytes: 2 * 1024 * 1024,
            item_detail: 1024 * 1024,
            media_item: 16 * 1024 * 1024,
            process_detail: 128 * 1024 * 1024,
            idle_release: Duration::from_secs(5 * 60),
        }
    }
}

/// A checked working directory and, for Windows Qwen Code, the spelling
/// that addresses the same directory in its existing chat store.
#[derive(Clone, Copy)]
pub struct ExistingSessionDirectory<'a> {
    checked: &'a Path,
    qwen_cwd: Option<&'a Path>,
}

impl<'a> ExistingSessionDirectory<'a> {
    pub fn qwen(checked: &'a Path, qwen_cwd: &'a Path) -> Self {
        Self {
            checked,
            qwen_cwd: Some(qwen_cwd),
        }
    }

    fn request_cwd(self, adapter: Option<AgentAdapterKind>) -> &'a Path {
        if cfg!(windows) && adapter == Some(AgentAdapterKind::QwenCode) {
            self.qwen_cwd.unwrap_or(self.checked)
        } else {
            self.checked
        }
    }
}

impl<'a> From<&'a Path> for ExistingSessionDirectory<'a> {
    fn from(checked: &'a Path) -> Self {
        Self {
            checked,
            qwen_cwd: None,
        }
    }
}

impl<'a> From<&'a PathBuf> for ExistingSessionDirectory<'a> {
    fn from(checked: &'a PathBuf) -> Self {
        checked.as_path().into()
    }
}

/// How to start one agent's ACP entrypoint. One launch provenance per
/// connection: a Routine caller token in `env` never serves sessions of
/// another origin.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcpLaunch {
    /// Stable agent id; the identity namespace of its sessions.
    pub agent: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The whole environment of the process; `None` inherits the host's.
    #[serde(skip)]
    pub environment: Option<LaunchEnvironment>,
    /// Added on top of the environment: the variables of the agent's
    /// description and of the launch provenance.
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    /// Recorded evidence that ACP session ids are the agent's native ids.
    pub acp_id_is_native: bool,
    /// Recorded decision that the agent's `session/list` is its one
    /// declared catalogue source.
    pub lists_catalog: bool,
    /// Recorded evidence that `session/load` and `session/close` add no
    /// turns or messages to the agent's conversation, so its history is
    /// read without becoming the session's writer.
    pub read_only_open: bool,
    /// Recorded evidence that loading and closing a session while another
    /// process may run a turn in it write nothing to the agent's store and
    /// leave that turn as it is, or that the agent refuses without writing
    /// (DF-177 R1). Without it such a session is not read.
    pub reads_during_external_turn: bool,
    /// The error `data.reason` with which the agent refuses to attach a
    /// session another of its clients writes to.
    pub writer_refusal: Option<String>,
    /// Recorded evidence that the agent serves one session per connection
    /// and lists differently once a session ran on it: a connection that
    /// created, opened or read a session serves only that one and is no
    /// longer the plan's shared or catalogue connection.
    pub session_per_connection: bool,
    /// Recorded evidence that the agent keeps a session it created, opened
    /// or read in the memory of its process and serves or writes that copy
    /// on the next load of the session there (DF-177 R3). Its connection
    /// serves only that one session, so once Svode no longer drives the
    /// session it is loaded again only by another process.
    pub keeps_loaded_sessions: bool,
    /// What the agent's recorded evidence allows for a session created
    /// without a prompt (Stage 11 `03`, E6): a draft of a new session, an
    /// Actor binding or the device's default agent then shows the settings
    /// and commands the agent declares for it.
    pub draft_session: DraftSession,
}

/// The user's login shell environment a host captured for agent processes
/// (Stage 10 `03` A1). It lives only in memory; its debug output names no
/// variable, so it never reaches logs or diagnostics.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct LaunchEnvironment(Arc<BTreeMap<OsString, OsString>>);

impl LaunchEnvironment {
    pub fn new(variables: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        Self(Arc::new(variables.into_iter().collect()))
    }

    pub fn get(&self, name: &str) -> Option<&OsStr> {
        self.0.get(OsStr::new(name)).map(OsString::as_os_str)
    }
}

impl fmt::Debug for LaunchEnvironment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LaunchEnvironment({} variables)", self.0.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConnectionId(pub u64);

/// Keeps a connection open: while a lease lives the connection never
/// closes for idleness. A host holds one for as long as a lifecycle
/// boundary needs the agent, such as an open Sessions collection or a
/// running launch.
pub struct ConnectionLease {
    id: ConnectionId,
    connection: Arc<Connection>,
}

impl ConnectionLease {
    fn new(id: ConnectionId, connection: Arc<Connection>) -> Self {
        connection.holds.fetch_add(1, Ordering::SeqCst);
        Self { id, connection }
    }

    pub fn connection(&self) -> ConnectionId {
        self.id
    }

    pub fn is_open(&self) -> bool {
        self.connection.is_open()
    }

    /// A prepared execution scope belongs to only this fresh connection.
    /// Closing the transport alone is not positive cessation evidence.
    pub fn execution_scope(&self) -> Option<ExecutionScopeWitness> {
        self.connection.execution_scope.clone()
    }
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        self.connection.holds.fetch_sub(1, Ordering::SeqCst);
    }
}

impl fmt::Debug for ConnectionLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionLease")
            .field("connection", &self.id)
            .field("agent", &self.connection.agent)
            .finish()
    }
}

/// Only the existing selected-session owner may use a non-reusable
/// connection. Its actual lease is required, not a caller's numeric ID.
enum SessionAcquisition<'a> {
    ById(ConnectionId),
    Selected(&'a ConnectionLease),
}

/// Result of the user's explicit check of an agent: start, `initialize`,
/// close. Each outcome is recoverable on its own (Stage 10 `03` A1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "state",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentCheck {
    /// The agent started and declared these capabilities.
    Ready { agent: AgentInfo },
    /// The agent is not available, so nothing was started.
    Unavailable { reason: LaunchUnavailable },
    /// The agent needs its own sign-in.
    AuthRequired { message: String },
    /// The process, `initialize` or its timeout failed; the message carries
    /// the bounded diagnostics.
    FailedToStart { message: String },
}

/// A value for one declared session setting, in the agent's terms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingValue {
    pub setting: String,
    pub value: String,
}

/// The values a Routine launch applies to its session before the first
/// prompt (Stage 11 `03`, «Запуск Рутины»): the portable values of the
/// Actor's catalog, and those of this device — the Actor mode, or every
/// value of the device's default agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchValues {
    pub portable: Vec<SettingValue>,
    pub device: Vec<SettingValue>,
}

/// A launch session refused before its first prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRefused {
    pub error: AgentRuntimeError,
    /// The empty session the agent keeps in its list without an ACP
    /// deletion (Stage 11 `03`, E6): it stays the session of the launch.
    pub left: Option<SessionKey>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    pub load_session: bool,
    pub list_sessions: bool,
    pub resume_session: bool,
    pub close_session: bool,
    /// The agent declares ACP `session/delete`.
    #[serde(default)]
    pub delete_session: bool,
    /// The agent takes image blocks in a prompt.
    pub image_prompt: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub name: Option<String>,
    pub version: Option<String>,
    pub capabilities: AgentCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionStatus {
    pub state: ConnectionState,
    pub agent: Option<AgentInfo>,
}

/// A consumer's view: the snapshot and the deltas after it. A lagging
/// receiver or a seq gap means: drop local state and subscribe again.
pub struct SessionSubscription {
    pub snapshot: SessionSnapshot,
    pub deltas: broadcast::Receiver<SessionDelta>,
}

/// Handle to the runtime; clones share one set of connections and sessions.
#[derive(Clone, Default)]
pub struct AgentRuntime {
    inner: Arc<Inner>,
}

/// An in-process observation of a confirmed canonical ACP session, its
/// exact connection instance and its current writer claim. Cloning it does
/// not keep the runtime, session, connection or writer alive. It is neither
/// caller authority nor evidence that the native process is still alive.
#[derive(Clone)]
pub struct SessionWriterWitness {
    runtime: Weak<Inner>,
    key: SessionKey,
    connection_id: ConnectionId,
    session: Weak<Session>,
    connection: Weak<Connection>,
    claim: WriterClaimWitness,
    cwd: PathBuf,
}

impl SessionWriterWitness {
    pub fn session(&self) -> &SessionKey {
        &self.key
    }

    pub fn workdir(&self) -> &Path {
        &self.cwd
    }
}

/// The exact unprompted object actually created for this start/draft.
/// Only the session creation owner constructs this internal selection;
/// a caller's key or an idle/catalogue observation cannot manufacture it.
pub(crate) struct FirstPromptSelection {
    writer: SessionWriterWitness,
}

impl FirstPromptSelection {
    pub(crate) fn session(&self) -> &SessionKey {
        self.writer.session()
    }

    pub(crate) fn workdir(&self) -> &Path {
        self.writer.workdir()
    }
}

/// The actual canonical writer selected by an explicit fresh exclusive
/// load/resume. This selection retains neither the connection nor its
/// writer, and cannot be obtained from a key or catalogue observation.
pub struct ExclusiveContinuedSelection {
    writer: SessionWriterWitness,
}

impl ExclusiveContinuedSelection {
    pub fn session(&self) -> &SessionKey {
        self.writer.session()
    }

    pub fn workdir(&self) -> &Path {
        self.writer.workdir()
    }
}

/// Host-owned immutable comparison data only. The agent runtime never
/// interprets the parts, owns a host claim, or uses this as authority.
#[derive(Clone, PartialEq, Eq)]
pub struct ExclusiveSourceStamp(Box<[String]>);

impl ExclusiveSourceStamp {
    pub fn from_comparison_parts(parts: Vec<String>) -> Self {
        Self(parts.into_boxed_slice())
    }
}

/// A weak observation of the actual idle, previously accepted exclusive writer.
/// It permits only a rechecked exact retirement, never a prompt or a
/// replacement of another writer under the same canonical key.
pub struct IdleExclusiveWriter {
    writer: SessionWriterWitness,
    kind: ExclusiveSessionKind,
    source: Option<ExclusiveSourceStamp>,
}

impl IdleExclusiveWriter {
    pub fn matches_source(&self, source: &ExclusiveSourceStamp) -> bool {
        self.source.as_ref() == Some(source)
    }

    pub fn session(&self) -> &SessionKey {
        self.writer.session()
    }

    pub fn workdir(&self) -> &Path {
        self.writer.workdir()
    }
}

/// A weak observation produced only by the actual canonical prompt owner
/// at fresh turn admission. The projection, not a catalogue row or the
/// session's last turn ID, determines whether it remains current. It does
/// not hold the runtime, writer, connection or a separate turn task.
#[derive(Clone)]
pub struct SessionTurnWitness {
    writer: SessionWriterWitness,
    turn_id: String,
    scope: Option<ExecutionScopeObservation>,
}

impl SessionTurnWitness {
    pub fn session(&self) -> &SessionKey {
        self.writer.session()
    }

    pub fn workdir(&self) -> &Path {
        self.writer.workdir()
    }

    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    pub fn execution_scope(&self) -> Option<&ExecutionScopeObservation> {
        self.scope.as_ref()
    }

    /// Whether the exact observed connection was issued a managed token.
    /// Used under prompt-admission locks; no registry or state lock is taken.
    pub fn is_managed_connection(&self) -> bool {
        self.writer
            .connection
            .upgrade()
            .is_some_and(|connection| connection.managed_token.is_some())
    }
}

/// A sampled observation of this actual initialized connection's native
/// root and exact current session turn. Neither the tree nor the turn,
/// session, writer, connection or runtime is kept alive. Two pooled
/// sessions may have the same root; this is not unique-work attribution,
/// accepted-peer provenance, tool authority or a cessation receipt.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Clone)]
pub struct SessionConnectionRootObservation {
    turn: SessionTurnWitness,
    root: ProcessTreeRootObservation,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl SessionConnectionRootObservation {
    /// Compare the complete exact weak turn binding, not a caller's key
    /// or turn ID. Current native/turn evidence must still be rechecked
    /// by the runtime of the actual connection.
    pub fn is_for_turn(&self, turn: &SessionTurnWitness) -> bool {
        let observed = &self.turn.writer;
        let supplied = &turn.writer;
        self.turn.turn_id == turn.turn_id
            && self.turn.scope == turn.scope
            && observed.runtime.ptr_eq(&supplied.runtime)
            && observed.connection_id == supplied.connection_id
            && observed.key == supplied.key
            && observed.session.ptr_eq(&supplied.session)
            && observed.connection.ptr_eq(&supplied.connection)
            && observed.claim.same_claim_generation(&supplied.claim)
            && observed.cwd == supplied.cwd
    }

    /// Native ancestry only, not a current session proof. The host must
    /// validate this original turn/root with its actual runtime both before
    /// and after observing the accepted native peer relationship.
    pub fn has_current_peer_ancestry(
        &self,
        peer: &svode_core::process::native_sources::NativeProcessObservation,
    ) -> bool {
        self.root.has_current_peer_ancestry(peer)
    }
}

/// The receipt of an actual canonical prompt admission. Its optional
/// native sample came from this selected exclusive or scoped connection
/// before taking the admission locks; it is never sampled by the host callback.
/// Missing native evidence does not change the accepted turn.
pub struct CanonicalPromptAcceptance {
    turn: SessionTurnWitness,
    exclusive: bool,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    native_root: Option<SessionConnectionRootObservation>,
}

impl CanonicalPromptAcceptance {
    pub fn turn(&self) -> &SessionTurnWitness {
        &self.turn
    }

    pub fn into_turn(self) -> SessionTurnWitness {
        self.turn
    }

    pub fn is_exclusive(&self) -> bool {
        self.exclusive
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn native_root(&self) -> Option<&SessionConnectionRootObservation> {
        self.native_root.as_ref()
    }
}

/// An accepted scoped prompt, not another owner of its task. The task
/// continues normally if the host abandons this one-shot receipt.
pub struct ScopedPrompt {
    turn_id: String,
    terminal: oneshot::Receiver<ScopedTerminalReceipt>,
}

impl ScopedPrompt {
    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    /// None means the task did not confirm a definitive ordinary result.
    pub async fn terminal(self) -> Option<ScopedTerminalReceipt> {
        self.terminal.await.ok()
    }
}

/// Where this definitive result came from. An accepted turn cancelled
/// during the existing before-prompt observer must not imply a sent prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedTerminalOrigin {
    ProtocolResponse,
    CancelledBeforePrompt,
}

/// Non-persistable evidence of one ordinary terminal outcome applied by
/// the prompt task of this exact scoped connection/session/turn. This is
/// not caller authority, a process-cessation proof or permission to end
/// a durable run. The host must compare it against the admitted work.
pub struct ScopedTerminalReceipt {
    binding: SessionWriterWitness,
    scope: ExecutionScopeWitness,
    turn_id: String,
    outcome: StopReason,
    origin: ScopedTerminalOrigin,
}

impl ScopedTerminalReceipt {
    pub fn scope(&self) -> &ExecutionScopeWitness {
        &self.scope
    }

    pub fn outcome(&self) -> StopReason {
        self.outcome
    }

    pub fn origin(&self) -> ScopedTerminalOrigin {
        self.origin
    }

    pub fn session(&self) -> &SessionKey {
        &self.binding.key
    }

    pub fn turn_id(&self) -> &str {
        &self.turn_id
    }

    /// Match the original accepted work, without interpreting later
    /// connection/session state as proof for another turn or admission.
    pub fn is_for(
        &self,
        runtime: &AgentRuntime,
        lease: &ConnectionLease,
        key: &SessionKey,
        turn_id: &str,
    ) -> bool {
        self.binding.runtime.ptr_eq(&Arc::downgrade(&runtime.inner))
            && self
                .binding
                .connection
                .ptr_eq(&Arc::downgrade(&lease.connection))
            && self.binding.connection_id == lease.id
            && &self.binding.key == key
            && self.turn_id == turn_id
    }
}

/// Exact irreversible refusal of this original unprompted scoped session.
/// Only the actual scoped owner can seal it under its existing admission
/// locks. Neither an arbitrary error nor process/connection loss mints it.
pub struct ScopedNoSendRefusal {
    binding: SessionWriterWitness,
    scope: ExecutionScopeWitness,
}

impl ScopedNoSendRefusal {
    pub fn scope(&self) -> &ExecutionScopeWitness {
        &self.scope
    }

    pub fn workdir(&self) -> &Path {
        &self.binding.cwd
    }

    /// Match the immutable original binding, including a retained lease
    /// after the peer closes. This is refusal evidence, not cessation or a
    /// claim that the current native process tree is still running.
    pub fn is_for(
        &self,
        runtime: &AgentRuntime,
        lease: &ConnectionLease,
        key: &SessionKey,
    ) -> bool {
        self.binding.runtime.ptr_eq(&Arc::downgrade(&runtime.inner))
            && self
                .binding
                .connection
                .ptr_eq(&Arc::downgrade(&lease.connection))
            && self.binding.connection_id == lease.id
            && &self.binding.key == key
            && lease
                .execution_scope()
                .is_some_and(|scope| scope.observation() == self.scope.observation())
    }
}

/// The exact opt-in attempt did not create a provider task, but a
/// definitive refusal is available only if the same unprompted session
/// was still positively identifiable and sealed. An absent proof is not
/// a terminal result.
pub struct ScopedPromptRejection {
    error: AgentRuntimeError,
    refusal: Option<Box<ScopedNoSendRefusal>>,
}

impl ScopedPromptRejection {
    pub fn into_parts(self) -> (AgentRuntimeError, Option<ScopedNoSendRefusal>) {
        (self.error, self.refusal.map(|proof| *proof))
    }
}

struct ScopedPromptRequest<'a> {
    lease: &'a ConnectionLease,
    terminal: oneshot::Sender<ScopedTerminalReceipt>,
    accepted:
        Option<Box<dyn FnOnce(CanonicalPromptAcceptance) -> Result<(), AgentRuntimeError> + 'a>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CanonicalPromptMode {
    First,
    SharedContinuation,
    ExclusiveContinuation,
}

impl CanonicalPromptMode {
    fn first(self) -> bool {
        self == Self::First
    }

    fn exclusive_kind(self) -> Option<ExclusiveSessionKind> {
        match self {
            Self::First => Some(ExclusiveSessionKind::First),
            Self::SharedContinuation => None,
            Self::ExclusiveContinuation => Some(ExclusiveSessionKind::Continued),
        }
    }
}

struct CanonicalPromptRequest<'a> {
    writer: &'a SessionWriterWitness,
    mode: CanonicalPromptMode,
    exclusive_source: Option<ExclusiveSourceStamp>,
    current: Box<dyn Fn() -> bool + 'a>,
    verify_selected: Option<Box<dyn Fn() -> Result<(), AgentRuntimeError> + 'a>>,
    accepted: Box<dyn FnOnce(CanonicalPromptAcceptance) -> Result<(), AgentRuntimeError> + 'a>,
}

struct ScopedPromptBinding {
    writer: SessionWriterWitness,
    scope: ExecutionScopeWitness,
    terminal: oneshot::Sender<ScopedTerminalReceipt>,
}

/// Weak proof of one exact live projection and its observed file reference.
#[derive(Clone)]
pub struct SessionFileProof {
    runtime: AgentRuntime,
    key: SessionKey,
    session: Weak<Session>,
    locator: crate::session_files::ItemFile,
    observed: String,
    cwd: PathBuf,
    checked: Arc<Mutex<((u64, u64), bool)>>,
}

impl SessionFileProof {
    pub fn observed(&self) -> &str {
        &self.observed
    }
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn current_session(&self) -> Option<Arc<Session>> {
        let issued = self.session.upgrade()?;
        let current = self.runtime.session(&self.key).ok()?;
        (Arc::ptr_eq(&issued, &current)
            && current.listed.load(Ordering::Acquire)
            && !current.unprompted.load(Ordering::Acquire))
        .then_some(current)
    }

    pub fn session_current(&self) -> bool {
        self.current_session().is_some()
    }

    pub fn current(&self) -> bool {
        self.current_session().is_some_and(|session| {
            let projection = session.projection.lock().unwrap();
            let revision = projection.observation_revision();
            let mut checked = self.checked.lock().unwrap();
            if checked.0 != revision {
                *checked = (
                    revision,
                    projection.observed_file(&self.locator).as_ref() == Some(&self.observed),
                );
            }
            checked.1
        })
    }

    /// A retired projection or deleted/retargeted observation invalidates an
    /// already opened byte stream, even while the reader waits for credit.
    pub async fn invalidated(&self) {
        let mut changes = match self.current_session() {
            Some(session) => session.projection.lock().unwrap().observation_changes(),
            None => return,
        };
        loop {
            if !self.current() {
                return;
            }
            tokio::select! {
                changed = changes.recv() => match changed {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                },
                _ = tokio::time::sleep(Duration::from_millis(250)) => {},
            }
        }
    }
}

#[derive(Default)]
struct Inner {
    config: RuntimeConfig,
    managed_connections: bool,
    next_connection: AtomicU64,
    connections: Mutex<HashMap<ConnectionId, Arc<Connection>>>,
    sessions: Mutex<HashMap<SessionKey, Arc<Session>>>,
    writers: WriterRegistry,
    /// Detail bytes held by every session of the process.
    detail_bytes: Arc<AtomicUsize>,
    /// Orders sessions by when they were last opened.
    next_open: AtomicU64,
    sweeping: AtomicBool,
    catalog: CatalogNotices,
    /// The connection of each launch plan; acquiring and idle closing of
    /// one plan take its lock, other agents are never waited for.
    slots: Mutex<HashMap<AcpLaunch, Slot>>,
    /// What each agent declared in its last `initialize` of this process.
    declared: Mutex<HashMap<String, AgentInfo>>,
    /// The host that hears turn boundaries.
    turns: Mutex<Option<Arc<dyn TurnObserver>>>,
    /// What the agents declared last on this device, per agent and model.
    declarations: Mutex<LastDeclarations>,
    /// Draft sessions to delete once their agent connects again.
    pending_deletions: Mutex<Vec<PendingDeletion>>,
    /// The host that keeps declarations and pending deletions.
    draft_host: Mutex<Option<Arc<dyn DraftHost>>>,
}

type Slot = Arc<tokio::sync::Mutex<Option<ConnectionId>>>;

#[derive(Clone, Copy)]
enum ExclusiveSessionKind {
    First,
    Continued,
}

const EXCLUSIVE_FRESH: u8 = 0;
const EXCLUSIVE_FIRST_SELECTED: u8 = 1;
const EXCLUSIVE_FIRST_SPENT: u8 = 2;
const EXCLUSIVE_CONTINUED_SELECTED: u8 = 3;
const EXCLUSIVE_CONTINUED_SPENT: u8 = 4;
const EXCLUSIVE_CONTINUED_RETIRING: u8 = 5;
const EXCLUSIVE_CONTINUED_RETIRED: u8 = 6;
const EXCLUSIVE_FIRST_RETIRING: u8 = 7;
const EXCLUSIVE_FIRST_RETIRED: u8 = 8;
const EXCLUSIVE_FIRST_ACCEPTED: u8 = 9;
const EXCLUSIVE_CONTINUED_ACCEPTED: u8 = 10;

impl ExclusiveSessionKind {
    fn selected(self) -> u8 {
        match self {
            Self::First => EXCLUSIVE_FIRST_SELECTED,
            Self::Continued => EXCLUSIVE_CONTINUED_SELECTED,
        }
    }

    fn spent(self) -> u8 {
        match self {
            Self::First => EXCLUSIVE_FIRST_SPENT,
            Self::Continued => EXCLUSIVE_CONTINUED_SPENT,
        }
    }

    fn accepted(self) -> u8 {
        match self {
            Self::First => EXCLUSIVE_FIRST_ACCEPTED,
            Self::Continued => EXCLUSIVE_CONTINUED_ACCEPTED,
        }
    }

    fn retiring(self) -> u8 {
        match self {
            Self::First => EXCLUSIVE_FIRST_RETIRING,
            Self::Continued => EXCLUSIVE_CONTINUED_RETIRING,
        }
    }

    fn retired(self) -> u8 {
        match self {
            Self::First => EXCLUSIVE_FIRST_RETIRED,
            Self::Continued => EXCLUSIVE_CONTINUED_RETIRED,
        }
    }
}

/// One explicit cleanup owns provider close. Dropping an unfinished
/// cleanup leaves the exact acquisition retired, never promptable again;
/// its same original selection may finish cleanup if the writer survives.
struct ExclusiveRetirement<'a>(&'a AtomicU8, ExclusiveSessionKind);

impl Drop for ExclusiveRetirement<'_> {
    fn drop(&mut self) {
        self.0.store(self.1.retired(), Ordering::Release);
    }
}

struct Connection {
    runtime: Weak<Inner>,
    agent: String,
    acp_id_is_native: bool,
    lists_catalog: bool,
    read_only_open: bool,
    reads_during_external_turn: bool,
    writer_refusal: Option<String>,
    session_per_connection: bool,
    draft_session: DraftSession,
    /// A reusable single-session connection that has reserved its session,
    /// including a refused creation.
    taken: AtomicBool,
    /// The explicit one-work connection's one reservation and attempt,
    /// whether a selected new/draft session or an actual canonical
    /// load/resume. Neither a refusal nor a terminal turn resets it.
    exclusive: Option<AtomicU8>,
    /// Nonpersistable credential of this exact dedicated process.
    /// It is never placed in an AcpLaunch (which participates in
    /// serialization, Debug and launch-plan slot matching).
    managed_token: Option<String>,
    /// Comparison-only original accepted host source, set once with
    /// the exact exclusive acceptance. No extra Work, claim or owner.
    exclusive_source: std::sync::OnceLock<ExclusiveSourceStamp>,
    rpc: Arc<RpcClient>,
    state: Mutex<ConnectionState>,
    info: Mutex<Option<AgentInfo>>,
    /// The agent process with its descendants until the connection closes.
    process: tokio::sync::Mutex<Option<ProcessTree>>,
    /// The sampled actual native root after successful initialization.
    /// Unknown evidence stays absent; ordinary behavior does not depend
    /// on it. Retired on an unverified native recheck, never reestablished
    /// for this connection even if an old image later returns.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    initialized_root: Mutex<Option<ProcessTreeRootObservation>>,
    execution_scope: Option<ExecutionScopeWitness>,
    /// Kills that tree without the `process` lock.
    stop: Option<TreeStop>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// Sessions by the agent's ACP session id.
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// Leases a host holds.
    holds: AtomicUsize,
    /// Since when nothing needs the connection.
    idle_since: Mutex<Option<Instant>>,
    /// The launch plan slot of a connection a host acquired.
    slot: Mutex<Option<Slot>>,
}

struct Session {
    acp_id: String,
    connection: Arc<Connection>,
    cwd: PathBuf,
    started_at: SystemTime,
    /// The first prompt of a session this runtime created, once accepted;
    /// an opened session is in the catalogue without one.
    first_prompt: Mutex<Option<String>>,
    /// A session this runtime created enters the catalogue with its first
    /// accepted prompt, an opened one from its opening.
    listed: AtomicBool,
    /// This runtime created the session and no prompt went to it yet.
    unprompted: AtomicBool,
    /// Only the opt-in original scoped dispatch owner seals an actual
    /// unprompted refusal, under the same projection/route/RPC locks.
    scoped_no_send: AtomicBool,
    projection: Mutex<Projection>,
    /// Locked before `projection` wherever both are held.
    interactions: Mutex<Interactions>,
    next_interaction: AtomicU64,
    /// The ACP writer slot of the session while this runtime drives it;
    /// none for a session read without a writer.
    writer: Mutex<Option<WriterClaim>>,
    /// When the session was last opened, in `Inner::next_open` order.
    opened: AtomicU64,
    /// Since when nothing holds the session's data.
    idle_since: Mutex<Option<Instant>>,
}

#[derive(Default)]
struct Interactions {
    open: Option<OpenRequest>,
    /// Outcome of every resolved interaction of the session, so a repeated
    /// or stale answer learns it without a side effect.
    resolved: HashMap<String, InteractionState>,
}

/// The agent request behind the pending interaction.
struct OpenRequest {
    interaction: String,
    rpc_id: Value,
    kind: InteractionKind,
}

impl Interactions {
    fn close(&mut self, state: InteractionState) -> Option<OpenRequest> {
        let open = self.open.take()?;
        self.resolved.insert(open.interaction.clone(), state);
        Some(open)
    }
}

fn new_managed_token() -> String {
    // Two independently generated identifiers supply launch uniqueness
    // even when multiple launches start in the same millisecond.
    format!("{}{}", ulid::Ulid::new(), ulid::Ulid::new())
}

impl AgentRuntime {
    pub fn new(config: RuntimeConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                ..Inner::default()
            }),
        }
    }

    /// Server-owned ordinary connections reserve one session each, but
    /// can serve its subsequent turns without restarting the provider.
    pub fn with_managed_connections(config: RuntimeConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                managed_connections: true,
                ..Inner::default()
            }),
        }
    }

    /// Starts the agent process and runs `initialize`. Only called on an
    /// explicit lifecycle boundary for an agent the user connected.
    pub async fn connect(&self, launch: AcpLaunch) -> Result<ConnectionId, AgentRuntimeError> {
        self.connect_fresh(launch, false).await
    }

    /// Prepare a fresh native connection for one selected session and
    /// one first or continued prompt attempt. It is never a catalogue or pooled
    /// connection, even before the session starts. The same normal
    /// lease, session and turn owners govern its lifetime.
    pub async fn acquire_exclusive(
        &self,
        launch: AcpLaunch,
    ) -> Result<ConnectionLease, AgentRuntimeError> {
        self.initialized_lease(self.connect_fresh(launch, true).await)
            .await
    }

    async fn connect_fresh(
        &self,
        launch: AcpLaunch,
        exclusive: bool,
    ) -> Result<ConnectionId, AgentRuntimeError> {
        let mut command = tokio::process::Command::new(&launch.program);
        command.args(&launch.args);
        let managed_token = (exclusive || self.inner.managed_connections).then(new_managed_token);
        Self::configure_launch(&mut command, &launch, managed_token.as_deref());
        let tree = ProcessTree::spawn(&mut command).map_err(|error| AgentRuntimeError::Spawn {
            message: error.to_string(),
        })?;
        self.connect_tree(launch, tree, exclusive, managed_token)
            .await
    }

    /// A fresh connection for a prepared, separately admitted local
    /// execution. Unlike catalogue/acquire it never enters a reusable
    /// launch-plan slot. Only after the accepting host commits the exact
    /// observed scope binding may the agent execute and receive ACP input.
    pub async fn connect_prepared<F, Fut>(
        &self,
        launch: AcpLaunch,
        plan: ExecutionScopePlan,
        commit_binding: F,
    ) -> Result<ConnectionLease, AgentRuntimeError>
    where
        F: FnOnce(ExecutionScopeWitness) -> Fut,
        Fut: Future<Output = Result<(), AgentRuntimeError>>,
    {
        let mut command = plan.command(launch.program.as_os_str(), &launch.args);
        let managed_token = new_managed_token();
        Self::configure_launch(command.configure(), &launch, Some(&managed_token));
        let spawn_error = |error: std::io::Error| AgentRuntimeError::Spawn {
            message: error.to_string(),
        };
        let prepared = command.prepare().await.map_err(spawn_error)?;
        if let Err(error) = commit_binding(prepared.witness().clone()).await {
            prepared.abort().await;
            return Err(error);
        }
        let tree = prepared.activate().await.map_err(spawn_error)?;
        self.initialized_lease(
            self.connect_tree(launch, tree, false, Some(managed_token))
                .await,
        )
        .await
    }

    async fn initialized_lease(
        &self,
        initialized: Result<ConnectionId, AgentRuntimeError>,
    ) -> Result<ConnectionLease, AgentRuntimeError> {
        match initialized {
            Ok(id) => Ok(ConnectionLease::new(id, self.connection(id)?)),
            Err(error) => {
                if let AgentRuntimeError::Initialize { connection, .. } = &error {
                    let _ = self.close_connection(*connection).await;
                }
                Err(error)
            }
        }
    }

    fn configure_launch(
        command: &mut tokio::process::Command,
        launch: &AcpLaunch,
        managed_token: Option<&str>,
    ) {
        if let Some(environment) = &launch.environment {
            command.env_clear().envs(environment.0.iter());
        }
        // Secret overrides of the host stay out of the agent; the variables
        // of its description, set below, are its own.
        svode_core::variables::strip_secret_environment(command.as_std_mut());
        command
            .envs(&launch.env)
            .current_dir(&launch.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Never inherit another managed launch's credential or let an
        // adapter descriptor impersonate this launch's provenance.
        let token_env = svode_tools::host::MANAGED_AGENT_TOKEN_ENV;
        command.env_remove(token_env);
        if let Some(token) = managed_token {
            command.env(token_env, token);
        }
    }

    async fn connect_tree(
        &self,
        launch: AcpLaunch,
        mut tree: ProcessTree,
        exclusive: bool,
        managed_token: Option<String>,
    ) -> Result<ConnectionId, AgentRuntimeError> {
        let child = tree.child();
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let id = self.attach(&launch, stdout, stdin, Some(tree), exclusive, managed_token);
        let connection = self.connection(id)?;
        let mut stderr_task = tokio::spawn(collect_stderr(stderr, connection.stderr.clone()));
        if let Err(error) = self.initialize(&connection).await {
            if error == AgentRuntimeError::ConnectionClosed {
                // An exiting agent's last words are its reason.
                let _ = tokio::time::timeout(Duration::from_millis(200), &mut stderr_task).await;
            }
            let mut message = error.to_string();
            let tail = process::bounded_text(&connection.stderr.lock().unwrap(), STDERR_TAIL_BYTES);
            if !tail.is_empty() {
                message.push_str(": ");
                message.push_str(&tail);
            }
            return Err(AgentRuntimeError::Initialize {
                connection: id,
                message,
            });
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Ok(process) = connection.process.try_lock()
            && let Ok(mut initialized_root) = connection.initialized_root.try_lock()
        {
            *initialized_root = process
                .as_ref()
                .and_then(ProcessTree::observe_root_generation);
        }
        Ok(id)
    }

    /// Registers a connection over an already open transport.
    fn attach<R, W>(
        &self,
        launch: &AcpLaunch,
        reader: R,
        writer: W,
        process: Option<ProcessTree>,
        exclusive: bool,
        managed_token: Option<String>,
    ) -> ConnectionId
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let id = ConnectionId(self.inner.next_connection.fetch_add(1, Ordering::Relaxed) + 1);
        let (rpc, incoming) = RpcClient::start(reader, writer);
        let root_exit = process.as_ref().map(ProcessTree::root_exit);
        let stop = process.as_ref().map(ProcessTree::stop);
        let execution_scope = process
            .as_ref()
            .and_then(ProcessTree::execution_scope)
            .cloned();
        let connection = Arc::new(Connection {
            runtime: Arc::downgrade(&self.inner),
            agent: launch.agent.clone(),
            acp_id_is_native: launch.acp_id_is_native,
            lists_catalog: launch.lists_catalog,
            read_only_open: launch.read_only_open,
            reads_during_external_turn: launch.reads_during_external_turn,
            writer_refusal: launch.writer_refusal.clone(),
            // A process that keeps its loaded sessions never loads one of
            // them again (DF-177 R3).
            session_per_connection: managed_token.is_some()
                || launch.session_per_connection
                || launch.keeps_loaded_sessions,
            draft_session: launch.draft_session,
            taken: AtomicBool::new(false),
            exclusive: exclusive.then(|| AtomicU8::new(EXCLUSIVE_FRESH)),
            managed_token,
            exclusive_source: std::sync::OnceLock::new(),
            rpc,
            state: Mutex::new(ConnectionState::Starting),
            info: Mutex::new(None),
            process: tokio::sync::Mutex::new(process),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            initialized_root: Mutex::new(None),
            execution_scope,
            stop,
            stderr: Arc::new(Mutex::new(Vec::new())),
            sessions: Mutex::new(HashMap::new()),
            holds: AtomicUsize::new(0),
            idle_since: Mutex::new(None),
            slot: Mutex::new(None),
        });
        self.inner
            .connections
            .lock()
            .unwrap()
            .insert(id, connection.clone());
        tokio::spawn(dispatch(Arc::downgrade(&connection), incoming, root_exit));
        self.start_idle_sweep();
        id
    }

    /// Releases idle sessions and closes idle connections in the
    /// background while the runtime lives.
    fn start_idle_sweep(&self) {
        if self.inner.sweeping.swap(true, Ordering::Relaxed) {
            return;
        }
        let idle = self.inner.config.retention.idle_release;
        let connection_idle = self.inner.config.connection_idle;
        let every = (idle.min(connection_idle) / 4).max(Duration::from_millis(10));
        let inner = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                inner.release_idle_sessions(idle);
                inner.close_idle_connections(connection_idle).await;
            }
        });
    }

    /// A connection for `launch`, held while the lease lives: the open one
    /// started from the same launch plan, or a new one. Launch provenance
    /// is part of the plan, so a launch with its own caller token or
    /// executable never shares a connection with sessions of another
    /// origin. Only called on an explicit lifecycle boundary for an
    /// available agent. An agent that fails to start leaves no process.
    pub async fn acquire(&self, launch: AcpLaunch) -> Result<ConnectionLease, AgentRuntimeError> {
        let slot = self.slot(&launch);
        let mut current = slot.lock().await;
        self.acquire_in(&slot, &mut current, launch).await
    }

    /// The user's explicit check of an agent: starts it unless its launch
    /// plan already has an open connection, runs `initialize` and closes
    /// the connection right away unless something else needs it.
    pub async fn check(&self, launch: AcpLaunch) -> AgentCheck {
        let slot = self.slot(&launch);
        let mut current = slot.lock().await;
        let lease = match self.acquire_in(&slot, &mut current, launch).await {
            Ok(lease) => lease,
            Err(AgentRuntimeError::AuthRequired { message }) => {
                return AgentCheck::AuthRequired { message };
            }
            Err(error) => {
                return AgentCheck::FailedToStart {
                    message: error.to_string(),
                };
            }
        };
        let info = lease.connection.info.lock().unwrap().clone();
        let connection = lease.connection.clone();
        drop(lease);
        if !connection.needed() {
            connection.terminate().await;
        }
        match info {
            Some(agent) => AgentCheck::Ready { agent },
            None => AgentCheck::FailedToStart {
                message: AgentRuntimeError::ConnectionClosed.to_string(),
            },
        }
    }

    fn slot(&self, launch: &AcpLaunch) -> Slot {
        self.inner
            .slots
            .lock()
            .unwrap()
            .entry(launch.clone())
            .or_default()
            .clone()
    }

    async fn acquire_in(
        &self,
        slot: &Slot,
        current: &mut Option<ConnectionId>,
        launch: AcpLaunch,
    ) -> Result<ConnectionLease, AgentRuntimeError> {
        if let Some(id) = *current
            && let Ok(connection) = self.connection(id)
            && connection.is_open()
        {
            return Ok(ConnectionLease::new(id, connection));
        }
        let lease = self.initialized_lease(self.connect(launch).await).await?;
        *lease.connection.slot.lock().unwrap() = Some(slot.clone());
        *current = Some(lease.id);
        Ok(lease)
    }

    /// Gives the connection of an agent with one session per connection,
    /// or of one that keeps its loaded sessions in memory, to the session
    /// about to start on it: once taken, its plan's next acquire starts
    /// another connection, its list no longer stands for the catalogue and
    /// it loads no session again. An explicit exclusive connection always
    /// takes its one reservation, regardless of the adapter's declaration.
    async fn take_for_session(
        &self,
        id: ConnectionId,
        connection: &Connection,
        exclusive_kind: ExclusiveSessionKind,
    ) -> Result<(), AgentRuntimeError> {
        if connection.is_exclusive() {
            return connection.reserve_exclusive(exclusive_kind);
        }
        if !connection.session_per_connection {
            return Ok(());
        }
        if connection.taken.swap(true, Ordering::Relaxed) {
            return Err(AgentRuntimeError::ConnectionTaken);
        }
        let slot = connection.slot.lock().unwrap().clone();
        if let Some(slot) = slot {
            let mut current = slot.lock().await;
            if *current == Some(id) {
                *current = None;
            }
        }
        Ok(())
    }

    /// The process-wide writer registry; a host registers its managed PTYs
    /// here, so ACP and PTY never write to one session at once.
    pub fn writers(&self) -> WriterRegistry {
        self.inner.writers.clone()
    }

    /// Observes only an actual confirmed session of this connection that
    /// the runtime drives with its own ACP claim. Catalogue entries,
    /// read-only history and drafts before their first accepted prompt
    /// do not establish this binding.
    pub fn observe_session_writer(
        &self,
        id: ConnectionId,
        key: &SessionKey,
    ) -> Option<SessionWriterWitness> {
        self.with_session_writer(id, key, |session, connection, claim| {
            self.session_writer_witness(id, key, session, connection, claim)
        })
    }

    /// Find the current ordinary canonical ACP writer through the actual
    /// session route, not a connection ID supplied by a caller. Prepared
    /// execution scopes and exclusive first prompts have separate admission.
    pub fn observe_canonical_session_writer(
        &self,
        key: &SessionKey,
    ) -> Option<SessionWriterWitness> {
        let observed = self.session(key).ok()?;
        let id = *self
            .inner
            .connections
            .lock()
            .ok()?
            .iter()
            .find(|(_, connection)| Arc::ptr_eq(connection, &observed.connection))?
            .0;
        self.with_session_writer(id, key, |session, connection, claim| {
            if !Arc::ptr_eq(&observed, session)
                || connection.execution_scope.is_some()
                || connection.is_exclusive()
            {
                return None;
            }
            let witness = self.session_writer_witness(id, key, session, connection, claim)?;
            connection.rpc.while_open(|| witness)
        })
    }

    /// Observe an exclusive writer that has already admitted its one
    /// turn and is now idle. A current ordinary/foreign/active writer,
    /// or an unspent or retiring selection, is never a release candidate.
    /// No-writer is checked against the actual registry, not a catalogue.
    pub fn observe_idle_exclusive_writer(
        &self,
        key: &SessionKey,
    ) -> Result<Option<IdleExclusiveWriter>, AgentRuntimeError> {
        let Some(writer) = self.inner.writers.writer(key) else {
            return Ok(None);
        };
        if writer != Writer::Acp {
            return Err(AgentRuntimeError::WriterRefused {
                refusal: WriterRefusal::WriterActive { writer },
            });
        }
        let session = self.session(key)?;
        let projection = session.projection.lock().unwrap();
        if projection.turn_active() {
            return Err(AgentRuntimeError::TurnActive);
        }
        let id = *self
            .inner
            .connections
            .lock()
            .unwrap()
            .iter()
            .find(|(_, connection)| Arc::ptr_eq(connection, &session.connection))
            .ok_or(AgentRuntimeError::WriterRequired)?
            .0;
        self.with_session_writer(id, key, |current, connection, claim| {
            if !Arc::ptr_eq(current, &session) || connection.execution_scope.is_some() {
                return None;
            }
            let kind = [ExclusiveSessionKind::First, ExclusiveSessionKind::Continued]
                .into_iter()
                .find(|kind| connection.is_exclusive_accepted(*kind))?;
            let writer = self.session_writer_witness(id, key, current, connection, claim)?;
            connection.rpc.while_open(|| IdleExclusiveWriter {
                writer,
                kind,
                source: connection.exclusive_source.get().cloned(),
            })
        })
        .map(Some)
        .ok_or(AgentRuntimeError::WriterRequired)
    }

    /// Retire only the exact preceding idle writer. The projection,
    /// route/registry and peer locks serialize retirement with prompt
    /// admission; a stale or already consumed observation cannot retire
    /// another writer or be retried as an unowned acquisition.
    pub async fn retire_idle_exclusive_writer(
        &self,
        idle: &IdleExclusiveWriter,
    ) -> Result<(), AgentRuntimeError> {
        self.retire_idle_exclusive_writer_if_current(idle, || true)
            .await
    }

    pub(crate) async fn retire_idle_exclusive_writer_if_current(
        &self,
        idle: &IdleExclusiveWriter,
        current: impl FnOnce() -> bool,
    ) -> Result<(), AgentRuntimeError> {
        let writer = &idle.writer;
        let session = writer
            .session
            .upgrade()
            .ok_or(AgentRuntimeError::WriterRequired)?;
        let retirement = {
            let projection = session.projection.lock().unwrap();
            if projection.turn_active() {
                return Err(AgentRuntimeError::TurnActive);
            }
            self.with_current_prompt_writer(writer, &session, false, None, || {
                if !current() {
                    return Err(AgentRuntimeError::WriterRequired);
                }
                session
                    .connection
                    .begin_exclusive_retirement(idle.kind, true)
            })
            .ok_or(AgentRuntimeError::WriterRequired)??
        };
        let exact = self.finish_exclusive_retirement(writer, &session).await;
        drop(retirement);
        if !exact {
            return Err(AgentRuntimeError::WriterRequired);
        }
        Ok(())
    }

    /// Re-read the exact live turn and writer generation together. A
    /// historical turn ID, including the last terminal projection or a
    /// replay, can never become current merely because the session resumes.
    pub fn is_current_session_turn(&self, witness: &SessionTurnWitness) -> bool {
        let writer = &witness.writer;
        if !writer.runtime.ptr_eq(&Arc::downgrade(&self.inner)) {
            return false;
        }
        let Some(observed) = writer.session.upgrade() else {
            return false;
        };
        let Ok(projection) = observed.projection.lock() else {
            return false;
        };
        if !projection.is_active_turn(&witness.turn_id) {
            return false;
        }
        self.with_current_prompt_writer(writer, &observed, false, witness.execution_scope(), || {
            true
        })
        .unwrap_or(false)
    }

    /// This process is still the issuer of the exact dedicated connection
    /// token. It permits catalogue negotiation before a prompt; it is
    /// not evidence of any current Work, session or project.
    pub fn is_live_managed_token(&self, token: &str) -> bool {
        if token.is_empty() {
            return false;
        }
        self.inner
            .connections
            .lock()
            .unwrap()
            .values()
            .any(|connection| {
                connection.managed_token.as_deref() == Some(token)
                    && connection.is_open()
                    && !connection.is_exclusive_retired()
            })
    }

    /// Verify the exact prepared connection and current accepted turn.
    /// Neither a token string nor a live connection alone confers Work
    /// authority: the actual host must also recheck its source and work.
    pub fn is_current_managed_token(&self, witness: &SessionTurnWitness, token: &str) -> bool {
        !token.is_empty()
            && witness
                .writer
                .connection
                .upgrade()
                .is_some_and(|connection| {
                    connection.managed_token.as_deref() == Some(token)
                        && !connection.is_exclusive_retired()
                })
            && self.is_current_session_turn(witness)
    }

    /// Prepare native evidence only from an actual admitted and still live
    /// canonical turn, against its own initialized connection root.
    /// Call outside the prompt admission callback (which holds its locks).
    /// Native evidence is optional even for an ordinary live ACP turn.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn observe_session_connection_root(
        &self,
        turn: &SessionTurnWitness,
    ) -> Option<SessionConnectionRootObservation> {
        if !self.is_current_session_turn(turn) {
            return None;
        }
        let connection = turn.writer.connection.upgrade()?;
        let observed = SessionConnectionRootObservation {
            turn: turn.clone(),
            root: connection.initialized_root.try_lock().ok()?.clone()?,
        };
        self.is_current_session_connection_root(&observed)
            .then_some(observed)
    }

    /// The same weak native observation, restricted to a turn from a
    /// non-reusable, explicitly selected one-work connection. This does
    /// not establish the accepting host Work or actual native caller.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn observe_exclusive_session_connection_root(
        &self,
        turn: &SessionTurnWitness,
    ) -> Option<SessionConnectionRootObservation> {
        if !turn.writer.connection.upgrade()?.has_exclusive_attempt() {
            return None;
        }
        self.observe_session_connection_root(turn)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn is_current_exclusive_session_connection_root(
        &self,
        observed: &SessionConnectionRootObservation,
    ) -> bool {
        observed
            .turn
            .writer
            .connection
            .upgrade()
            .is_some_and(|connection| connection.has_exclusive_attempt())
            && self.is_current_session_connection_root(observed)
    }

    /// Check live turn, owning tree and sampled root again. Never take
    /// the process lock while holding the canonical route/turn/RPC locks:
    /// termination also needs those owners. A contended, absent or changed
    /// tree refuses rather than waiting. Recheck the same turn and RPC
    /// after native observation; there is no durable fence or authority
    /// inferred from the sampled result.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn is_current_session_connection_root(
        &self,
        observed: &SessionConnectionRootObservation,
    ) -> bool {
        if !self.is_current_session_turn(&observed.turn) {
            return false;
        }
        let Some(connection) = observed.turn.writer.connection.upgrade() else {
            return false;
        };
        // Serialize native samples with the actual tree owner. Only the
        // successful connection initialization can establish a baseline.
        // A known changed image/generation must never remint evidence, even
        // if the same image appears again later on this child handle.
        if Self::sample_initialized_root(&connection, Some(&observed.root)).is_none() {
            return false;
        }
        self.is_current_session_turn(&observed.turn)
            && connection
                .initialized_root
                .try_lock()
                .is_ok_and(|initialized| {
                    initialized
                        .as_ref()
                        .is_some_and(|root| observed.root.same_root_generation(root))
                })
    }

    /// Sample only the original initialized process on its actual owner.
    /// A changed native root retires the baseline, not the ordinary turn.
    /// Call without any projection, canonical route or host owner lock.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn sample_initialized_root(
        connection: &Connection,
        expected: Option<&ProcessTreeRootObservation>,
    ) -> Option<ProcessTreeRootObservation> {
        let process = connection.process.try_lock().ok()?;
        let mut initialized = connection.initialized_root.try_lock().ok()?;
        let root = initialized.as_ref()?;
        if expected.is_some_and(|expected| !expected.same_root_generation(root)) {
            return None;
        }
        if !process
            .as_ref()
            .is_some_and(|tree| tree.is_current_root_generation(root))
        {
            initialized.take();
            return None;
        }
        Some(root.clone())
    }

    /// Inspect the same exact canonical route under the existing writer
    /// and peer locks. If a projection is needed, its lock comes first.
    /// Only short in-process observations run in this callback.
    fn with_current_prompt_writer<T>(
        &self,
        writer: &SessionWriterWitness,
        observed: &Arc<Session>,
        first: bool,
        scope: Option<&ExecutionScopeObservation>,
        inspect: impl FnOnce() -> T,
    ) -> Option<T> {
        self.with_session_claim(
            writer.connection_id,
            &writer.key,
            !first,
            |session, connection, claim| {
                if !Arc::ptr_eq(observed, session)
                    || match (&connection.execution_scope, scope) {
                        (None, None) => false,
                        (Some(scope), Some(observed)) => {
                            scope.observation() != observed
                                || scope.awaiting_activation()
                                || scope.confirmed_cessation().is_some()
                        }
                        _ => true,
                    }
                    || (first
                        && (!session.unprompted.load(Ordering::Acquire)
                            || session.listed.load(Ordering::Acquire)))
                    || !self.matches_session_writer(writer, session, connection, claim)
                {
                    return None;
                }
                connection.rpc.while_open(inspect)
            },
        )
    }

    /// Rechecks the exact binding in this runtime, including the actual
    /// objects and writer generation. This is a point-in-time observation,
    /// not an admission fence or authorization for a later operation.
    pub fn is_current_session_writer(
        &self,
        witness: &SessionWriterWitness,
        id: ConnectionId,
        key: &SessionKey,
    ) -> bool {
        if !witness.runtime.ptr_eq(&Arc::downgrade(&self.inner))
            || witness.connection_id != id
            || witness.key != *key
        {
            return false;
        }
        self.with_session_writer(id, key, |session, connection, claim| {
            Some(self.matches_session_writer(witness, session, connection, claim))
        })
        .unwrap_or(false)
    }

    fn session_writer_witness(
        &self,
        id: ConnectionId,
        key: &SessionKey,
        session: &Arc<Session>,
        connection: &Arc<Connection>,
        claim: &WriterClaim,
    ) -> Option<SessionWriterWitness> {
        let claim = claim.witness();
        if !self.inner.writers.is_current_witness(
            &claim,
            &WriterTarget::Session(key.clone()),
            Writer::Acp,
        ) {
            return None;
        }
        Some(SessionWriterWitness {
            runtime: Arc::downgrade(&self.inner),
            key: key.clone(),
            connection_id: id,
            session: Arc::downgrade(session),
            connection: Arc::downgrade(connection),
            claim,
            cwd: session.cwd.clone(),
        })
    }

    fn matches_session_writer(
        &self,
        witness: &SessionWriterWitness,
        session: &Arc<Session>,
        connection: &Arc<Connection>,
        claim: &WriterClaim,
    ) -> bool {
        witness.runtime.ptr_eq(&Arc::downgrade(&self.inner))
            && witness.session.ptr_eq(&Arc::downgrade(session))
            && witness.connection.ptr_eq(&Arc::downgrade(connection))
            && witness.claim.same_claim_generation(&claim.witness())
            && self.inner.writers.is_current_witness(
                &witness.claim,
                &WriterTarget::Session(witness.key.clone()),
                Writer::Acp,
            )
    }

    /// Inspect the existing owners under their locks, without an await.
    /// The connection map precedes connection state and routes; the
    /// session writer precedes its registry (as on drop). A caller needing
    /// the projection must acquire it before this inspection, as Session::end
    /// does; the callback must not acquire the projection lock.
    fn with_session_writer<T>(
        &self,
        id: ConnectionId,
        key: &SessionKey,
        inspect: impl FnOnce(&Arc<Session>, &Arc<Connection>, &WriterClaim) -> Option<T>,
    ) -> Option<T> {
        self.with_session_claim(id, key, true, inspect)
    }

    fn with_session_claim<T>(
        &self,
        id: ConnectionId,
        key: &SessionKey,
        require_prompted: bool,
        inspect: impl FnOnce(&Arc<Session>, &Arc<Connection>, &WriterClaim) -> Option<T>,
    ) -> Option<T> {
        let connections = self.inner.connections.lock().ok()?;
        let connection = connections.get(&id)?;
        let sessions = self.inner.sessions.lock().ok()?;
        let session = sessions.get(key)?;
        if !Arc::ptr_eq(&session.connection, connection)
            || session.key() != *key
            || (require_prompted
                && (!session.listed.load(Ordering::Acquire)
                    || session.unprompted.load(Ordering::Acquire)))
        {
            return None;
        }
        let state = connection.state.lock().ok()?;
        // A degraded call does not end the existing claim. Neither state
        // here certifies native process liveness or settlement.
        if !matches!(*state, ConnectionState::Ready | ConnectionState::Degraded) {
            return None;
        }
        let routes = connection.sessions.lock().ok()?;
        if !routes
            .get(&session.acp_id)
            .is_some_and(|routed| Arc::ptr_eq(routed, session))
        {
            return None;
        }
        let writer = session.writer.lock().ok()?;
        let claim = writer.as_ref()?;
        if claim.writer() != Writer::Acp || claim.target() != &WriterTarget::Session(key.clone()) {
            return None;
        }
        inspect(session, connection, claim)
    }

    /// What the agent declared in its last `initialize` in this process,
    /// whichever boundary started it; `None` before it first started.
    pub fn declared(&self, agent: &str) -> Option<AgentInfo> {
        self.inner.declared.lock().unwrap().get(agent).cloned()
    }

    /// Sets what the agent declared to what the host keeps of it: on start,
    /// and when its definition changed; `None` forgets it.
    pub fn restore_declared(&self, agent: &str, declared: Option<AgentInfo>) {
        let mut known = self.inner.declared.lock().unwrap();
        match declared {
            Some(info) => known.insert(agent.to_string(), info),
            None => known.remove(agent),
        };
    }

    /// One open connection per agent whose `session/list` is its declared
    /// catalogue source, unless its `initialize` declared no list. Listing
    /// never starts an agent: only connections a lifecycle boundary already
    /// opened are offered.
    pub fn catalog_connections(&self) -> Vec<CatalogConnection> {
        let connections = self.inner.connections.lock().unwrap();
        let mut ids: Vec<_> = connections
            .iter()
            .filter(|(_, connection)| {
                connection.lists_catalog
                    && !connection.is_exclusive()
                    && connection.execution_scope.is_none()
                    && connection.is_open()
                    && !connection.taken.load(Ordering::Relaxed)
                    && connection
                        .info
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_none_or(|info| info.capabilities.list_sessions)
            })
            .map(|(id, connection)| (*id, connection.agent.clone()))
            .collect();
        ids.sort();
        let mut offered: Vec<CatalogConnection> = Vec::new();
        for (connection, agent) in ids {
            if !offered.iter().any(|known| known.agent == agent) {
                offered.push(CatalogConnection { connection, agent });
            }
        }
        offered
    }

    /// Reads every page of the agent's `session/list` within the list
    /// bounds. The read shares the connection's error model: a failure or
    /// timeout degrades the connection, a lost peer closes it.
    pub async fn list_sessions(&self, id: ConnectionId) -> Result<SessionList, AgentRuntimeError> {
        self.read_list(id, None).await
    }

    /// The same read with the `cwd` filter, for an agent whose list covers
    /// one directory per request (`AdapterRuntimeRegistry::lists_by_folder`).
    pub async fn list_folder_sessions(
        &self,
        id: ConnectionId,
        folder: &Path,
    ) -> Result<SessionList, AgentRuntimeError> {
        self.read_list(id, Some(folder)).await
    }

    async fn read_list(
        &self,
        id: ConnectionId,
        folder: Option<&Path>,
    ) -> Result<SessionList, AgentRuntimeError> {
        let connection = self.connection(id)?;
        connection.require_open()?;
        connection.require_reusable()?;
        if connection.info.lock().unwrap().is_none() {
            self.initialize(&connection).await?;
        }
        let declares_list = connection
            .info
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|info| info.capabilities.list_sessions);
        if !declares_list {
            return Err(AgentRuntimeError::ListUnsupported);
        }
        let bounds = self.inner.config.list;
        let deadline = Instant::now() + bounds.timeout;
        let mut list = SessionList::default();
        let mut keys = HashSet::new();
        let qwen_windows =
            cfg!(windows) && connection.adapter() == Some(AgentAdapterKind::QwenCode);
        let qwen_folder = folder.filter(|_| qwen_windows);
        let ordinary = match qwen_folder {
            Some(folder) => {
                let checked = folder.to_path_buf();
                connection
                    .list_filesystem_check(deadline, move || acp::qwen::ordinary_cwd(&checked))
                    .await?
            }
            None => None,
        };
        let mut resolved_reports: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
        let mut pages = 0;
        let cwds = std::iter::once(ordinary.as_deref().or(folder))
            .chain(folder.filter(|_| ordinary.is_some()).map(Some));
        for cwd in cwds {
            let mut cursors = HashSet::new();
            let mut cursor: Option<String> = None;
            loop {
                if pages >= bounds.pages.max(1) {
                    list.truncated = true;
                    return Ok(list);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    connection.set_state(ConnectionState::Degraded);
                    return Err(AgentRuntimeError::Timeout);
                }
                pages += 1;
                let response = connection
                    .call(
                        acp::SESSION_LIST,
                        acp::list_request(cursor.as_deref(), cwd),
                        Some(remaining),
                    )
                    .await?;
                let received = acp::list_page(response).map_err(|message| {
                    connection.set_state(ConnectionState::Degraded);
                    AgentRuntimeError::Protocol { message }
                })?;
                list.skipped += received.malformed;
                for entry in received.entries {
                    if list.sessions.len() >= bounds.sessions {
                        list.truncated = true;
                        return Ok(list);
                    }
                    let Some(mut session) = catalog::listed(
                        entry,
                        &connection.agent,
                        connection.acp_id_is_native,
                        &bounds,
                    ) else {
                        list.skipped += 1;
                        continue;
                    };
                    if let (Some(folder), Some(cwd)) = (qwen_folder, cwd) {
                        let reported = session.cwd.as_path();
                        if reported == folder || ordinary.as_deref() == Some(reported) {
                            // This spelling found the key in Qwen's store.
                            session.cwd = cwd.to_path_buf();
                        } else if acp::qwen::report_may_belong_to_folder(
                            reported,
                            folder,
                            ordinary.as_deref(),
                        ) {
                            // Check each additional reported path once.
                            let resolved = match resolved_reports.get(&session.cwd) {
                                Some(resolved) => resolved.clone(),
                                None => {
                                    let reported = session.cwd.clone();
                                    let resolved = connection
                                        .list_filesystem_check(deadline, move || {
                                            reported.canonicalize().ok()
                                        })
                                        .await?;
                                    if resolved_reports.len() < bounds.sessions {
                                        resolved_reports
                                            .insert(session.cwd.clone(), resolved.clone());
                                    }
                                    resolved
                                }
                            };
                            match resolved.as_deref() {
                                Some(path) if path == folder => session.cwd = cwd.to_path_buf(),
                                Some(path) if path.starts_with(folder) => {}
                                _ => {
                                    list.skipped += 1;
                                    continue;
                                }
                            }
                        } else {
                            list.skipped += 1;
                            continue;
                        }
                    }
                    if !keys.insert(session.key.clone()) {
                        list.skipped += 1;
                        continue;
                    }
                    list.sessions.push(session);
                }
                match received.next_cursor {
                    None => break,
                    Some(next) if cursors.insert(next.clone()) => cursor = Some(next),
                    Some(_) => {
                        // A repeated cursor would page forever.
                        list.truncated = true;
                        break;
                    }
                }
            }
        }
        Ok(list)
    }

    /// Follows catalogue changes the runtime's own work causes.
    pub fn catalog_changes(&self) -> broadcast::Receiver<CatalogChanged> {
        self.inner.catalog.subscribe()
    }

    pub fn connection_status(&self, id: ConnectionId) -> Option<ConnectionStatus> {
        let connection = self.connection(id).ok()?;
        let state = *connection.state.lock().unwrap();
        let agent = connection.info.lock().unwrap().clone();
        Some(ConnectionStatus { state, agent })
    }

    /// Creates a session in `cwd` and applies `settings` before the session
    /// is handed out, so no prompt can precede them. A value the new session
    /// does not declare, or one the agent refuses, closes the session and
    /// refuses the creation. A connection that failed to initialize retries
    /// it here, at the next lifecycle boundary.
    pub async fn new_session(
        &self,
        id: ConnectionId,
        cwd: &Path,
        settings: &[SettingValue],
    ) -> Result<SessionKey, AgentRuntimeError> {
        self.create_session(id, cwd, settings, None).await
    }

    /// Creates the session of a Routine launch whose ACP writer was claimed
    /// by its launch id before the agent started (C7) and applies its values
    /// before the session is handed out (Stage 11 `03`, «Запуск Рутины»):
    /// the model first, then the others in the order the agent declares them
    /// after the model. Each value must be declared at that moment and
    /// confirmed; a portable value of a setting the agent declares in
    /// category `mode` is refused, the mode coming only from this device. A
    /// refusal closes the session without a prompt, deletes it where the
    /// agent's draft evidence needs it, and releases the claim; the claim
    /// otherwise moves to the canonical key once the agent returns the id.
    pub async fn new_launch_session(
        &self,
        id: ConnectionId,
        cwd: &Path,
        values: &LaunchValues,
        claim: WriterClaim,
    ) -> Result<SessionKey, LaunchRefused> {
        let refused = |error| LaunchRefused { error, left: None };
        let session = self
            .start_session(SessionAcquisition::ById(id), cwd, Some(claim))
            .await
            .map_err(refused)?;
        let mut applied = 0;
        if let Err(error) = self
            .apply_launch_values(&session, values, &mut applied)
            .await
        {
            let reached_agent = applied > 0
                || matches!(
                    error,
                    AgentRuntimeError::SettingRefused {
                        reason: SettingRefusal::Agent { .. },
                        ..
                    }
                );
            self.close_session(&session).await;
            self.delete_unprompted(&session).await;
            let left = match session.connection.draft_session {
                DraftSession::Unsupported => true,
                DraftSession::FixedValues => reached_agent,
                DraftSession::Traceless | DraftSession::Deleted => false,
            };
            return Err(LaunchRefused {
                error,
                left: left.then(|| {
                    SessionKey::from_acp(
                        &session.connection.agent,
                        &session.acp_id,
                        session.connection.acp_id_is_native,
                    )
                }),
            });
        }
        Ok(self.register_created(session))
    }

    /// Applies the values of a launch in its order and counts those the
    /// agent confirmed.
    async fn apply_launch_values(
        &self,
        session: &Session,
        values: &LaunchValues,
        applied: &mut usize,
    ) -> Result<(), AgentRuntimeError> {
        let declared = |setting: &str| {
            let projection = session.projection.lock().unwrap();
            projection
                .settings()
                .iter()
                .enumerate()
                .find(|(_, declared)| declared.id == setting)
                .map(|(position, declared)| (position, declared.category))
        };
        let mut pending: Vec<(&SettingValue, bool)> = values
            .portable
            .iter()
            .map(|value| (value, true))
            .chain(values.device.iter().map(|value| (value, false)))
            .collect();
        if let Some(model) = pending.iter().position(|(value, _)| {
            declared(&value.setting).is_some_and(|(_, category)| category == SettingCategory::Model)
        }) {
            let (value, portable) = pending.remove(model);
            self.apply_launch_value(session, value, portable).await?;
            *applied += 1;
        }
        // The order the agent declares after the model; a value it does not
        // declare at all is refused before any other is sent.
        let mut ordered = Vec::with_capacity(pending.len());
        for (value, portable) in pending {
            let Some((position, _)) = declared(&value.setting) else {
                return Err(AgentRuntimeError::SettingRefused {
                    setting: value.setting.clone(),
                    value: value.value.clone(),
                    reason: SettingRefusal::NotDeclared,
                });
            };
            ordered.push((position, value, portable));
        }
        ordered.sort_by_key(|(position, _, _)| *position);
        for (_, value, portable) in ordered {
            self.apply_launch_value(session, value, portable).await?;
            *applied += 1;
        }
        Ok(())
    }

    async fn apply_launch_value(
        &self,
        session: &Session,
        value: &SettingValue,
        portable: bool,
    ) -> Result<(), AgentRuntimeError> {
        let mode = portable
            && session
                .projection
                .lock()
                .unwrap()
                .settings()
                .iter()
                .any(|declared| {
                    declared.id == value.setting && declared.category == SettingCategory::Mode
                });
        if mode {
            return Err(AgentRuntimeError::SettingRefused {
                setting: value.setting.clone(),
                value: value.value.clone(),
                reason: SettingRefusal::ModeFromCatalog,
            });
        }
        self.apply_setting(session, value).await
    }

    /// For a fresh Svode launch, bind its pending origin when session/new
    /// has returned a canonical key, before settings or the first prompt.
    pub(crate) async fn create_session(
        &self,
        id: ConnectionId,
        cwd: &Path,
        settings: &[SettingValue],
        origin: Option<Arc<PendingSessionOrigin>>,
    ) -> Result<SessionKey, AgentRuntimeError> {
        let session = self
            .create_session_entry(SessionAcquisition::ById(id), cwd, settings, origin)
            .await?;
        Ok(self.register_created(session))
    }

    /// Use the existing new-session/settings/origin flow. The selected
    /// proof comes from its actual object, before publishing the key.
    pub(crate) async fn create_selected_session(
        &self,
        lease: &ConnectionLease,
        cwd: &Path,
        settings: &[SettingValue],
        origin: Option<Arc<PendingSessionOrigin>>,
    ) -> Result<FirstPromptSelection, AgentRuntimeError> {
        let session = self
            .create_session_entry(SessionAcquisition::Selected(lease), cwd, settings, origin)
            .await?;
        let Some(selection) = self.created_first_selection(lease.id, &session) else {
            self.close_session(&session).await;
            self.delete_unprompted(&session).await;
            return Err(AgentRuntimeError::WriterRequired);
        };
        self.register_created(session);
        Ok(selection)
    }

    fn created_first_selection(
        &self,
        id: ConnectionId,
        session: &Arc<Session>,
    ) -> Option<FirstPromptSelection> {
        if session.connection.execution_scope.is_some()
            || !session.unprompted.load(Ordering::Acquire)
            || session.listed.load(Ordering::Acquire)
        {
            return None;
        }
        let claim = session.writer.lock().ok()?;
        let writer = self.session_writer_witness(
            id,
            &session.key(),
            session,
            &session.connection,
            claim.as_ref()?,
        )?;
        Some(FirstPromptSelection { writer })
    }

    async fn create_session_entry(
        &self,
        acquisition: SessionAcquisition<'_>,
        cwd: &Path,
        settings: &[SettingValue],
        origin: Option<Arc<PendingSessionOrigin>>,
    ) -> Result<Arc<Session>, AgentRuntimeError> {
        let session = self.start_session(acquisition, cwd, None).await?;
        if let Some(origin) = origin {
            let key = session.key();
            let result = tokio::task::spawn_blocking(move || record_origin(&key, &origin))
                .await
                .map_err(origin_error)
                .and_then(std::convert::identity);
            if let Err(error) = result {
                self.close_session(&session).await;
                self.delete_unprompted(&session).await;
                return Err(error);
            }
        }
        for value in settings {
            if let Err(error) = self.apply_setting(&session, value).await {
                self.close_session(&session).await;
                self.delete_unprompted(&session).await;
                return Err(error);
            }
        }
        Ok(session)
    }

    /// Creates a session on the agent and holds its writer, before any
    /// value applies and before it is handed out.
    async fn start_session(
        &self,
        acquisition: SessionAcquisition<'_>,
        cwd: &Path,
        launch_claim: Option<WriterClaim>,
    ) -> Result<Arc<Session>, AgentRuntimeError> {
        let (id, connection) = self.session_acquisition(&acquisition)?;
        if connection.info.lock().unwrap().is_none() {
            self.initialize(&connection).await?;
        }
        self.take_for_session(id, &connection, ExclusiveSessionKind::First)
            .await?;
        let response = connection
            .call(
                acp::SESSION_NEW,
                acp::new_session_request(cwd),
                self.timeout(),
            )
            .await?;
        let (acp_id, declared) = acp::new_session(response).map_err(|message| {
            connection.set_state(ConnectionState::Degraded);
            AgentRuntimeError::Protocol { message }
        })?;
        let key = SessionKey::from_acp(&connection.agent, &acp_id, connection.acp_id_is_native);
        // The agent has just created the session: no process outside this
        // connection writes to it.
        let claim = match launch_claim {
            Some(mut claim) => claim.bind(&key).map(|()| claim),
            None => self.inner.writers.claim(
                &key,
                Writer::Acp,
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
            ),
        }
        .map_err(|refusal| AgentRuntimeError::WriterRefused { refusal })?;
        let session = self.session_entry(
            &connection,
            &acp_id,
            key,
            cwd,
            Projection::live_history(),
            false,
            Some(claim),
        );
        session.unprompted.store(true, Ordering::Relaxed);
        session.projection.lock().unwrap().set_settings(declared);
        self.inner.note_declared(&session);
        Ok(session)
    }

    fn session_acquisition(
        &self,
        acquisition: &SessionAcquisition<'_>,
    ) -> Result<(ConnectionId, Arc<Connection>), AgentRuntimeError> {
        let id = match acquisition {
            SessionAcquisition::ById(id) => *id,
            SessionAcquisition::Selected(lease) => lease.id,
        };
        let connection = self.connection(id)?;
        connection.require_open()?;
        match acquisition {
            SessionAcquisition::ById(_) => connection.require_reusable()?,
            SessionAcquisition::Selected(lease) => {
                if !Arc::ptr_eq(&connection, &lease.connection) {
                    return Err(AgentRuntimeError::ConnectionNotFound);
                }
            }
        }
        Ok((id, connection))
    }

    fn register_created(&self, session: Arc<Session>) -> SessionKey {
        let key = session.key();
        let agent = session.connection.agent.clone();
        self.inner.register(key.clone(), session);
        self.inner.catalog.changed(&agent);
        key
    }

    /// Creates a session in `cwd` without a prompt, to show and check the
    /// values the agent declares before a session starts (Stage 11 `03`):
    /// for a new session draft, an Actor binding or the device's default
    /// agent. Only an agent whose recorded evidence allows a draft session
    /// gets one, and one whose draft must be deleted only while it declares
    /// `session/delete`; such a draft is kept as a pending deletion of the
    /// device until a prompt makes it the user's session or its release
    /// deletes it. Values of an agent whose draft keeps them until the first
    /// prompt do not change before it ([`Self::apply_before_first_prompt`]).
    pub async fn new_draft_session(
        &self,
        id: ConnectionId,
        cwd: &Path,
    ) -> Result<SessionKey, AgentRuntimeError> {
        Ok(self
            .create_draft_session(SessionAcquisition::ById(id), cwd)
            .await?
            .0)
    }

    pub(crate) async fn new_draft_session_selected(
        &self,
        lease: &ConnectionLease,
        cwd: &Path,
    ) -> Result<(SessionKey, Option<FirstPromptSelection>), AgentRuntimeError> {
        self.create_draft_session(SessionAcquisition::Selected(lease), cwd)
            .await
    }

    async fn create_draft_session(
        &self,
        acquisition: SessionAcquisition<'_>,
        cwd: &Path,
    ) -> Result<(SessionKey, Option<FirstPromptSelection>), AgentRuntimeError> {
        let (id, connection) = self.session_acquisition(&acquisition)?;
        if connection.info.lock().unwrap().is_none() {
            self.initialize(&connection).await?;
        }
        let draft = connection.draft_session;
        if !draft.opens() || (draft.deletes() && !connection.declares_delete()) {
            return Err(AgentRuntimeError::DraftUnsupported);
        }
        let session = self
            .create_session_entry(acquisition, cwd, &[], None)
            .await?;
        let selected = self.created_first_selection(id, &session);
        if connection.is_exclusive() && selected.is_none() {
            self.close_session(&session).await;
            self.delete_unprompted(&session).await;
            return Err(AgentRuntimeError::WriterRequired);
        }
        let key = self.register_created(session.clone());
        if draft.deletes() {
            self.inner
                .add_pending_deletion(&connection.agent, &session.acp_id);
        }
        Ok((key, selected))
    }

    /// Applies the values a new session draft chose to its draft session
    /// right before its first prompt: for an agent whose draft keeps its
    /// values until the first prompt they apply only now. A value the
    /// session already has is not sent again; a refused one keeps the
    /// session without a prompt.
    pub async fn apply_before_first_prompt(
        &self,
        key: &SessionKey,
        settings: &[SettingValue],
    ) -> Result<(), AgentRuntimeError> {
        let session = self.session(key)?;
        session.connection.require_reusable()?;
        self.apply_first_values(&session, settings, None).await
    }

    pub(crate) async fn apply_selected_first_values(
        &self,
        selected: &FirstPromptSelection,
        settings: &[SettingValue],
        current: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), AgentRuntimeError> {
        let session = self.selected_first_session(selected)?;
        self.apply_first_values(&session, settings, Some((selected, current)))
            .await
    }

    async fn apply_first_values(
        &self,
        session: &Arc<Session>,
        settings: &[SettingValue],
        selected: Option<(&FirstPromptSelection, &(dyn Fn() -> bool + Sync))>,
    ) -> Result<(), AgentRuntimeError> {
        session.connection.require_open()?;
        if session.writer.lock().unwrap().is_none() {
            return Err(AgentRuntimeError::WriterRequired);
        }
        for value in settings {
            if let Some((selected, current)) = selected {
                if !current() {
                    return Err(AgentRuntimeError::SessionOrigin {
                        message: "The selected draft is no longer current".into(),
                    });
                }
                self.selected_first_session(selected)?;
            }
            let current = session
                .projection
                .lock()
                .unwrap()
                .settings()
                .iter()
                .any(|setting| setting.id == value.setting && setting.current_value == value.value);
            if !current {
                self.apply_setting(session, value).await?;
            }
        }
        if let Some((selected, current)) = selected {
            if !current() {
                return Err(AgentRuntimeError::SessionOrigin {
                    message: "The selected draft is no longer current".into(),
                });
            }
            self.selected_first_session(selected)?;
        }
        Ok(())
    }

    fn selected_first_session(
        &self,
        selected: &FirstPromptSelection,
    ) -> Result<Arc<Session>, AgentRuntimeError> {
        let writer = &selected.writer;
        let session = writer
            .session
            .upgrade()
            .ok_or(AgentRuntimeError::SessionNotFound)?;
        {
            let projection = session.projection.lock().unwrap();
            if projection.turn_active() {
                return Err(AgentRuntimeError::TurnActive);
            }
            if session.connection.is_exclusive()
                && !session
                    .connection
                    .is_exclusive_selected(ExclusiveSessionKind::First)
            {
                return Err(AgentRuntimeError::ConnectionTaken);
            }
            if self
                .with_current_prompt_writer(writer, &session, true, None, || ())
                .is_none()
            {
                return Err(AgentRuntimeError::WriterRequired);
            }
        }
        Ok(session)
    }

    /// Only a positively gone original exact draft permits the existing
    /// closed-draft fallback. Rebound/prompted or otherwise unknown writer
    /// evidence is not a fresh-launch permission.
    pub(crate) fn selected_draft_closed(&self, selected: &FirstPromptSelection) -> bool {
        let writer = &selected.writer;
        if !writer.runtime.ptr_eq(&Arc::downgrade(&self.inner)) {
            return false;
        }
        let current = self.session(&writer.key).ok();
        let original = writer.session.upgrade();
        match (current, original) {
            (None, None) => true,
            (Some(current), Some(original)) if Arc::ptr_eq(&current, &original) => {
                !original.connection.is_open() || original.writer.lock().unwrap().is_none()
            }
            (None, Some(original)) => {
                !original.connection.is_open() || original.writer.lock().unwrap().is_none()
            }
            _ => false,
        }
    }

    /// A one-work draft cannot fall back after its exact first prompt
    /// attempt was spent, even if the transport closes during refusal.
    /// The old acquisition must still be the actual exclusive generation.
    pub(crate) fn exclusive_selected_draft_closed(&self, selected: &FirstPromptSelection) -> bool {
        selected
            .writer
            .connection
            .upgrade()
            .is_some_and(|connection| connection.is_exclusive_selected(ExclusiveSessionKind::First))
            && self.selected_draft_closed(selected)
    }

    /// Retire just this actual created generation if it never became a
    /// user session. Never close a later object under the same key.
    pub(crate) async fn release_selected_first(
        &self,
        selected: &FirstPromptSelection,
    ) -> Result<(), AgentRuntimeError> {
        let writer = &selected.writer;
        if !writer.runtime.ptr_eq(&Arc::downgrade(&self.inner)) {
            return Err(AgentRuntimeError::WriterRequired);
        }
        let Some(session) = writer.session.upgrade() else {
            return Ok(());
        };
        {
            let projection = session.projection.lock().unwrap();
            if projection.turn_active() {
                return Err(AgentRuntimeError::TurnActive);
            }
            if !session.unprompted.load(Ordering::Acquire) || session.listed.load(Ordering::Acquire)
            {
                return Ok(());
            }
            let claim = session.writer.lock().unwrap();
            if !claim.as_ref().is_some_and(|claim| {
                self.matches_session_writer(writer, &session, &session.connection, claim)
            }) {
                return Ok(());
            }
        }
        // Only the same current route can receive provider close/delete.
        // On unknown/replaced routes retire the original local writer,
        // never address the provider by the replacement's key.
        let exact_route = self.session(&writer.key).ok().is_some_and(|current| {
            Arc::ptr_eq(&current, &session)
                && session
                    .connection
                    .session(&session.acp_id)
                    .is_some_and(|routed| Arc::ptr_eq(&routed, &session))
        });
        if exact_route {
            self.close_session(&session).await;
            self.delete_unprompted(&session).await;
        } else {
            session.end();
            session.connection.forget(&session.acp_id, &session);
        }
        self.inner.catalog.changed(&session.connection.agent);
        Ok(())
    }

    /// What the agent declared last on this device, per model, the latest
    /// first: values of an agent without a draft session or a connection.
    pub fn last_declarations(&self, agent: &str) -> Vec<AgentDeclaration> {
        self.inner.declarations.lock().unwrap().of(agent)
    }

    /// The host that keeps the agents' last declarations and the draft
    /// sessions to delete on the device, with what it kept of them before.
    pub fn host_drafts(
        &self,
        host: Arc<dyn DraftHost>,
        declarations: Vec<AgentDeclaration>,
        pending: Vec<PendingDeletion>,
    ) {
        self.inner
            .declarations
            .lock()
            .unwrap()
            .restore(declarations);
        *self.inner.pending_deletions.lock().unwrap() = pending;
        *self.inner.draft_host.lock().unwrap() = Some(host);
    }

    /// Deletes a session this runtime created that never got a prompt, for
    /// an agent whose draft sessions stay in its list until deleted: kept as
    /// a pending deletion until the agent confirms it.
    async fn delete_unprompted(&self, session: &Session) {
        let connection = &session.connection;
        if !connection.draft_session.deletes() || !session.unprompted.swap(false, Ordering::Relaxed)
        {
            return;
        }
        self.inner
            .add_pending_deletion(&connection.agent, &session.acp_id);
        if !connection.declares_delete() {
            return;
        }
        if connection
            .call(
                acp::SESSION_DELETE,
                acp::delete_request(&session.acp_id),
                self.timeout(),
            )
            .await
            .is_ok()
        {
            self.inner
                .remove_pending_deletion(&connection.agent, &session.acp_id);
        }
    }

    /// Deletes the pending draft sessions of the agent of a connection that
    /// just initialized, but for those a connection of this runtime still
    /// serves. A deletion the agent answers, deleted or refused, leaves the
    /// list; a lost or timed-out call leaves it for the next connection.
    fn delete_pending(&self, connection: &Connection) {
        if !connection.draft_session.deletes() || !connection.declares_delete() {
            return;
        }
        let Some(connection) = self
            .inner
            .connections
            .lock()
            .unwrap()
            .values()
            .find(|known| std::ptr::eq(known.as_ref(), connection))
            .cloned()
        else {
            return;
        };
        let served: HashSet<String> = self
            .inner
            .connections
            .lock()
            .unwrap()
            .values()
            .filter(|known| known.agent == connection.agent)
            .flat_map(|known| {
                known
                    .sessions
                    .lock()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .collect();
        let pending: Vec<PendingDeletion> = self
            .inner
            .pending_deletions
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.agent == connection.agent && !served.contains(&entry.session_id))
            .cloned()
            .collect();
        if pending.is_empty() {
            return;
        }
        let timeout = self.timeout();
        let inner = self.inner.clone();
        tokio::spawn(async move {
            for entry in pending {
                match connection
                    .call(
                        acp::SESSION_DELETE,
                        acp::delete_request(&entry.session_id),
                        timeout,
                    )
                    .await
                {
                    Ok(_) | Err(AgentRuntimeError::Agent { .. }) => {
                        inner.remove_pending_deletion(&entry.agent, &entry.session_id)
                    }
                    Err(_) => {}
                }
            }
        });
    }

    /// Changes one declared setting of a session the runtime drives (C6)
    /// and returns once the agent confirmed the value, which also reaches
    /// subscribers as a settings delta. A value the session does not
    /// declare, or one the agent refuses, is refused and the setting keeps
    /// its value.
    pub async fn set_setting(
        &self,
        key: &SessionKey,
        value: &SettingValue,
    ) -> Result<(), AgentRuntimeError> {
        let session = self.session(key)?;
        session.connection.require_open()?;
        if session.writer.lock().unwrap().is_none() {
            return Err(AgentRuntimeError::WriterRequired);
        }
        if session.connection.draft_session == DraftSession::FixedValues
            && session.unprompted.load(Ordering::Relaxed)
        {
            return Err(AgentRuntimeError::SettingRefused {
                setting: value.setting.clone(),
                value: value.value.clone(),
                reason: SettingRefusal::BeforeFirstPrompt,
            });
        }
        self.apply_setting(&session, value).await
    }

    /// Sets one declared setting and waits for the agent to confirm it.
    async fn apply_setting(
        &self,
        session: &Session,
        value: &SettingValue,
    ) -> Result<(), AgentRuntimeError> {
        let refused = |reason| AgentRuntimeError::SettingRefused {
            setting: value.setting.clone(),
            value: value.value.clone(),
            reason,
        };
        let (legacy, unstable_model) = {
            let projection = session.projection.lock().unwrap();
            let declared = projection.settings().iter().any(|setting| {
                setting.id == value.setting
                    && setting
                        .options
                        .iter()
                        .any(|option| option.value == value.value)
            });
            if !declared {
                return Err(refused(SettingRefusal::NotDeclared));
            }
            (
                projection.legacy_modes() && value.setting == normalize::LEGACY_MODE_SETTING,
                projection.unstable_models() && value.setting == normalize::UNSTABLE_MODEL_SETTING,
            )
        };
        let agent_refused = |error: AgentRuntimeError| match error {
            AgentRuntimeError::Agent { message } | AgentRuntimeError::Protocol { message } => {
                refused(SettingRefusal::Agent { message })
            }
            other => other,
        };
        if unstable_model {
            session
                .connection
                .call(
                    acp::SESSION_SET_MODEL,
                    acp::set_model_request(&session.acp_id, &value.value),
                    self.timeout(),
                )
                .await
                .map_err(agent_refused)?;
            session
                .projection
                .lock()
                .unwrap()
                .set_unstable_model(&value.value);
        } else if legacy {
            session
                .connection
                .call(
                    acp::SESSION_SET_MODE,
                    acp::set_mode_request(&session.acp_id, &value.value),
                    self.timeout(),
                )
                .await
                .map_err(agent_refused)?;
            session
                .projection
                .lock()
                .unwrap()
                .set_legacy_mode(&value.value);
        } else {
            let response = session
                .connection
                .call(
                    acp::SESSION_SET_CONFIG_OPTION,
                    acp::set_config_option_request(&session.acp_id, &value.setting, &value.value),
                    self.timeout(),
                )
                .await
                .map_err(agent_refused)?;
            let settings = acp::set_config_option_settings(response)
                .map_err(|message| refused(SettingRefusal::Agent { message }))?;
            session
                .projection
                .lock()
                .unwrap()
                .set_config_settings(settings);
        }
        self.inner.note_declared(session);
        let confirmed = session
            .projection
            .lock()
            .unwrap()
            .settings()
            .iter()
            .any(|setting| setting.id == value.setting && setting.current_value == value.value);
        if confirmed {
            Ok(())
        } else {
            Err(refused(SettingRefusal::Agent {
                message: "the agent did not confirm the value".into(),
            }))
        }
    }

    /// Closes a session the runtime does not hand out: `session/close` where
    /// the agent declares it, then the session stops holding its writer.
    async fn close_session(&self, session: &Arc<Session>) {
        if session.connection.declares_close() {
            let _ = session
                .connection
                .call(
                    acp::SESSION_CLOSE,
                    acp::close_request(&session.acp_id),
                    self.timeout(),
                )
                .await;
        }
        session.end();
        session.connection.forget(&session.acp_id, session);
    }

    /// Opens an existing session of the agent on this connection so the
    /// runtime drives it: `session/load` replays its history through the
    /// one normalizer; an agent with `resume` only continues it without
    /// history. Opening never sends a prompt. The ACP writer is claimed
    /// before the agent attaches the session, with the host's evidence
    /// about external writers. `settings` is the plan of values the host
    /// attaches the session with (C6, DF-171 R1): they apply after the
    /// session is attached and before it is handed out, as for a new
    /// session; a value the session does not declare, or one the agent
    /// refuses, closes the session again and refuses the opening. A
    /// session this connection already drives is left as it is, with the
    /// plan applied to it.
    pub async fn open_session<'a>(
        &self,
        id: ConnectionId,
        key: &SessionKey,
        directory: impl Into<ExistingSessionDirectory<'a>>,
        liveness: ExternalLiveness,
        unknown: UnknownLiveness,
        settings: &[SettingValue],
    ) -> Result<(), AgentRuntimeError> {
        let directory = directory.into();
        let connection = self.connection(id)?;
        connection.require_open()?;
        connection.require_reusable()?;
        self.open_session_entry(id, &connection, key, directory, liveness, unknown, settings)
            .await
            .map(|_| ())
    }

    /// Select an already released/unowned canonical session on the actual
    /// fresh exclusive lease. The existing writer claim, load/resume,
    /// replay and settings owners are used, never session/new or a late
    /// transfer of an existing writer. A refused selection spends the
    /// dedicated acquisition, even when no provider request was sent.
    pub async fn open_exclusive_session<'a>(
        &self,
        lease: &ConnectionLease,
        key: &SessionKey,
        directory: impl Into<ExistingSessionDirectory<'a>>,
        liveness: ExternalLiveness,
        unknown: UnknownLiveness,
        settings: &[SettingValue],
    ) -> Result<ExclusiveContinuedSelection, AgentRuntimeError> {
        let (id, connection) = self.session_acquisition(&SessionAcquisition::Selected(lease))?;
        connection.reserve_exclusive(ExclusiveSessionKind::Continued)?;
        let session = self
            .open_session_entry(
                id,
                &connection,
                key,
                directory.into(),
                liveness,
                unknown,
                settings,
            )
            .await?;
        let selected = self.with_session_writer(id, key, |current, connection, claim| {
            if !Arc::ptr_eq(current, &session)
                || !connection.is_exclusive_selected(ExclusiveSessionKind::Continued)
            {
                return None;
            }
            let writer = self.session_writer_witness(id, key, current, connection, claim)?;
            connection
                .rpc
                .while_open(|| ExclusiveContinuedSelection { writer })
        });
        if let Some(selected) = selected {
            Ok(selected)
        } else {
            // Only this actual dedicated session was opened. No selected
            // prompt could start without its exact returned handoff.
            self.close_session(&session).await;
            Err(AgentRuntimeError::WriterRequired)
        }
    }

    async fn open_session_entry(
        &self,
        id: ConnectionId,
        connection: &Arc<Connection>,
        key: &SessionKey,
        directory: ExistingSessionDirectory<'_>,
        liveness: ExternalLiveness,
        unknown: UnknownLiveness,
        settings: &[SettingValue],
    ) -> Result<Arc<Session>, AgentRuntimeError> {
        if *key
            != SessionKey::from_acp(
                &connection.agent,
                &key.session_id,
                connection.acp_id_is_native,
            )
        {
            return Err(AgentRuntimeError::SessionNotFound);
        }
        if let Ok(open) = self.session(key) {
            if connection.is_exclusive() {
                // Never attach over an actual active projection, even
                // if its writer is concurrently retiring. The registry's
                // claim below still decides ownership when it is idle.
                if open.projection.lock().unwrap().turn_active() {
                    return Err(AgentRuntimeError::TurnActive);
                }
            } else if Arc::ptr_eq(&open.connection, connection)
                && open.writer.lock().unwrap().is_some()
            {
                open.opened.store(self.next_open(), Ordering::Relaxed);
                for value in settings {
                    self.apply_setting(&open, value).await?;
                }
                return Ok(open);
            }
        }
        if connection.info.lock().unwrap().is_none() {
            self.initialize(connection).await?;
        }
        let capabilities = connection
            .info
            .lock()
            .unwrap()
            .as_ref()
            .map(|info| info.capabilities)
            .unwrap_or_default();
        let (method, history) = if capabilities.load_session {
            (
                acp::SESSION_LOAD,
                HistoryState {
                    source: HistorySource::Replay,
                    available: true,
                    truncated_items: None,
                    truncated_turns: None,
                },
            )
        } else if capabilities.resume_session {
            (
                acp::SESSION_RESUME,
                HistoryState {
                    source: HistorySource::None,
                    available: false,
                    truncated_items: None,
                    truncated_turns: None,
                },
            )
        } else {
            return Err(AgentRuntimeError::OpenUnsupported);
        };
        // A refused claim leaves an ordinary connection to the next
        // session. The exclusive acquisition already spent its selection.
        let claim = self
            .inner
            .writers
            .claim(key, Writer::Acp, liveness, unknown)
            .map_err(|refusal| AgentRuntimeError::WriterRefused { refusal })?;
        if !connection.is_exclusive() {
            self.take_for_session(id, connection, ExclusiveSessionKind::Continued)
                .await?;
        }
        let acp_id = key.session_id.clone();
        let session = self.session_entry(
            connection,
            &acp_id,
            key.clone(),
            directory.checked,
            history,
            method == acp::SESSION_LOAD,
            Some(claim),
        );
        session.listed.store(true, Ordering::Relaxed);
        let result = connection
            .call(
                method,
                acp::open_session_request(&acp_id, directory.request_cwd(connection.adapter())),
                self.timeout(),
            )
            .await;
        // The replay arrives before the answer; apply all of it first.
        connection.rpc.barrier().await;
        match result {
            Ok(response) => {
                {
                    let mut projection = session.projection.lock().unwrap();
                    projection.end_replay();
                    if let Some(declared) = acp::opened_session_settings(response) {
                        projection.set_settings(declared);
                    }
                }
                self.inner.note_declared(&session);
                for value in settings {
                    if let Err(error) = self.apply_setting(&session, value).await {
                        self.close_session(&session).await;
                        return Err(error);
                    }
                }
                self.inner.register(key.clone(), session.clone());
                Ok(session)
            }
            Err(error) => {
                connection.forget(&acp_id, &session);
                Err(error)
            }
        }
    }

    /// Reads the history of an existing session without becoming its
    /// writer: `session/load` replays it through the one normalizer, then
    /// `session/close` detaches it where the agent declares `close`. No
    /// prompt is sent. Only for an agent with recorded evidence that load
    /// and close add no turns or messages. While another process may run a
    /// turn of the session — `liveness` tells of an external writer, or is
    /// unknown with a `turn_open` by the agent's native status — it is read
    /// only by an agent with evidence that loading then leaves that turn
    /// and its store alone or that it refuses such a load (DF-177 R1). The
    /// snapshot does not follow the session afterwards: reading it again
    /// replays it anew. A session this runtime drives is left as it is.
    pub async fn read_session<'a>(
        &self,
        id: ConnectionId,
        key: &SessionKey,
        directory: impl Into<ExistingSessionDirectory<'a>>,
        liveness: ExternalLiveness,
        turn_open: bool,
    ) -> Result<(), AgentRuntimeError> {
        let directory = directory.into();
        let connection = self.connection(id)?;
        connection.require_open()?;
        connection.require_reusable()?;
        if *key
            != SessionKey::from_acp(
                &connection.agent,
                &key.session_id,
                connection.acp_id_is_native,
            )
        {
            return Err(AgentRuntimeError::SessionNotFound);
        }
        if let Ok(open) = self.session(key)
            && open.writer.lock().unwrap().is_some()
        {
            open.opened.store(self.next_open(), Ordering::Relaxed);
            return Ok(());
        }
        let external_turn = match liveness {
            ExternalLiveness::ExternalActive => true,
            ExternalLiveness::Unknown => turn_open,
            ExternalLiveness::Free => false,
        };
        if !connection.read_only_open || (external_turn && !connection.reads_during_external_turn) {
            return Err(AgentRuntimeError::ReadOnlyUnsupported);
        }
        if connection.info.lock().unwrap().is_none() {
            self.initialize(&connection).await?;
        }
        let loads = connection
            .info
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|info| info.capabilities.load_session);
        if !loads {
            return Err(AgentRuntimeError::ReadOnlyUnsupported);
        }
        self.take_for_session(id, &connection, ExclusiveSessionKind::Continued)
            .await?;
        let acp_id = key.session_id.clone();
        let session = self.session_entry(
            &connection,
            &acp_id,
            key.clone(),
            directory.checked,
            HistoryState {
                source: HistorySource::Replay,
                available: true,
                truncated_items: None,
                truncated_turns: None,
            },
            true,
            None,
        );
        let result = connection
            .call(
                acp::SESSION_LOAD,
                acp::open_session_request(&acp_id, directory.request_cwd(connection.adapter())),
                self.timeout(),
            )
            .await;
        connection.rpc.barrier().await;
        // Nothing the agent sends after the replay belongs to this reading.
        connection.forget(&acp_id, &session);
        let response = result?;
        {
            let mut projection = session.projection.lock().unwrap();
            projection.end_replay();
            if let Some(declared) = acp::opened_session_settings(response) {
                projection.set_settings(declared);
            }
        }
        self.inner.note_declared(&session);
        if connection.declares_close() {
            // A failed close leaves the session attached and idle, as an
            // agent without `close` does; the history is read either way.
            let _ = connection
                .call(
                    acp::SESSION_CLOSE,
                    acp::close_request(&acp_id),
                    self.timeout(),
                )
                .await;
        }
        self.inner.register(key.clone(), session);
        Ok(())
    }

    /// A session of `connection` that holds `claim`, if any, and receives
    /// its updates from now on.
    fn session_entry(
        &self,
        connection: &Arc<Connection>,
        acp_id: &str,
        key: SessionKey,
        cwd: &Path,
        history: HistoryState,
        replay: bool,
        claim: Option<WriterClaim>,
    ) -> Arc<Session> {
        let state = *connection.state.lock().unwrap();
        let writer = if claim.is_some() {
            WriterState::Acp
        } else {
            WriterState::None
        };
        let session = Arc::new(Session {
            acp_id: acp_id.to_string(),
            connection: connection.clone(),
            cwd: cwd.to_path_buf(),
            started_at: SystemTime::now(),
            first_prompt: Mutex::new(None),
            listed: AtomicBool::new(false),
            unprompted: AtomicBool::new(false),
            scoped_no_send: AtomicBool::new(false),
            projection: Mutex::new(Projection::new(
                key,
                cwd.to_path_buf(),
                state,
                history,
                replay,
                writer,
                self.inner.config.retention,
                self.inner.detail_bytes.clone(),
            )),
            interactions: Mutex::new(Interactions::default()),
            next_interaction: AtomicU64::new(0),
            writer: Mutex::new(claim),
            opened: AtomicU64::new(self.next_open()),
            idle_since: Mutex::new(None),
        });
        connection
            .sessions
            .lock()
            .unwrap()
            .insert(acp_id.to_string(), session.clone());
        session
    }

    fn next_open(&self) -> u64 {
        self.inner.next_open.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Stops driving a session between turns so another writer may take
    /// it: `session/close` where the agent declares it, then the writer slot
    /// is free and the session leaves the catalogue of runtime sessions. Its
    /// snapshot stays readable until it is released for idleness. A turn in
    /// progress refuses with `turn_active`; a session the runtime does not
    /// drive is already released.
    pub async fn release_session(&self, key: &SessionKey) -> Result<(), AgentRuntimeError> {
        let Ok(session) = self.session(key) else {
            return Ok(());
        };
        if session.writer.lock().unwrap().is_none() {
            return Ok(());
        }
        if session
            .connection
            .is_exclusive_accepted(ExclusiveSessionKind::First)
        {
            let idle = self
                .observe_idle_exclusive_writer(key)?
                .ok_or(AgentRuntimeError::WriterRequired)?;
            if !idle.writer.session.ptr_eq(&Arc::downgrade(&session)) {
                return Err(AgentRuntimeError::WriterRequired);
            }
            return self.retire_idle_exclusive_writer(&idle).await;
        }
        if session.connection.is_exclusive_first_retiring()
            || session
                .connection
                .is_exclusive_spent(ExclusiveSessionKind::First)
        {
            return Err(AgentRuntimeError::ConnectionTaken);
        }
        if session.connection.is_exclusive_continued() {
            // Newly selected continued acquisitions have an exact
            // generation retirement boundary, never key-only cleanup.
            return Err(AgentRuntimeError::ConnectionTaken);
        }
        if session.projection.lock().unwrap().turn_active() {
            return Err(AgentRuntimeError::TurnActive);
        }
        self.close_session(&session).await;
        self.delete_unprompted(&session).await;
        self.inner.catalog.changed(&session.connection.agent);
        Ok(())
    }

    /// Release only the actual selected reopened writer, while idle.
    /// Retire its admission under the same projection lock before awaiting
    /// provider close, so cleanup and a competing selected prompt cannot
    /// both win. No arbitrary canonical key can retire this new selection.
    pub async fn release_exclusive_continued(
        &self,
        selected: &ExclusiveContinuedSelection,
    ) -> Result<(), AgentRuntimeError> {
        let writer = &selected.writer;
        if !writer.runtime.ptr_eq(&Arc::downgrade(&self.inner)) {
            return Err(AgentRuntimeError::WriterRequired);
        }
        let Some(session) = writer.session.upgrade() else {
            return Ok(());
        };
        let retirement = {
            let projection = session.projection.lock().unwrap();
            if projection.turn_active() {
                return Err(AgentRuntimeError::TurnActive);
            }
            let claim = session.writer.lock().unwrap();
            if !claim.as_ref().is_some_and(|claim| {
                self.matches_session_writer(writer, &session, &session.connection, claim)
            }) {
                return Ok(());
            }
            session
                .connection
                .begin_exclusive_retirement(ExclusiveSessionKind::Continued, false)?
        };
        self.finish_exclusive_retirement(writer, &session).await;
        drop(retirement);
        Ok(())
    }

    async fn finish_exclusive_retirement(
        &self,
        writer: &SessionWriterWitness,
        session: &Arc<Session>,
    ) -> bool {
        // Never address a replacement on another route. As for an exact
        // selected draft, an unknown old route retires only its local claim.
        let exact_route = self.session(&writer.key).ok().is_some_and(|current| {
            Arc::ptr_eq(&current, session)
                && session
                    .connection
                    .session(&session.acp_id)
                    .is_some_and(|routed| Arc::ptr_eq(&routed, session))
        });
        if exact_route {
            self.close_session(session).await;
        } else {
            session.end();
            session.connection.forget(&session.acp_id, session);
        }
        self.inner.catalog.changed(&session.connection.agent);
        exact_route
    }

    /// The host that hears the start and end of every turn this runtime
    /// drives from now on (Stage 11 1.E «Ходы агентов»).
    pub fn observe_turns(&self, observer: Arc<dyn TurnObserver>) {
        *self.inner.turns.lock().unwrap() = Some(observer);
    }

    /// Accepts a prompt — text and links to files in order — and returns the
    /// turn id at once; the runtime owns the call, so a lost caller does not
    /// lose the prompt. A link to a missing file is refused before anything
    /// is sent.
    pub fn prompt(
        &self,
        key: &SessionKey,
        parts: &[PromptPart],
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_with(key, parts, None)
    }

    /// [`Self::prompt`] whose turn carries `mark` to the turn observer. The
    /// prompt reaches the agent after the observer prepared for the turn; a
    /// cancel requested meanwhile ends the turn `cancelled` without it.
    pub fn prompt_with(
        &self,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_holding(key, parts, mark, None)
    }

    pub fn session_workdir(&self, key: &SessionKey) -> Result<PathBuf, AgentRuntimeError> {
        Ok(self.session(key)?.cwd.clone())
    }

    pub fn prompt_holding(
        &self,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_with_origin(
            key,
            parts,
            mark,
            None,
            hold,
            svode_core::git::version_context::VersionWork::current(),
        )
    }

    pub(crate) fn prompt_with_origin(
        &self,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        origin: Option<&PendingSessionOrigin>,
        hold: Option<TurnHold>,
        version_work: Option<svode_core::git::version_context::VersionWork>,
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_admitted(key, parts, mark, origin, hold, version_work, None)
    }

    pub fn prompt_holding_admitted(
        &self,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        admission: Option<&dyn prompt::PromptAdmission>,
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_admitted(
            key,
            parts,
            mark,
            None,
            hold,
            svode_core::git::version_context::VersionWork::current(),
            admission,
        )
    }

    /// The same prompt task, narrowed to a host's actual prepared
    /// connection lease. No catalogue/read-only/unbound writer can opt in.
    /// A new launch's canonical writer can accept its first prompt here.
    pub fn prompt_scoped(
        &self,
        lease: &ConnectionLease,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
    ) -> Result<ScopedPrompt, AgentRuntimeError> {
        self.prompt_scoped_inner(lease, key, parts, mark, hold, None)
    }

    /// Observe only the actual admission of the scoped connection's turn.
    /// The accepting host checks its exact actionable Work generation in
    /// this fallible, synchronous callback. No I/O or re-entry into the
    /// agent runtime may occur under the existing admission locks.
    pub fn prompt_scoped_observed(
        &self,
        lease: &ConnectionLease,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        accepted: impl FnOnce(SessionTurnWitness) -> Result<(), AgentRuntimeError>,
    ) -> Result<ScopedPrompt, AgentRuntimeError> {
        self.prompt_scoped_inner(
            lease,
            key,
            parts,
            mark,
            hold,
            Some(Box::new(|receipt| accepted(receipt.into_turn()))),
        )
    }

    /// Irrevocably abort the exact current original unprompted scoped
    /// session before dispatch. This operation performs no prompt,
    /// native-scope release, stop, session deletion or protocol synthesis.
    pub fn abort_scoped_before_prompt(
        &self,
        lease: &ConnectionLease,
        key: &SessionKey,
    ) -> Option<ScopedNoSendRefusal> {
        let session = self.session(key).ok()?;
        let projection = session.projection.lock().ok()?;
        if projection.turn_active()
            || !session.unprompted.load(Ordering::Acquire)
            || session.listed.load(Ordering::Acquire)
        {
            return None;
        }
        self.with_session_claim(lease.id, key, false, |current, connection, claim| {
            if !Arc::ptr_eq(current, &session) || !Arc::ptr_eq(connection, &lease.connection) {
                return None;
            }
            let scope = connection.execution_scope.clone()?;
            if scope.awaiting_activation() || scope.confirmed_cessation().is_some() {
                return None;
            }
            let binding = self.session_writer_witness(lease.id, key, current, connection, claim)?;
            connection
                .rpc
                .while_open(|| {
                    (!current.scoped_no_send.swap(true, Ordering::AcqRel))
                        .then_some(ScopedNoSendRefusal { binding, scope })
                })
                .flatten()
        })
    }

    /// The original accepting host opts into one definitive no-send
    /// refusal on this actual pre-task attempt. Ordinary low-level scoped
    /// prompt methods preserve their existing semantics.
    pub fn prompt_scoped_once(
        &self,
        lease: &ConnectionLease,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
    ) -> Result<ScopedPrompt, ScopedPromptRejection> {
        self.prompt_scoped_once_inner(lease, key, parts, mark, hold, None)
    }

    pub fn prompt_scoped_once_observed(
        &self,
        lease: &ConnectionLease,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        accepted: impl FnOnce(CanonicalPromptAcceptance) -> Result<(), AgentRuntimeError>,
    ) -> Result<ScopedPrompt, ScopedPromptRejection> {
        self.prompt_scoped_once_inner(lease, key, parts, mark, hold, Some(Box::new(accepted)))
    }

    fn prompt_scoped_once_inner(
        &self,
        lease: &ConnectionLease,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        accepted: Option<
            Box<dyn FnOnce(CanonicalPromptAcceptance) -> Result<(), AgentRuntimeError> + '_>,
        >,
    ) -> Result<ScopedPrompt, ScopedPromptRejection> {
        // prompt_inner's fallible scoped acceptance, including its
        // callback, precedes projection.begin_turn and the actual task
        // spawn. Once accepted there is no fallible Result return before
        // the one provider task; do not interpret any later RPC outcome
        // as this refusal.
        self.prompt_scoped_inner(lease, key, parts, mark, hold, accepted)
            .map_err(|error| ScopedPromptRejection {
                error,
                refusal: self.abort_scoped_before_prompt(lease, key).map(Box::new),
            })
    }

    fn prompt_scoped_inner(
        &self,
        lease: &ConnectionLease,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        accepted: Option<
            Box<dyn FnOnce(CanonicalPromptAcceptance) -> Result<(), AgentRuntimeError> + '_>,
        >,
    ) -> Result<ScopedPrompt, AgentRuntimeError> {
        let (terminal, receiver) = oneshot::channel();
        let turn_id = self.prompt_inner(
            key,
            parts,
            mark,
            None,
            hold,
            svode_core::git::version_context::VersionWork::current(),
            None,
            Some(ScopedPromptRequest {
                lease,
                terminal,
                accepted,
            }),
            None,
        )?;
        Ok(ScopedPrompt {
            turn_id,
            terminal: receiver,
        })
    }

    /// Prepared canonical continuation of an already observed actual
    /// writer. The host binds the fresh turn to its accepted Work in the
    /// synchronous callback at prompt admission, before the one ordinary
    /// provider task can start. The current-work predicate is a short
    /// in-process observation only, without filesystem work. Neither
    /// callback may re-enter the runtime or wait for asynchronous work.
    /// No new task/hold/credential is issued.
    pub fn prompt_canonical_observed(
        &self,
        writer: &SessionWriterWitness,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        admission: Option<&dyn prompt::PromptAdmission>,
        current: impl Fn() -> bool,
        accepted: impl FnOnce(SessionTurnWitness),
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_continuation_observed(
            writer,
            CanonicalPromptMode::SharedContinuation,
            parts,
            mark,
            hold,
            admission,
            None,
            None,
            current,
            |receipt| accepted(receipt.into_turn()),
        )
    }

    /// One actual continued turn from the selected canonical writer of
    /// this exclusive load/resume, using the same prompt task/observer.
    /// Even a refused exact attempt spends this selection.
    pub fn prompt_exclusive_continued_observed(
        &self,
        selected: &ExclusiveContinuedSelection,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        admission: Option<&dyn prompt::PromptAdmission>,
        current: impl Fn() -> bool,
        accepted: impl FnOnce(SessionTurnWitness),
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_continuation_observed(
            &selected.writer,
            CanonicalPromptMode::ExclusiveContinuation,
            parts,
            mark,
            hold,
            admission,
            None,
            None,
            current,
            |receipt| accepted(receipt.into_turn()),
        )
    }

    /// The host can revalidate its accepted physical Work before and
    /// after the ordinary custody boundary, outside route/writer/RPC locks.
    pub(crate) fn prompt_exclusive_continued_verified(
        &self,
        selected: &ExclusiveContinuedSelection,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        admission: Option<&dyn prompt::PromptAdmission>,
        source: ExclusiveSourceStamp,
        verify: impl Fn() -> Result<(), AgentRuntimeError>,
        current: impl Fn() -> bool,
        accepted: impl FnOnce(CanonicalPromptAcceptance),
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_continuation_observed(
            &selected.writer,
            CanonicalPromptMode::ExclusiveContinuation,
            parts,
            mark,
            hold,
            admission,
            Some(source),
            Some(Box::new(verify)),
            current,
            accepted,
        )
    }

    fn prompt_continuation_observed(
        &self,
        writer: &SessionWriterWitness,
        mode: CanonicalPromptMode,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        hold: Option<TurnHold>,
        admission: Option<&dyn prompt::PromptAdmission>,
        exclusive_source: Option<ExclusiveSourceStamp>,
        verify_selected: Option<Box<dyn Fn() -> Result<(), AgentRuntimeError> + '_>>,
        current: impl Fn() -> bool,
        accepted: impl FnOnce(CanonicalPromptAcceptance),
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_inner(
            &writer.key,
            parts,
            mark,
            None,
            hold,
            svode_core::git::version_context::VersionWork::current(),
            admission,
            None,
            Some(CanonicalPromptRequest {
                writer,
                mode,
                exclusive_source,
                current: Box::new(current),
                verify_selected,
                accepted: Box::new(|witness| {
                    accepted(witness);
                    Ok(())
                }),
            }),
        )
    }

    /// Prepared first prompt of the exact actual created/selected object.
    /// The selection is internal and unprompted; no public key-based path
    /// can obtain the first-turn producer. The consume callback belongs to
    /// the existing draft owner and is atomic/no-I/O.
    pub(crate) fn prompt_selected_first(
        &self,
        selected: &FirstPromptSelection,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        origin: Option<&PendingSessionOrigin>,
        hold: Option<TurnHold>,
        version_work: Option<svode_core::git::version_context::VersionWork>,
        admission: Option<&dyn prompt::PromptAdmission>,
        exclusive_source: Option<ExclusiveSourceStamp>,
        verify_selected: impl Fn() -> Result<(), AgentRuntimeError>,
        current: impl Fn() -> bool,
        consume: impl FnOnce() -> bool,
        accepted: impl FnOnce(
            CanonicalPromptAcceptance,
            &mut dyn FnMut() -> bool,
        ) -> Result<(), AgentRuntimeError>,
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_inner(
            selected.session(),
            parts,
            mark,
            origin,
            hold,
            version_work,
            admission,
            None,
            Some(CanonicalPromptRequest {
                writer: &selected.writer,
                mode: CanonicalPromptMode::First,
                exclusive_source,
                current: Box::new(current),
                verify_selected: Some(Box::new(verify_selected)),
                accepted: Box::new(|witness| {
                    // The exact owner can atomically commit its host Work
                    // and consume this selection. Success is not sufficient
                    // unless the one actual selection was consumed.
                    let mut consume = Some(consume);
                    let mut consumed = false;
                    accepted(witness, &mut || {
                        let Some(consume) = consume.take() else {
                            return false;
                        };
                        consumed = consume();
                        consumed
                    })?;
                    if !consumed {
                        return Err(AgentRuntimeError::SessionOrigin {
                            message: "The selected draft is no longer current".into(),
                        });
                    }
                    Ok(())
                }),
            }),
        )
    }

    pub(crate) fn prompt_admitted(
        &self,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        origin: Option<&PendingSessionOrigin>,
        hold: Option<TurnHold>,
        version_work: Option<svode_core::git::version_context::VersionWork>,
        admission: Option<&dyn prompt::PromptAdmission>,
    ) -> Result<String, AgentRuntimeError> {
        self.prompt_inner(
            key,
            parts,
            mark,
            origin,
            hold,
            version_work,
            admission,
            None,
            None,
        )
    }

    fn prompt_inner(
        &self,
        key: &SessionKey,
        parts: &[PromptPart],
        mark: Option<TurnMark>,
        origin: Option<&PendingSessionOrigin>,
        hold: Option<TurnHold>,
        version_work: Option<svode_core::git::version_context::VersionWork>,
        admission: Option<&dyn prompt::PromptAdmission>,
        scoped: Option<ScopedPromptRequest<'_>>,
        canonical: Option<CanonicalPromptRequest<'_>>,
    ) -> Result<String, AgentRuntimeError> {
        let session = self.session(key)?;
        session.connection.require_open()?;
        if session.connection.is_exclusive() {
            // Spend only the exact selected first or reopened handoff.
            // Neutral, shared canonical, scoped, foreign or guessed-key
            // calls cannot consume it or reach custody/provider admission.
            let Some((request, kind)) = canonical
                .as_ref()
                .and_then(|request| request.mode.exclusive_kind().map(|kind| (request, kind)))
            else {
                return Err(AgentRuntimeError::WriterRequired);
            };
            let projection = session.projection.lock().unwrap();
            if projection.turn_active() {
                return Err(AgentRuntimeError::TurnActive);
            }
            self.with_current_prompt_writer(
                request.writer,
                &session,
                request.mode.first(),
                None,
                || session.connection.spend_exclusive(kind),
            )
            .ok_or(AgentRuntimeError::WriterRequired)??;
        } else if canonical
            .as_ref()
            .is_some_and(|request| request.mode == CanonicalPromptMode::ExclusiveContinuation)
        {
            return Err(AgentRuntimeError::WriterRequired);
        }
        if session.writer.lock().unwrap().is_none() {
            return Err(AgentRuntimeError::WriterRequired);
        }
        let images = session
            .connection
            .info
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|info| info.capabilities.image_prompt);
        let blocks = prompt::blocks(parts, images)?;
        let (text, segments) = prompt::message(parts);
        let turn_id = ulid::Ulid::new().to_string().to_ascii_lowercase();
        if let Some(verify) = canonical
            .as_ref()
            .and_then(|request| request.verify_selected.as_ref())
        {
            verify()?;
        }
        // The exclusive attempt was already spent by the exact selected
        // canonical writer above. Scoped evidence likewise comes from
        // the original selected connection, never a late catalogue
        // observation. Native sampling is outside the admission locks.
        let exclusive = session.connection.is_exclusive();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let native_root = (exclusive
            || scoped.as_ref().is_some_and(|request| {
                request.accepted.is_some()
                    && Arc::ptr_eq(&request.lease.connection, &session.connection)
            }))
        .then(|| Self::sample_initialized_root(&session.connection, None))
        .flatten();
        let scoped = {
            let mut projection = session.projection.lock().unwrap();
            if session.scoped_no_send.load(Ordering::Acquire) {
                // This exact original session was definitively refused
                // before any task. No prompt path may replay that object.
                return Err(AgentRuntimeError::WriterRequired);
            }
            if projection.turn_active() {
                return Err(AgentRuntimeError::TurnActive);
            }
            if let Some(scoped) = scoped {
                // Use the existing owner locks for the canonical fresh
                // launch's actual claim and begin its turn while they agree.
                // Session::end takes projection before writer as well.
                Some(
                    self.with_session_claim(
                        scoped.lease.id,
                        key,
                        false,
                        |current, connection, claim| {
                            if !Arc::ptr_eq(current, &session)
                                || !Arc::ptr_eq(connection, &scoped.lease.connection)
                            {
                                return None;
                            }
                            let scope = connection.execution_scope.clone()?;
                            if scope.awaiting_activation() {
                                return None;
                            }
                            let writer = self.session_writer_witness(
                                scoped.lease.id,
                                key,
                                current,
                                connection,
                                claim,
                            )?;
                            connection.rpc.while_open(|| {
                                if let Some(accepted) = scoped.accepted {
                                    if scope.confirmed_cessation().is_some() {
                                        return Err(AgentRuntimeError::WriterRequired);
                                    }
                                    let turn = SessionTurnWitness {
                                        writer: writer.clone(),
                                        turn_id: turn_id.clone(),
                                        scope: Some(scope.observation().clone()),
                                    };
                                    accepted(CanonicalPromptAcceptance {
                                        #[cfg(any(target_os = "macos", target_os = "linux"))]
                                        native_root: native_root.map(|root| {
                                            SessionConnectionRootObservation {
                                                turn: turn.clone(),
                                                root,
                                            }
                                        }),
                                        turn,
                                        exclusive: false,
                                    })?;
                                }
                                projection.begin_turn(&turn_id, &text, segments);
                                Ok(ScopedPromptBinding {
                                    writer,
                                    scope,
                                    terminal: scoped.terminal,
                                })
                            })
                        },
                    )
                    .ok_or(AgentRuntimeError::WriterRequired)??,
                )
            } else if let Some(canonical) = canonical {
                let writer = canonical.writer;
                let check_work = || {
                    let selected_current = !session.connection.is_exclusive()
                        || canonical
                            .mode
                            .exclusive_kind()
                            .is_some_and(|kind| session.connection.is_exclusive_spent(kind));
                    if selected_current && (canonical.current)() {
                        Ok(())
                    } else {
                        Err(AgentRuntimeError::SessionOrigin {
                            message: "The accepted host Work is no longer current".into(),
                        })
                    }
                };
                // Custody keeps its existing synchronous projection-only
                // lock boundary. No filesystem effect runs under the
                // additional route/writer/RPC locks. If the exact Work or
                // writer retired during custody, refuse without dispatch.
                if origin.is_some() || admission.is_some() {
                    self.with_current_prompt_writer(
                        writer,
                        &session,
                        canonical.mode.first(),
                        None,
                        &check_work,
                    )
                    .ok_or(AgentRuntimeError::WriterRequired)??;
                }
                if let Some(origin) = origin {
                    record_origin(key, origin)?;
                }
                if let Some(admission) = admission {
                    admission.claim(key, &turn_id).map_err(|error| {
                        if canonical.mode.first()
                            && matches!(
                                error,
                                AgentRuntimeError::ConnectionClosed
                                    | AgentRuntimeError::ConnectionNotFound
                                    | AgentRuntimeError::SessionNotFound
                                    | AgentRuntimeError::WriterRequired
                            )
                        {
                            // The custody owner may already have claimed
                            // the turn. A typed closed/writer error from
                            // this fence is not pre-admission fallback.
                            AgentRuntimeError::SessionOrigin {
                                message: error.to_string(),
                            }
                        } else {
                            error
                        }
                    })?;
                }
                let first = canonical.mode.first();
                let fenced = origin.is_some() || admission.is_some();
                if fenced && let Some(verify) = &canonical.verify_selected {
                    // Origin/custody used only the projection lock. Check
                    // the physical source again before taking writer/RPC
                    // locks for the synchronous, in-process commit.
                    verify()?;
                }
                self.with_current_prompt_writer(writer, &session, first, None, || {
                    check_work()?;
                    let witness = SessionTurnWitness {
                        writer: writer.clone(),
                        turn_id: turn_id.clone(),
                        scope: None,
                    };
                    let receipt = CanonicalPromptAcceptance {
                        #[cfg(any(target_os = "macos", target_os = "linux"))]
                        native_root: native_root.map(|root| SessionConnectionRootObservation {
                            turn: witness.clone(),
                            root,
                        }),
                        turn: witness,
                        exclusive,
                    };
                    if first {
                        (canonical.accepted)(receipt)?;
                        projection.begin_turn(&turn_id, &text, segments);
                    } else {
                        projection.begin_turn(&turn_id, &text, segments);
                        (canonical.accepted)(receipt)?;
                    }
                    if let Some(kind) = canonical.mode.exclusive_kind() {
                        // The same commit owns the accepted marker and
                        // actual turn. Spending started preparation, not
                        // proof that this generation ever accepted Work.
                        session
                            .connection
                            .mark_exclusive_accepted(kind, canonical.exclusive_source);
                    }
                    Ok::<_, AgentRuntimeError>(())
                })
                .ok_or_else(|| {
                    if first && fenced {
                        // Origin/custody may already have become durable.
                        // A refused generation is not a fresh-send retry.
                        AgentRuntimeError::SessionOrigin {
                            message: "The selected first prompt retired after origin/custody"
                                .into(),
                        }
                    } else {
                        AgentRuntimeError::WriterRequired
                    }
                })??;
                None
            } else {
                if let Some(origin) = origin {
                    record_origin(key, origin)?;
                }
                if let Some(admission) = admission {
                    admission.claim(key, &turn_id)?;
                }
                projection.begin_turn(&turn_id, &text, segments);
                None
            }
        };
        session.first_prompt.lock().unwrap().get_or_insert(text);
        if session.unprompted.swap(false, Ordering::Relaxed)
            && session.connection.draft_session.deletes()
        {
            self.inner
                .remove_pending_deletion(&session.connection.agent, &session.acp_id);
        }
        if !session.listed.swap(true, Ordering::Relaxed) {
            self.inner.catalog.changed(&session.connection.agent);
        }
        self.inner.enforce_detail_bound();
        let request = acp::prompt_request(&session.acp_id, &blocks);
        let turn = turn_id.clone();
        let observer = self.inner.turns.lock().unwrap().clone();
        let boundary = TurnBoundary {
            session: key.clone(),
            turn_id: turn_id.clone(),
            cwd: session.cwd.clone(),
            mark,
        };
        tokio::spawn(async move {
            let _ended = observer.clone().map(|observer| TurnEnded {
                observer,
                turn: boundary.clone(),
                hold: hold.clone(),
            });
            let _hold = hold;
            if let Some(observer) = &observer {
                observer.began(&boundary, version_work).await;
            }
            let cancelled = session.projection.lock().unwrap().cancel_requested();
            let (reason, mut error, definitive) = if cancelled {
                (StopReason::Cancelled, None, true)
            } else {
                let (response, definitive) = session
                    .connection
                    .call_observed(acp::SESSION_PROMPT, request, None)
                    .await;
                match response {
                    Ok(response) => match normalize::prompt_outcome(response) {
                        Ok((reason, error)) => (reason, error, definitive),
                        Err(message) => {
                            session.connection.set_state(ConnectionState::Degraded);
                            (StopReason::Error, Some(message.into()), false)
                        }
                    },
                    Err(AgentRuntimeError::ConnectionClosed) => {
                        (StopReason::Interrupted, None, false)
                    }
                    Err(error) => (
                        StopReason::Error,
                        Some(error.to_string().into()),
                        definitive,
                    ),
                }
            };
            // Updates the agent sent before its answer belong to this turn;
            // apply all of them before the turn ends.
            let barrier = session.connection.rpc.barrier().await;
            let confirmed = {
                let mut interactions = session.interactions.lock().unwrap();
                let mut projection = session.projection.lock().unwrap();
                let mut applied = false;
                let confirmed = if definitive && barrier {
                    scoped
                        .as_ref()
                        .filter(|binding| !binding.terminal.is_closed())
                        .and_then(|binding| {
                            let witness = &binding.writer;
                            let runtime = AgentRuntime {
                                inner: witness.runtime.upgrade()?,
                            };
                            runtime.with_session_writer(
                                witness.connection_id,
                                &witness.key,
                                |current, connection, claim| {
                                    if !Arc::ptr_eq(current, &session)
                                        || !runtime.matches_session_writer(
                                            witness, current, connection, claim,
                                        )
                                    {
                                        return None;
                                    }
                                    // Keep the current turn, writer, route and
                                    // peer observation exact through application.
                                    connection.rpc.while_open(|| {
                                        applied = true;
                                        interactions.close(Projection::pending_outcome(reason));
                                        projection.finish_turn(&turn, reason, error.take())
                                    })
                                },
                            )
                        })
                        .unwrap_or(false)
                } else {
                    false
                };
                if !applied {
                    interactions.close(Projection::pending_outcome(reason));
                    projection.finish_turn(&turn, reason, error);
                }
                confirmed
            };
            if let Some(inner) = session.connection.runtime.upgrade() {
                inner.catalog.changed(&session.connection.agent);
            }
            // Preserve the ordinary task's end-of-turn effects/hold order.
            drop(_hold);
            drop(_ended);
            if confirmed && let Some(binding) = scoped {
                let _ = binding.terminal.send(ScopedTerminalReceipt {
                    binding: binding.writer,
                    scope: binding.scope,
                    turn_id: turn,
                    outcome: reason,
                    origin: if cancelled {
                        ScopedTerminalOrigin::CancelledBeforePrompt
                    } else {
                        ScopedTerminalOrigin::ProtocolResponse
                    },
                });
            }
        });
        Ok(turn_id)
    }

    /// Requests cancellation of the active turn: answers the pending request
    /// `cancelled` and keeps the turn `cancelling` until the agent answers
    /// the prompt or the connection drops. No-op without an active turn.
    pub fn cancel(&self, key: &SessionKey) -> Result<(), AgentRuntimeError> {
        self.session(key)?.cancel();
        Ok(())
    }

    /// Cancel only the original active scoped turn. A terminal or resumed
    /// session with the same native id is not this invocation.
    pub fn cancel_current_scoped_turn(&self, witness: &SessionTurnWitness) -> bool {
        if witness.execution_scope().is_none() || !self.is_current_session_turn(witness) {
            return false;
        }
        witness
            .writer
            .session
            .upgrade()
            .is_some_and(|session| session.cancel_expected(Some(witness.turn_id())))
    }

    /// Answers the pending interaction `interaction` once. Any other call —
    /// a repeat, a stale surface, an unknown id — gets `not_pending` with the
    /// interaction's state and sends nothing. An answer that does not fit
    /// the request is refused and the request stays pending.
    pub fn answer(
        &self,
        key: &SessionKey,
        interaction: &str,
        answer: InteractionAnswer,
    ) -> Result<AnswerOutcome, AgentRuntimeError> {
        let session = self.session(key)?;
        let mut interactions = session.interactions.lock().unwrap();
        if interactions
            .open
            .as_ref()
            .is_none_or(|open| open.interaction != interaction)
        {
            return Ok(AnswerOutcome::NotPending {
                state: interactions.resolved.get(interaction).copied(),
            });
        }
        let mut projection = session.projection.lock().unwrap();
        let pending = projection
            .pending()
            .expect("an open request is the pending interaction");
        interaction::validate(pending, &answer)
            .map_err(|message| AgentRuntimeError::InvalidAnswer { message })?;
        let open = interactions
            .close(InteractionState::Answered)
            .expect("checked above");
        session
            .connection
            .rpc
            .respond(open.rpc_id, acp::answer(&answer));
        projection.resolve_pending(&open.interaction, InteractionState::Answered, Some(&answer));
        Ok(AnswerOutcome::Accepted)
    }

    /// The sessions this runtime drives and lists by runtime evidence: a
    /// created one after its first accepted prompt, an opened one from its
    /// opening, while it holds its writer (Stage 10 `02` C3).
    pub fn sessions(&self) -> Vec<RuntimeSession> {
        let bounds = self.inner.config.list;
        let sessions: Vec<(SessionKey, Arc<Session>)> = self
            .inner
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(key, session)| (key.clone(), session.clone()))
            .collect();
        let mut listed: Vec<RuntimeSession> = sessions
            .into_iter()
            .filter(|(_, session)| {
                session.listed.load(Ordering::Relaxed) && session.writer.lock().unwrap().is_some()
            })
            .map(|(key, session)| {
                let projection = session.projection.lock().unwrap();
                let title = projection
                    .title()
                    .map(|title| normalize::bounded(title, bounds.title_bytes))
                    .or_else(|| {
                        session
                            .first_prompt
                            .lock()
                            .unwrap()
                            .as_deref()
                            .and_then(|prompt| catalog::prompt_title(prompt, &bounds))
                    });
                RuntimeSession {
                    key,
                    cwd: session.cwd.clone(),
                    title,
                    status: projection.status(),
                    started_at: session.started_at,
                    last_turn_at: projection.turn_at(),
                }
            })
            .collect();
        listed.sort_by(|left, right| left.key.session_id.cmp(&right.key.session_id));
        listed
    }

    /// Opening a session in a surface: it becomes the most recently opened
    /// one for the process detail bound.
    pub fn subscribe(&self, key: &SessionKey) -> Result<SessionSubscription, AgentRuntimeError> {
        let session = self.session(key)?;
        session.opened.store(self.next_open(), Ordering::Relaxed);
        let subscription = session.projection.lock().unwrap().subscribe();
        Ok(SessionSubscription {
            snapshot: subscription.snapshot,
            deltas: subscription.deltas,
        })
    }

    /// The session's snapshot and its deltas after it for a host that
    /// records the status elsewhere, such as a Routine run. Unlike
    /// [`AgentRuntime::subscribe`] it does not open the session in a
    /// surface; like any subscriber it keeps the connection while held.
    pub fn watch(&self, key: &SessionKey) -> Result<SessionSubscription, AgentRuntimeError> {
        let subscription = self.session(key)?.projection.lock().unwrap().subscribe();
        Ok(SessionSubscription {
            snapshot: subscription.snapshot,
            deltas: subscription.deltas,
        })
    }

    pub fn observe_session_file(
        &self,
        key: &SessionKey,
        locator: crate::session_files::ItemFile,
    ) -> Option<SessionFileProof> {
        let session = self.session(key).ok()?;
        if !session.listed.load(Ordering::Acquire) || session.unprompted.load(Ordering::Acquire) {
            return None;
        }
        let (observed, revision) = {
            let projection = session.projection.lock().unwrap();
            (
                projection.observed_file(&locator)?,
                projection.observation_revision(),
            )
        };
        Some(SessionFileProof {
            runtime: self.clone(),
            key: key.clone(),
            session: Arc::downgrade(&session),
            locator,
            observed,
            cwd: session.cwd.clone(),
            checked: Arc::new(Mutex::new((revision, true))),
        })
    }

    pub fn detail(&self, key: &SessionKey, item_id: &str) -> DetailOutcome {
        match self.session(key) {
            Ok(session) => session.projection.lock().unwrap().detail(item_id),
            Err(error) => DetailOutcome::Error {
                message: error.to_string(),
            },
        }
    }

    /// The data of media segment `segment_id` of item `item_id` (Stage 10
    /// `08` R1).
    pub fn media(&self, key: &SessionKey, item_id: &str, segment_id: &str) -> MediaOutcome {
        match self.session(key) {
            Ok(session) => session
                .projection
                .lock()
                .unwrap()
                .media(item_id, segment_id),
            Err(error) => MediaOutcome::Error {
                message: error.to_string(),
            },
        }
    }

    /// Stops the agent process; its sessions end their turns `interrupted`.
    pub async fn close_connection(&self, id: ConnectionId) -> Result<(), AgentRuntimeError> {
        self.connection(id)?.terminate().await;
        Ok(())
    }

    /// Stops every managed connection when the host process exits, within
    /// the shutdown budget: each live turn gets `session/cancel` and a
    /// bounded wait for the agent's answer, then every session is closed
    /// where the agent declared `close`, then the agent process ends.
    pub async fn shutdown(&self) {
        let deadline = Instant::now() + self.inner.config.shutdown_budget;
        let connections: Vec<_> = self
            .inner
            .connections
            .lock()
            .unwrap()
            .values()
            .filter(|connection| connection.is_open())
            .cloned()
            .collect();
        let live: Vec<_> = connections
            .iter()
            .flat_map(|connection| connection.sessions())
            .filter(|session| session.projection.lock().unwrap().turn_active())
            .collect();
        for session in &live {
            session.cancel();
        }
        for session in &live {
            let _ = tokio::time::timeout_at(deadline, session.turn_end()).await;
        }
        for connection in &connections {
            if connection.declares_close() {
                for session in connection.sessions() {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    if connection
                        .call(
                            acp::SESSION_CLOSE,
                            acp::close_request(&session.acp_id),
                            Some(remaining),
                        )
                        .await
                        .is_ok()
                    {
                        session.end();
                    }
                }
            }
            connection.terminate().await;
        }
    }

    /// Kills every live agent process with its descendants at once, for a
    /// host that exits without waiting for `shutdown` (DF-365 R4). It is
    /// synchronous: it never waits for a process, a task or the tokio
    /// runtime and takes no lock a task holds across an await, so a thread
    /// that must not wait may call it while every worker is blocked, and
    /// after a panic has unwound. It only signals: a connection closes when
    /// its dispatch hears the root exit, while the runtime still runs.
    pub fn kill_process_trees(&self) {
        let stops: Vec<_> = self
            .inner
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(|connection| connection.stop.clone())
            .collect();
        for stop in stops {
            stop.kill();
        }
    }

    async fn initialize(&self, connection: &Connection) -> Result<(), AgentRuntimeError> {
        let session_failure = connection
            .adapter()
            .is_some_and(|adapter| AdapterRuntimeRegistry.reports_session_failure(adapter));
        let response = connection
            .call(
                acp::INITIALIZE,
                acp::initialize_request(session_failure),
                self.timeout(),
            )
            .await?;
        let info = acp::agent_info(response).map_err(|message| {
            connection.set_state(ConnectionState::Degraded);
            AgentRuntimeError::Protocol { message }
        })?;
        self.inner
            .declared
            .lock()
            .unwrap()
            .insert(connection.agent.clone(), info.clone());
        *connection.info.lock().unwrap() = Some(info);
        connection.set_state(ConnectionState::Ready);
        if !connection.is_exclusive() {
            self.delete_pending(connection);
        }
        Ok(())
    }

    fn timeout(&self) -> Option<Duration> {
        Some(self.inner.config.request_timeout)
    }

    fn connection(&self, id: ConnectionId) -> Result<Arc<Connection>, AgentRuntimeError> {
        self.inner
            .connections
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or(AgentRuntimeError::ConnectionNotFound)
    }

    fn session(&self, key: &SessionKey) -> Result<Arc<Session>, AgentRuntimeError> {
        self.inner
            .sessions
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .ok_or(AgentRuntimeError::SessionNotFound)
    }
}

impl Inner {
    /// Records what the session's agent declares now as its last
    /// declarations for the current model, and hands every change to the
    /// host.
    fn note_declared(&self, session: &Session) {
        let settings = session.projection.lock().unwrap().settings().to_vec();
        let version = session
            .connection
            .info
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|info| info.version.clone());
        let changed = {
            let mut declarations = self.declarations.lock().unwrap();
            declarations
                .record(
                    &session.connection.agent,
                    &settings,
                    version.as_deref(),
                    SystemTime::now(),
                )
                .then(|| declarations.all())
        };
        let host = self.draft_host.lock().unwrap().clone();
        if let (Some(all), Some(host)) = (changed, host) {
            host.declarations_changed(&all);
        }
    }

    fn add_pending_deletion(&self, agent: &str, session_id: &str) {
        let entry = PendingDeletion {
            agent: agent.to_string(),
            session_id: session_id.to_string(),
        };
        let pending = {
            let mut pending = self.pending_deletions.lock().unwrap();
            if pending.contains(&entry) {
                return;
            }
            pending.push(entry);
            pending.clone()
        };
        self.pending_deletions_changed(&pending);
    }

    fn remove_pending_deletion(&self, agent: &str, session_id: &str) {
        let pending = {
            let mut pending = self.pending_deletions.lock().unwrap();
            let before = pending.len();
            pending.retain(|entry| !(entry.agent == agent && entry.session_id == session_id));
            if pending.len() == before {
                return;
            }
            pending.clone()
        };
        self.pending_deletions_changed(&pending);
    }

    fn pending_deletions_changed(&self, pending: &[PendingDeletion]) {
        let host = self.draft_host.lock().unwrap().clone();
        if let Some(host) = host {
            host.pending_deletions_changed(pending);
        }
    }

    /// Makes `session` the one the runtime serves under `key`; a replaced
    /// session of a closed connection stops holding its data.
    fn register(&self, key: SessionKey, session: Arc<Session>) {
        let replaced = self.sessions.lock().unwrap().insert(key, session.clone());
        if let Some(old) = replaced.filter(|old| !Arc::ptr_eq(old, &session)) {
            old.connection.forget(&old.acp_id, &old);
        }
    }

    /// Releases detail of the least recently opened sessions, oldest items
    /// first, while the process is over its detail bound.
    fn enforce_detail_bound(&self) {
        let bound = self.config.retention.process_detail;
        if self.detail_bytes.load(Ordering::Relaxed) <= bound {
            return;
        }
        let connections: Vec<_> = self.connections.lock().unwrap().values().cloned().collect();
        let mut sessions: Vec<_> = connections
            .iter()
            .flat_map(|connection| connection.sessions())
            .collect();
        sessions.sort_by_key(|session| session.opened.load(Ordering::Relaxed));
        for session in sessions {
            let over = self
                .detail_bytes
                .load(Ordering::Relaxed)
                .saturating_sub(bound);
            if over == 0 {
                return;
            }
            session.projection.lock().unwrap().release_detail(over);
        }
    }

    /// Drops sessions nothing has held for `idle`: no managed writer, no
    /// live turn and no subscriber.
    fn release_idle_sessions(&self, idle: Duration) {
        let now = Instant::now();
        let known: Vec<(SessionKey, Arc<Session>)> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(key, session)| (key.clone(), session.clone()))
            .collect();
        for (key, session) in known {
            if session.idle_for(now) < idle {
                continue;
            }
            let mut sessions = self.sessions.lock().unwrap();
            if sessions
                .get(&key)
                .is_some_and(|known| Arc::ptr_eq(known, &session))
            {
                sessions.remove(&key);
            }
            drop(sessions);
            session.connection.forget(&session.acp_id, &session);
        }
    }

    /// Closes connections nothing has needed for `idle`. A connection a
    /// host acquired closes under its launch plan lock, so an acquire of
    /// the same plan never receives a connection that is closing.
    async fn close_idle_connections(&self, idle: Duration) {
        let now = Instant::now();
        let open: Vec<_> = self
            .connections
            .lock()
            .unwrap()
            .values()
            .filter(|connection| connection.is_open())
            .cloned()
            .collect();
        for connection in open {
            if connection.idle_for(now) < idle {
                continue;
            }
            let slot = connection.slot.lock().unwrap().clone();
            match slot {
                Some(slot) => {
                    let Ok(_plan) = slot.try_lock() else {
                        continue;
                    };
                    if !connection.needed() {
                        connection.terminate().await;
                    }
                }
                None => connection.terminate().await,
            }
        }
        // Plans of closed connections, such as those of finished launches,
        // are not kept.
        let connections = self.connections.lock().unwrap();
        self.slots.lock().unwrap().retain(|_, slot| {
            let Ok(current) = slot.try_lock() else {
                return true;
            };
            match *current {
                Some(id) => connections
                    .get(&id)
                    .is_some_and(|connection| connection.is_open()),
                // Kept while an acquire is about to take it.
                None => Arc::strong_count(slot) > 1,
            }
        });
    }
}

pub(crate) fn origin_error(error: impl std::fmt::Display) -> AgentRuntimeError {
    AgentRuntimeError::SessionOrigin {
        message: error.to_string(),
    }
}

fn record_origin(key: &SessionKey, origin: &PendingSessionOrigin) -> Result<(), AgentRuntimeError> {
    origin.bind(&key.origin_storage_key()).map_err(origin_error)
}

impl Session {
    fn key(&self) -> SessionKey {
        SessionKey::from_acp(
            &self.connection.agent,
            &self.acp_id,
            self.connection.acp_id_is_native,
        )
    }

    /// How long nothing has held the session's data; zero while its writer,
    /// a live turn or a subscriber does.
    fn idle_for(&self, now: Instant) -> Duration {
        let writer = self.writer.lock().unwrap().is_some();
        let held = writer || {
            let projection = self.projection.lock().unwrap();
            projection.turn_active() || projection.subscribers() > 0
        };
        let mut idle_since = self.idle_since.lock().unwrap();
        if held {
            *idle_since = None;
            return Duration::ZERO;
        }
        now - *idle_since.get_or_insert(now)
    }

    /// Requests cancellation of the active turn: answers the pending request
    /// `cancelled` and keeps the turn `cancelling` until the agent answers
    /// the prompt or the connection drops. No-op without an active turn.
    fn cancel(&self) {
        self.cancel_expected(None);
    }

    fn cancel_expected(&self, expected: Option<&str>) -> bool {
        let mut interactions = self.interactions.lock().unwrap();
        let mut projection = self.projection.lock().unwrap();
        if !projection.turn_active()
            || expected.is_some_and(|turn_id| !projection.is_active_turn(turn_id))
        {
            return false;
        }
        projection.cancelling();
        if let Some(open) = interactions.close(InteractionState::Cancelled) {
            self.connection
                .rpc
                .respond(open.rpc_id, acp::cancelled(open.kind));
            projection.resolve_pending(&open.interaction, InteractionState::Cancelled, None);
        }
        drop(projection);
        drop(interactions);
        self.connection
            .rpc
            .notify(acp::SESSION_CANCEL, acp::cancel_notification(&self.acp_id));
        true
    }

    /// Resolves once no turn is active.
    async fn turn_end(&self) {
        let mut deltas = {
            let projection = self.projection.lock().unwrap();
            if !projection.turn_active() {
                return;
            }
            projection.subscribe().deltas
        };
        loop {
            match deltas.recv().await {
                Ok(delta) => {
                    if matches!(delta.change, Change::Turn(ref turn) if turn.phase == TurnPhase::None)
                    {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if !self.projection.lock().unwrap().turn_active() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    /// The connection or the session is gone: the active turn ends
    /// `interrupted`, an open request expires and the writer slot is free.
    fn end(&self) {
        let mut interactions = self.interactions.lock().unwrap();
        interactions.close(InteractionState::Expired);
        let mut projection = self.projection.lock().unwrap();
        projection.interrupt();
        self.writer.lock().unwrap().take();
        projection.set_writer(WriterState::None);
    }
}

impl Connection {
    fn is_exclusive(&self) -> bool {
        self.exclusive.is_some()
    }

    fn is_exclusive_selected(&self, kind: ExclusiveSessionKind) -> bool {
        self.exclusive
            .as_ref()
            .is_some_and(|state| state.load(Ordering::Acquire) == kind.selected())
    }

    fn is_exclusive_spent(&self, kind: ExclusiveSessionKind) -> bool {
        self.exclusive
            .as_ref()
            .is_some_and(|state| state.load(Ordering::Acquire) == kind.spent())
    }

    fn is_exclusive_accepted(&self, kind: ExclusiveSessionKind) -> bool {
        self.exclusive
            .as_ref()
            .is_some_and(|state| state.load(Ordering::Acquire) == kind.accepted())
    }

    // The exact canonical prompt commit calls this only under the same
    // projection, current writer and RPC locks after spend/currentness.
    fn mark_exclusive_accepted(
        &self,
        kind: ExclusiveSessionKind,
        source: Option<ExclusiveSourceStamp>,
    ) {
        if let Some(state) = &self.exclusive {
            debug_assert_eq!(state.load(Ordering::Acquire), kind.spent());
            if let Some(source) = source {
                let recorded = self.exclusive_source.set(source).is_ok();
                debug_assert!(recorded);
            }
            state.store(kind.accepted(), Ordering::Release);
        }
    }

    fn is_exclusive_continued(&self) -> bool {
        self.exclusive.as_ref().is_some_and(|state| {
            matches!(
                state.load(Ordering::Acquire),
                EXCLUSIVE_CONTINUED_SELECTED
                    | EXCLUSIVE_CONTINUED_SPENT
                    | EXCLUSIVE_CONTINUED_ACCEPTED
                    | EXCLUSIVE_CONTINUED_RETIRING
                    | EXCLUSIVE_CONTINUED_RETIRED
            )
        })
    }

    fn reserve_exclusive(&self, kind: ExclusiveSessionKind) -> Result<(), AgentRuntimeError> {
        self.exclusive
            .as_ref()
            .ok_or(AgentRuntimeError::ConnectionTaken)?
            .compare_exchange(
                EXCLUSIVE_FRESH,
                kind.selected(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| AgentRuntimeError::ConnectionTaken)
    }

    fn spend_exclusive(&self, kind: ExclusiveSessionKind) -> Result<(), AgentRuntimeError> {
        self.exclusive
            .as_ref()
            .ok_or(AgentRuntimeError::WriterRequired)?
            .compare_exchange(
                kind.selected(),
                kind.spent(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(|_| AgentRuntimeError::ConnectionTaken)
    }

    fn is_exclusive_first_retiring(&self) -> bool {
        self.exclusive.as_ref().is_some_and(|state| {
            matches!(
                state.load(Ordering::Acquire),
                EXCLUSIVE_FIRST_RETIRING | EXCLUSIVE_FIRST_RETIRED
            )
        })
    }

    fn is_exclusive_retired(&self) -> bool {
        self.exclusive.as_ref().is_some_and(|state| {
            matches!(
                state.load(Ordering::Acquire),
                EXCLUSIVE_FIRST_RETIRING
                    | EXCLUSIVE_FIRST_RETIRED
                    | EXCLUSIVE_CONTINUED_RETIRING
                    | EXCLUSIVE_CONTINUED_RETIRED
            )
        })
    }

    fn begin_exclusive_retirement(
        &self,
        kind: ExclusiveSessionKind,
        accepted_only: bool,
    ) -> Result<ExclusiveRetirement<'_>, AgentRuntimeError> {
        let state = self
            .exclusive
            .as_ref()
            .ok_or(AgentRuntimeError::WriterRequired)?;
        state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current == kind.accepted()
                    || (!accepted_only
                        && (current == kind.selected()
                            || current == kind.spent()
                            || current == kind.retired())))
                .then_some(kind.retiring())
            })
            .map_err(|_| AgentRuntimeError::ConnectionTaken)?;
        Ok(ExclusiveRetirement(state, kind))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn has_exclusive_attempt(&self) -> bool {
        self.exclusive.as_ref().is_some_and(|state| {
            matches!(
                state.load(Ordering::Acquire),
                EXCLUSIVE_FIRST_ACCEPTED | EXCLUSIVE_CONTINUED_ACCEPTED
            )
        })
    }

    fn require_reusable(&self) -> Result<(), AgentRuntimeError> {
        if self.is_exclusive() {
            return Err(AgentRuntimeError::ConnectionTaken);
        }
        Ok(())
    }

    async fn list_filesystem_check<T: Send + 'static>(
        &self,
        deadline: Instant,
        check: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, AgentRuntimeError> {
        let error =
            match tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(check)).await {
                Ok(Ok(result)) => return Ok(result),
                Ok(Err(error)) => AgentRuntimeError::Protocol {
                    message: error.to_string(),
                },
                Err(_) => AgentRuntimeError::Timeout,
            };
        self.set_state(ConnectionState::Degraded);
        Err(error)
    }

    /// One agent call. Success restores a degraded connection; an error or
    /// timeout degrades it; a lost peer closes it.
    async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, AgentRuntimeError> {
        self.call_observed(method, params, timeout).await.0
    }

    async fn call_observed(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> (Result<Value, AgentRuntimeError>, bool) {
        let reply = self.rpc.request(method, params, timeout).await;
        let result = match reply.result {
            Ok(value) => {
                self.set_state(ConnectionState::Ready);
                Ok(value)
            }
            // Auth is a recovery outcome of the connection, not a failure.
            Err(RpcError::Remote {
                code: AUTH_REQUIRED,
                message,
                ..
            }) => Err(AgentRuntimeError::AuthRequired { message }),
            // The agent's own evidence of another writer is a refusal like
            // Svode's, not a failure of the connection.
            Err(RpcError::Remote {
                reason: Some(reason),
                ..
            }) if self.writer_refusal.as_deref() == Some(reason.as_str()) => {
                self.set_state(ConnectionState::Ready);
                Err(AgentRuntimeError::WriterRefused {
                    refusal: WriterRefusal::ExternalActive,
                })
            }
            Err(RpcError::Remote { message, .. }) => {
                self.set_state(ConnectionState::Degraded);
                Err(AgentRuntimeError::Agent { message })
            }
            Err(RpcError::Timeout) => {
                self.set_state(ConnectionState::Degraded);
                Err(AgentRuntimeError::Timeout)
            }
            Err(RpcError::Closed) => {
                self.terminate().await;
                Err(AgentRuntimeError::ConnectionClosed)
            }
        };
        (result, reply.definitive)
    }

    fn is_open(&self) -> bool {
        *self.state.lock().unwrap() != ConnectionState::Closed
    }

    /// A host lease, a live turn (and with it a pending interaction) or a
    /// session open in a surface keeps the connection.
    fn needed(&self) -> bool {
        self.holds.load(Ordering::SeqCst) > 0
            || self.sessions().iter().any(|session| {
                let projection = session.projection.lock().unwrap();
                projection.turn_active() || projection.subscribers() > 0
            })
    }

    /// How long nothing has needed the connection; zero while something
    /// does.
    fn idle_for(&self, now: Instant) -> Duration {
        let needed = self.needed();
        let mut idle_since = self.idle_since.lock().unwrap();
        if needed {
            *idle_since = None;
            return Duration::ZERO;
        }
        now - *idle_since.get_or_insert(now)
    }

    fn declares_delete(&self) -> bool {
        self.info
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|info| info.capabilities.delete_session)
    }

    fn declares_close(&self) -> bool {
        self.info
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|info| info.capabilities.close_session)
    }

    /// Ends the agent process with its descendants, waits for it and
    /// closes the connection, on every path to `closed` (DF-218 R2, R3).
    /// The closed connection keeps its state, agent info and stderr tail but
    /// no process, I/O tasks or pipes: the tree's end brings stderr to EOF.
    /// A second caller waits until the first has ended the tree.
    async fn terminate(&self) {
        let mut process = self.process.lock().await;
        if let Some(process) = process.take() {
            process.kill().await;
        }
        self.rpc.close();
        self.close();
    }

    fn require_open(&self) -> Result<(), AgentRuntimeError> {
        match *self.state.lock().unwrap() {
            ConnectionState::Closed => Err(AgentRuntimeError::ConnectionClosed),
            _ => Ok(()),
        }
    }

    /// `closed` is final; a later success does not reopen the connection.
    fn set_state(&self, state: ConnectionState) {
        {
            let mut current = self.state.lock().unwrap();
            if *current == state || *current == ConnectionState::Closed {
                return;
            }
            *current = state;
        }
        for session in self.sessions() {
            session.projection.lock().unwrap().set_connection(state);
        }
    }

    /// The peer is gone: turns end `interrupted`, pending requests expire.
    fn close(&self) {
        {
            let mut current = self.state.lock().unwrap();
            if *current == ConnectionState::Closed {
                return;
            }
            *current = ConnectionState::Closed;
        }
        for session in self.sessions() {
            session
                .projection
                .lock()
                .unwrap()
                .set_connection(ConnectionState::Closed);
            session.end();
        }
    }

    fn sessions(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().unwrap().values().cloned().collect()
    }

    /// The built-in agent of the connection, whose output forms the
    /// normalizer knows; none for a custom agent.
    fn adapter(&self) -> Option<AgentAdapterKind> {
        AgentAdapterKind::from_id(&self.agent)
    }

    fn session(&self, acp_id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(acp_id).cloned()
    }

    /// Stops routing updates to `session` unless another session of the
    /// same id has replaced it.
    fn forget(&self, acp_id: &str, session: &Arc<Session>) {
        let mut sessions = self.sessions.lock().unwrap();
        if sessions
            .get(acp_id)
            .is_some_and(|known| Arc::ptr_eq(known, session))
        {
            sessions.remove(acp_id);
        }
    }
}

/// Handles the agent's messages until its output ends or its root exits,
/// whichever comes first, then ends what is left of its tree (DF-218 R2).
async fn dispatch(
    connection: Weak<Connection>,
    mut incoming: mpsc::UnboundedReceiver<Incoming>,
    root_exit: Option<impl Future<Output = ()>>,
) {
    let root_exit = async {
        match root_exit {
            Some(root_exit) => root_exit.await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(root_exit);
    let root_exited = loop {
        tokio::select! {
            biased;
            message = incoming.recv() => {
                let Some(message) = message else {
                    break false;
                };
                let Some(connection) = connection.upgrade() else {
                    return;
                };
                handle(&connection, message);
            }
            () = &mut root_exit => break true,
        }
    };
    if root_exited {
        // What the root wrote before it exited still arrives; a descendant
        // that keeps its output open does not keep the connection.
        let _ = tokio::time::timeout(ROOT_EXIT_DRAIN, async {
            while let Some(message) = incoming.recv().await {
                let Some(connection) = connection.upgrade() else {
                    return;
                };
                handle(&connection, message);
            }
        })
        .await;
    }
    if let Some(connection) = connection.upgrade() {
        connection.terminate().await;
    }
}

fn handle(connection: &Connection, message: Incoming) {
    match message {
        Incoming::Notification { method, params } if method == acp::SESSION_UPDATE => {
            let Some((acp_id, normalized)) =
                normalize::session_update(params, connection.adapter())
            else {
                return;
            };
            if let Some(session) = connection.session(&acp_id) {
                let declares = matches!(
                    normalized,
                    Normalized::ConfigChange(_) | Normalized::ModeChange(_)
                );
                apply(&session, normalized);
                if let Some(runtime) = connection.runtime.upgrade() {
                    if declares {
                        runtime.note_declared(&session);
                    }
                    runtime.enforce_detail_bound();
                }
            }
        }
        Incoming::Notification { .. } => {}
        Incoming::Barrier(done) => {
            let _ = done.send(());
        }
        Incoming::Request { id, method, params } if method == acp::SESSION_REQUEST_PERMISSION => {
            request_permission(connection, id, &params);
        }
        Incoming::Request { id, method, params } if method == acp::ELICITATION_CREATE => {
            request_question(connection, id, &params);
        }
        Incoming::Request { id, method, .. } => {
            connection.rpc.respond_method_not_found(id, &method);
        }
    }
}

fn apply(session: &Session, normalized: Normalized) {
    session.projection.lock().unwrap().apply(normalized);
}

fn request_permission(connection: &Connection, id: Value, params: &RawValue) {
    match normalize::permission_request(params.get(), connection.adapter()) {
        Ok(request) => open_interaction(
            connection,
            id,
            &request.session_id,
            InteractionKind::Permission,
            request.title,
            Some(request.tool_call),
            request.options,
            Vec::new(),
        ),
        Err(_) => connection.rpc.respond(id, acp::permission_cancelled()),
    }
}

/// A form the model does not express is answered `cancel` at once and
/// named in its session's activity.
fn request_question(connection: &Connection, id: Value, params: &RawValue) {
    match normalize::question_request(params.get()) {
        Ok(request) => open_interaction(
            connection,
            id,
            &request.session_id,
            InteractionKind::Question,
            request.title,
            None,
            Vec::new(),
            request.fields,
        ),
        Err(unsupported) => {
            connection.rpc.respond(id, acp::question_cancelled());
            if let Some(session) = unsupported
                .session_id
                .and_then(|session_id| connection.session(&session_id))
            {
                apply(&session, Normalized::Generic(unsupported.reason));
            }
        }
    }
}

/// Keeps an agent request pending in the session until the user answers
/// it, the turn is cancelled or the connection is lost. A second concurrent
/// request, or one for an unknown session, is answered `cancel`. The tool
/// call of a permission is merged into its timeline item first, so the
/// subject of the request is there when the request appears.
#[allow(clippy::too_many_arguments)]
fn open_interaction(
    connection: &Connection,
    id: Value,
    session_id: &str,
    kind: InteractionKind,
    title: String,
    tool_call: Option<normalize::ToolUpdate>,
    options: Vec<InteractionOption>,
    fields: Vec<QuestionField>,
) {
    let Some(session) = connection.session(session_id) else {
        connection.rpc.respond(id, acp::cancelled(kind));
        return;
    };
    let mut interactions = session.interactions.lock().unwrap();
    if interactions.open.is_some() {
        connection.rpc.respond(id, acp::cancelled(kind));
        return;
    }
    let interaction = format!(
        "interaction:{}",
        session.next_interaction.fetch_add(1, Ordering::Relaxed) + 1
    );
    interactions.open = Some(OpenRequest {
        interaction: interaction.clone(),
        rpc_id: id,
        kind,
    });
    let mut projection = session.projection.lock().unwrap();
    let tool_call_id = tool_call.as_ref().map(|call| call.id.clone());
    if let Some(call) = tool_call {
        projection.merge_tool_call(call);
    }
    projection.set_pending(PendingInteraction {
        id: interaction,
        kind,
        title,
        tool_call_id,
        options,
        fields,
        state: InteractionState::Pending,
    });
}

async fn collect_stderr(stderr: impl AsyncRead + Unpin, tail: Arc<Mutex<Vec<u8>>>) {
    let mut stderr = stderr;
    let mut buffer = [0u8; 1024];
    while let Ok(read) = stderr.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        let mut tail = tail.lock().unwrap();
        tail.extend_from_slice(&buffer[..read]);
        if tail.len() > STDERR_TAIL_BYTES {
            let excess = tail.len() - STDERR_TAIL_BYTES;
            tail.drain(..excess);
        }
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
