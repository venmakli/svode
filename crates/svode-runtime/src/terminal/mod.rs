mod attachment;
pub mod local_sign_in;
pub use attachment::{PanelSubscription, TerminalClient};
pub(crate) mod operations;
pub use operations::{
    Operation, TerminalOperations, TerminalPlacement, open_terminal_subscription,
};
mod managed_command;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use managed_command::AcceptedTerminalPublication;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) use managed_command::CurrentManagedPty;
use managed_command::GeneratedResume;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use managed_command::PreparedTerminalHost;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
pub(crate) use managed_command::tests::native::{NativeFixture, in_clean_fixture_shell_for};
pub use managed_command::{ManagedTerminalCommandFacts, ManagedTerminalCommandWitness};
mod process_tree;
mod pty_ready;
#[cfg(windows)]
mod windows_exit;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use svode_core::agent_adapters::{AgentAdapterKind, AgentId};

use crate::identity::ProjectAddress;
use crate::lifecycle::WorkLease;
use chrono::{SecondsFormat, Utc};
use portable_pty::{Child as PtyChild, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use svode_agents::turns::TurnHold;
use uuid::Uuid;

use crate::agent_sessions::catalog::AgentSessionResumeCommand;
#[cfg(test)]
use crate::agent_sessions::terminal_evidence::agent_exit_outcome;
use crate::agent_sessions::terminal_evidence::{
    AgentTerminalStatusEvidence, AgentTerminalSurface, CurrentPtySession, LivePtyProcesses,
};
use crate::agent_sessions::{
    SavedTerminalOutcome, native_writer_key, save_terminal_outcome, terminal_resume_argv,
};
use crate::error::AppError;
use svode_agents::status::{InteractionKind, SessionState, StatusConfidence, StopReason};
use svode_agents::writer::{
    ExternalLiveness, UnknownLiveness, Writer, WriterClaim, WriterRegistry, WriterTarget,
};
use svode_core::system_path;

use pty_ready::PtyReady;

const DEFAULT_AGENT_TERMINAL_COLS: u16 = 120;
const DEFAULT_AGENT_TERMINAL_ROWS: u16 = 30;
/// How long a forced stop at exit waits for the terminal state lock.
const FORCED_STOP_LOCK_WAIT: Duration = Duration::from_millis(100);
/// How long a write into a PTY that takes no input waits before it checks
/// again that its terminal is still open.
const INPUT_WAIT_SLICE: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSession {
    pub pty_id: String,
    pub cwd: String,
    pub shell: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOutputEvent {
    pub pty_id: String,
    pub data: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalExitEvent {
    pub pty_id: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalErrorEvent {
    pub pty_id: String,
    pub message: String,
}

/// The terminal owner's existing single project hold. The embedded host
/// keeps its prior erased hold; only the standalone ProjectRuntime's typed
/// hold can support a prepared physical-source observation.
#[derive(Clone)]
pub enum TerminalProjectHold {
    Standalone(crate::project_runtime::RetainedTerminalProject),
    Embedded(TurnHold),
}

impl TerminalProjectHold {
    fn into_turn_hold(self) -> TurnHold {
        match self {
            Self::Standalone(hold) => hold.into_turn_hold(),
            Self::Embedded(hold) => hold,
        }
    }
}

/// Native presentation and optional MCP discovery belong to the placement.
/// Nothing in this observer owns the process itself.
#[derive(Clone)]
pub struct TerminalHost {
    pub discovery_path: Option<PathBuf>,
    pub deliver: Arc<dyn Fn(TerminalEvent) + Send + Sync>,
    pub finished: Arc<dyn Fn(&str, Option<TurnHold>) + Send + Sync>,
}

impl Default for TerminalHost {
    fn default() -> Self {
        Self {
            discovery_path: None,
            deliver: Arc::new(|_| {}),
            finished: Arc::new(|_, _| {}),
        }
    }
}

pub enum TerminalEvent {
    Output(TerminalOutputEvent),
    Exit(TerminalExitEvent),
    Error(TerminalErrorEvent),
}

type PanelRegistry = Arc<Mutex<HashMap<String, PanelEntry>>>;

/// Addressed panel and Agent Sessions terminals share one attachment/tail
/// owner. Local sign-in shares the stream owner but never has a project
/// address, ordinary catalogue entry or cross-participant takeover.
struct PanelEntry {
    owner: PanelOwner,
    created_at: String,
    tail: OutputTail,
    attachments: attachment::Attachments,
    // The live session is owned by TerminalProcess. Move its final
    // descriptor here on exit, so restoration cannot launch another shell.
    ended: Option<TerminalSession>,
    // Private attempts retain only a sanitized final failure in memory.
    private_exit_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TerminalProject {
    config: PathBuf,
    root: PathBuf,
    address: ProjectAddress,
    instance_id: Uuid,
}

impl TerminalProject {
    pub(crate) fn resolve(
        config: &Path,
        machine_id: Uuid,
        instance_id: Uuid,
        path: &str,
    ) -> Result<Self, AppError> {
        let root = Path::new(path).canonicalize()?;
        let entry = svode_core::project::registry::find_by_path(config, &root)?;
        Ok(Self {
            config: config.to_owned(),
            root,
            address: ProjectAddress {
                machine_id,
                project_id: entry.id,
            },
            instance_id,
        })
    }

    pub(crate) fn project_id(&self) -> &str {
        &self.address.project_id
    }
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    fn validate(&self) -> Result<(), AppError> {
        let current = Self::resolve(
            &self.config,
            self.address.machine_id,
            self.instance_id,
            &system_path::user_facing_path(&self.root),
        )?;
        if &current == self {
            Ok(())
        } else {
            Err(AppError::PathNotAccessible(self.address.project_id.clone()))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TerminalOrigin {
    Project(TerminalProject),
    LocalSignIn {
        owner: Uuid,
        agent: AgentAdapterKind,
    },
}

impl TerminalOrigin {
    fn project(&self) -> Option<&TerminalProject> {
        match self {
            Self::Project(project) => Some(project),
            Self::LocalSignIn { .. } => None,
        }
    }
}

struct PanelOwner {
    origin: TerminalOrigin,
    space_id: Option<String>,
    name: String,
    kind: TerminalViewKind,
    attempt_id: Option<Uuid>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminalViewKind {
    Panel,
    PendingSession,
    Resume,
    SignIn,
}

#[derive(Debug, Serialize, serde::Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PanelTerminal {
    #[serde(flatten)]
    pub session: TerminalSession,
    pub project_address: ProjectAddress,
    pub instance_id: Uuid,
    pub space_id: Option<String>,
    pub name: String,
    pub created_at: String,
    pub live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<Uuid>,
    #[serde(default)]
    pub session_bound: bool,
}

/// Each record is one complete decoded output chunk. Positions order this
/// ephemeral stream; neither data nor position is persisted across instances.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputChunk {
    pub position: u64,
    pub data: String,
}

#[derive(Default)]
struct OutputTail {
    chunks: VecDeque<OutputChunk>,
    size: usize,
    position: u64,
    evicted_through: u64,
}

const MAX_TAIL_BYTES: usize = 2 * 1024 * 1024;
impl OutputTail {
    fn push(&mut self, data: String) -> u64 {
        self.position += 1;
        self.size += data.len();
        self.chunks.push_back(OutputChunk {
            position: self.position,
            data,
        });
        while self.size > MAX_TAIL_BYTES {
            if let Some(oldest) = self.chunks.pop_front() {
                self.size -= oldest.data.len();
                self.evicted_through = oldest.position;
            }
        }
        self.position
    }
}

/// PTY reads do not align on UTF-8 boundaries. Carry incomplete trailing
/// bytes so a multibyte glyph crossing two reads is not two replacements.
#[derive(Default)]
struct OutputDecoder {
    pending: Vec<u8>,
}

impl OutputDecoder {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut end = self.pending.len();
        let mut offset = 0;
        while let Err(error) = std::str::from_utf8(&self.pending[offset..]) {
            offset += error.valid_up_to();
            match error.error_len() {
                Some(len) => offset += len,
                None => {
                    end = offset;
                    break;
                }
            }
        }
        let output = String::from_utf8_lossy(&self.pending[..end]).into_owned();
        self.pending.drain(..end);
        output
    }

    fn finish(self) -> String {
        String::from_utf8_lossy(&self.pending).into_owned()
    }
}

struct TerminalProcess {
    session: TerminalSession,
    /// The project the terminal is opened from, given to its shell.
    mcp_project_path: Option<String>,
    #[cfg_attr(
        windows,
        allow(dead_code, reason = "Windows protected PTY owner port pending")
    )]
    managed_token: Option<String>,
    private_sign_in: bool,
    shell_kind: TerminalShellKind,
    child: Box<dyn PtyChild + Send>,
    // Windows closes the ConPTY master after the exact child exits, while
    // the reader is still draining output. Keep the process and its work
    // lease under the same owner until the reader settles it.
    master: Option<Box<dyn MasterPty + Send>>,
    input: TerminalInput,
    _project_claim: Option<TerminalProjectHold>,
    _work: Option<WorkLease>,
    generated_resume: Option<GeneratedResume>,
}

/// The result of one write to a terminal, given to whoever queued it.
type WriteDone = Box<dyn FnOnce(Result<(), AppError>) + Send>;

/// One queued write of input to a terminal.
struct InputWrite {
    data: String,
    fence: Option<Arc<AtomicBool>>,
    done: WriteDone,
}

/// The input side of a terminal: writes go in queue order to a thread that
/// owns the PTY writer, so a PTY that does not read holds that thread alone,
/// never the caller or the `sessions` lock (DF-365 R2).
struct TerminalInput {
    queue: mpsc::Sender<InputWrite>,
    open: Arc<AtomicBool>,
}

impl TerminalInput {
    /// `ready` waits on the PTY whose master does not block (Unix); without
    /// it `writer` blocks until the PTY takes the input.
    fn start(
        pty_id: &str,
        mut writer: Box<dyn Write + Send>,
        ready: Option<PtyReady>,
        agent_surfaces: Arc<Mutex<HashMap<String, AgentTerminalSurface>>>,
    ) -> Result<Self, AppError> {
        let (queue, writes) = mpsc::channel::<InputWrite>();
        let open = Arc::new(AtomicBool::new(true));
        let still_open = open.clone();
        let pty_id = pty_id.to_string();
        thread::Builder::new()
            .name(format!("terminal-writer-{pty_id}"))
            .spawn(move || {
                // Ends once the terminal is gone and its queue is drained;
                // the writer drops here too, off the caller's thread.
                for write in writes {
                    let result = if still_open.load(Ordering::Acquire) {
                        write_input(
                            &mut *writer,
                            write.data.as_bytes(),
                            ready.as_ref(),
                            &still_open,
                            write.fence.as_deref(),
                        )
                        .map_err(|error| error.unwrap_or_else(|| session_not_found(&pty_id)))
                        .map(|()| record_input(&agent_surfaces, &pty_id))
                    } else {
                        Err(session_not_found(&pty_id))
                    };
                    (write.done)(result);
                }
            })
            .map_err(|e| {
                AppError::General(format!("Failed to spawn terminal writer thread: {e}"))
            })?;
        Ok(Self { queue, open })
    }

    /// Queues `data` behind the earlier writes; `done` gets its result.
    fn send(
        &self,
        pty_id: &str,
        data: String,
        fence: Option<Arc<AtomicBool>>,
        done: WriteDone,
    ) -> Result<(), AppError> {
        self.queue
            .send(InputWrite { data, fence, done })
            .map_err(|_| session_not_found(pty_id))
    }

    /// The writes still queued fail as for a terminal that is gone.
    fn close(&self) {
        self.open.store(false, Ordering::Release);
    }
}

impl Drop for TerminalInput {
    fn drop(&mut self) {
        self.close();
    }
}

/// Writes all of `data` into the PTY. While a PTY that does not block takes
/// no more input, it waits on `ready` in slices and stops once `open` is
/// cleared (`Err(None)`) or no program can read the PTY any more. The error
/// of the write itself comes as `Err(Some(_))`.
fn write_input(
    writer: &mut dyn Write,
    mut data: &[u8],
    ready: Option<&PtyReady>,
    open: &AtomicBool,
    fence: Option<&AtomicBool>,
) -> Result<(), Option<AppError>> {
    while !data.is_empty() {
        if fence.is_some_and(|fence| !fence.load(Ordering::Acquire)) {
            return Err(Some(attachment::writer_refused()));
        }
        match writer.write(data) {
            Ok(0) => {
                return Err(Some(
                    std::io::Error::from(std::io::ErrorKind::WriteZero).into(),
                ));
            }
            Ok(written) => data = &data[written..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let Some(ready) = ready else {
                    return Err(Some(error.into()));
                };
                if !open.load(Ordering::Acquire) {
                    return Err(None);
                }
                ready
                    .wait_writable(INPUT_WAIT_SLICE)
                    .map_err(|error| Some(error.into()))?;
            }
            Err(error) => return Err(Some(error.into())),
        }
    }
    writer.flush().map_err(|error| Some(error.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PowerShell/cmd are constructed only by Windows builds.
enum TerminalShellKind {
    Posix,
    PowerShell,
    Cmd,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalResourcePath {
    pub version: u8,
    pub kind: String,
    pub project_path: String,
    pub space_path: String,
    pub relative_path: String,
}

#[derive(Clone)]
pub struct AgentTerminalSpawn {
    pub agent_session_id: String,
    pub title: Option<String>,
    pub source: AgentId,
    pub source_session_id: String,
    /// The native target selected by re-entry; a catalogue source ID can differ.
    pub(crate) resume_session_id: String,
    pub command: AgentSessionResumeCommand,
    pub cwd: String,
    pub mcp_project_path: Option<String>,
}

/// How the agent command of a managed terminal ended, in the session status
/// vocabulary: always a stopped turn or unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentTerminalOutcomeEvidence {
    state: SessionState,
    exit_code: Option<i32>,
    reason: String,
    observed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentTerminalStatusSignal {
    request: InteractionKind,
    reason: &'static str,
}

type WriterClaims = Arc<Mutex<HashMap<String, WriterClaim>>>;

#[derive(Clone)]
pub struct TerminalManager {
    managed_connections: bool,
    sessions: Arc<Mutex<HashMap<String, TerminalProcess>>>,
    agent_surfaces: Arc<Mutex<HashMap<String, AgentTerminalSurface>>>,
    /// The writer registry of the agent runtime; a managed agent PTY holds
    /// its session's writer slot while the terminal lives.
    writers: WriterRegistry,
    writer_claims: WriterClaims,
    panels: PanelRegistry,
    retiring: Arc<Mutex<HashSet<String>>>,
    reentry: Arc<tokio::sync::Mutex<()>>,
}

pub struct TerminalRetirement {
    retiring: Arc<Mutex<HashSet<String>>>,
    path: String,
}

impl Drop for TerminalRetirement {
    fn drop(&mut self) {
        self.retiring.lock().unwrap().remove(&self.path);
    }
}

impl TerminalManager {
    pub fn new(writers: WriterRegistry) -> Self {
        Self::new_with_managed_connections(writers, false)
    }

    pub fn new_with_managed_connections(
        writers: WriterRegistry,
        managed_connections: bool,
    ) -> Self {
        Self {
            managed_connections,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            agent_surfaces: Arc::new(Mutex::new(HashMap::new())),
            writers,
            writer_claims: Arc::new(Mutex::new(HashMap::new())),
            panels: Default::default(),
            retiring: Default::default(),
            reentry: Default::default(),
        }
    }

    pub fn writers(&self) -> &WriterRegistry {
        &self.writers
    }

    /// Resolve the selected ready Space in the actual execution project, not
    /// from a client-provided arbitrary cwd. Retain project and work leases.
    pub(crate) fn spawn_panel(
        &self,
        host: TerminalHost,
        project: TerminalProject,
        space_path: String,
        cols: u16,
        rows: u16,
        project_claim: Option<TerminalProjectHold>,
        work: Option<WorkLease>,
    ) -> Result<PanelTerminal, AppError> {
        let (space, space_id) = resolve_terminal_space(&project.root, &space_path)?;
        let name = svode_core::page::read_project_config(&space)?.name;
        let session = self.spawn_with_mcp_context(
            host,
            system_path::user_facing_path(&space),
            Some(system_path::user_facing_path(&project.root)),
            None,
            cols,
            rows,
            project_claim,
            Some(PanelOwner {
                origin: TerminalOrigin::Project(project.clone()),
                space_id,
                name,
                kind: TerminalViewKind::Panel,
                attempt_id: None,
            }),
            work,
            None,
        )?;
        self.panel_list(&project)?
            .into_iter()
            .find(|item| item.session.pty_id == session.pty_id)
            .ok_or_else(|| session_not_found(&session.pty_id))
    }

    pub(crate) fn require_panel(
        &self,
        project: &TerminalProject,
        pty_id: &str,
    ) -> Result<(), AppError> {
        if self
            .panels
            .lock()
            .unwrap()
            .get(pty_id)
            .is_some_and(|entry| entry.owner.origin.project() == Some(project))
        {
            Ok(())
        } else {
            Err(session_not_found(pty_id))
        }
    }

    pub(crate) fn panel_list(
        &self,
        project: &TerminalProject,
    ) -> Result<Vec<PanelTerminal>, AppError> {
        self.addressed_list(project, TerminalViewKind::Panel)
    }

    fn addressed_list(
        &self,
        project: &TerminalProject,
        kind: TerminalViewKind,
    ) -> Result<Vec<PanelTerminal>, AppError> {
        let sessions = self.sessions.lock().unwrap();
        let panels = self.panels.lock().unwrap();
        let surfaces = self.agent_surfaces.lock().unwrap();
        let mut list = panels
            .iter()
            .filter_map(|(id, entry)| {
                if entry.owner.origin.project() != Some(project) || entry.owner.kind != kind {
                    return None;
                }
                let live = sessions.get(id).map(|process| &process.session);
                let session = live.or(entry.ended.as_ref())?.clone();
                Some(PanelTerminal {
                    session,
                    project_address: project.address.clone(),
                    instance_id: project.instance_id,
                    space_id: entry.owner.space_id.clone(),
                    name: entry.owner.name.clone(),
                    created_at: entry.created_at.clone(),
                    live: live.is_some(),
                    attempt_id: entry.owner.attempt_id,
                    session_bound: surfaces.contains_key(id),
                })
            })
            .collect::<Vec<_>>();
        list.sort_by(|a, b| a.session.pty_id.cmp(&b.session.pty_id));
        Ok(list)
    }

    pub(crate) fn pending_sessions(
        &self,
        project: &TerminalProject,
    ) -> Result<Vec<PanelTerminal>, AppError> {
        self.addressed_list(project, TerminalViewKind::PendingSession)
    }

    pub(crate) fn pending_attempt(
        &self,
        project: &TerminalProject,
        space_path: &str,
        title: &str,
        attempt_id: Uuid,
    ) -> Result<Option<PanelTerminal>, AppError> {
        let (space, space_id) = resolve_terminal_space(&project.root, space_path)?;
        let found = self
            .pending_sessions(project)?
            .into_iter()
            .find(|item| item.attempt_id == Some(attempt_id));
        if let Some(item) = &found {
            if item.name != title
                || item.space_id != space_id
                || item.session.cwd != system_path::user_facing_path(&space)
            {
                return Err(AppError::PathNotAccessible(space_path.into()));
            }
        }
        Ok(found)
    }

    pub(crate) fn terminal_for_registration(
        &self,
        project: &TerminalProject,
        pty_id: &str,
    ) -> Result<(PanelTerminal, bool), AppError> {
        for kind in [TerminalViewKind::Panel, TerminalViewKind::PendingSession] {
            if let Some(terminal) = self
                .addressed_list(project, kind)?
                .into_iter()
                .find(|item| item.live && item.session.pty_id == pty_id)
            {
                return Ok((terminal, kind == TerminalViewKind::Panel));
            }
        }
        Err(session_not_found(pty_id))
    }

    pub(crate) async fn lock_reentry(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.reentry.lock().await
    }

    pub(crate) fn spawn_pending_session(
        &self,
        host: TerminalHost,
        project: TerminalProject,
        space_path: String,
        title: String,
        attempt_id: Uuid,
        cols: u16,
        rows: u16,
        claim: Option<TerminalProjectHold>,
        work: Option<WorkLease>,
    ) -> Result<PanelTerminal, AppError> {
        let (space, space_id) = resolve_terminal_space(&project.root, &space_path)?;
        let session = self.spawn_with_mcp_context(
            host,
            system_path::user_facing_path(&space),
            Some(system_path::user_facing_path(&project.root)),
            None,
            cols,
            rows,
            claim,
            Some(PanelOwner {
                origin: TerminalOrigin::Project(project.clone()),
                space_id,
                name: title,
                kind: TerminalViewKind::PendingSession,
                attempt_id: Some(attempt_id),
            }),
            work,
            None,
        )?;
        self.pending_sessions(&project)?
            .into_iter()
            .find(|item| item.session.pty_id == session.pty_id)
            .ok_or_else(|| session_not_found(&session.pty_id))
    }

    pub fn is_addressed(&self, pty_id: &str) -> bool {
        self.panels.lock().unwrap().contains_key(pty_id)
    }

    pub(crate) fn prepare_panel_resource(
        &self,
        project: &TerminalProject,
        pty_id: &str,
        resource: TerminalResourcePath,
    ) -> Result<String, AppError> {
        self.require_panel(project, pty_id)?;
        resolve_terminal_space(&project.root, &resource.space_path)?;
        self.prepare_resource_paths(pty_id, vec![resource])
    }

    pub fn spawn(
        &self,
        host: TerminalHost,
        cwd: String,
        mcp_project_path: Option<String>,
        cols: u16,
        rows: u16,
        project_claim: Option<TurnHold>,
    ) -> Result<TerminalSession, AppError> {
        self.spawn_with_mcp_context(
            host,
            cwd,
            mcp_project_path,
            None,
            cols,
            rows,
            project_claim.map(TerminalProjectHold::Embedded),
            None,
            None,
            None,
        )
    }

    /// A shell terminal that runs `program` with `args` as its first input,
    /// so the user sees and answers the command as if typed by hand.
    pub fn spawn_command_shell(
        &self,
        host: TerminalHost,
        cwd: String,
        program: &str,
        args: &[String],
    ) -> Result<TerminalSession, AppError> {
        let session = self.spawn(
            host,
            cwd,
            None,
            DEFAULT_AGENT_TERMINAL_COLS,
            DEFAULT_AGENT_TERMINAL_ROWS,
            None,
        )?;
        if let Err(error) = self.write(&session.pty_id, &agent_initial_shell_input(program, args)) {
            let _ = self.kill(&session.pty_id);
            return Err(error);
        }
        Ok(session)
    }

    fn spawn_with_mcp_context(
        &self,
        host: TerminalHost,
        cwd: String,
        mcp_project_path: Option<String>,
        writer_claim: Option<WriterClaim>,
        cols: u16,
        rows: u16,
        project_claim: Option<TerminalProjectHold>,
        panel: Option<PanelOwner>,
        work: Option<WorkLease>,
        generated_resume: Option<GeneratedResume>,
    ) -> Result<TerminalSession, AppError> {
        let cwd_path = canonical_cwd(&cwd)?;
        let cwd_display = system_path::user_facing_path(&cwd_path);
        let mcp_project_path = mcp_project_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(canonical_cwd)
            .transpose()?;
        let retiring = self.retiring.lock().unwrap();
        if mcp_project_path
            .as_ref()
            .is_some_and(|path| retiring.contains(&system_path::user_facing_path(path)))
        {
            return Err(AppError::General(
                "The terminal project is being removed".into(),
            ));
        }
        if let Some(project) = panel.as_ref().and_then(|owner| owner.origin.project()) {
            project.validate()?;
        }
        let size = pty_size(cols, rows);
        let shell = default_shell();

        let pair = native_pty_system()
            .openpty(size)
            .map_err(|e| AppError::General(format!("Failed to open terminal PTY: {e}")))?;

        let mut cmd = shell_command(&shell, &cwd_path);
        let managed_token = (self.managed_connections
            && cfg!(any(target_os = "macos", target_os = "linux", windows))
            && work.is_some()
            && panel.as_ref().is_some_and(|panel| {
                matches!(
                    panel.kind,
                    TerminalViewKind::Resume | TerminalViewKind::PendingSession
                )
            }))
        .then(|| uuid::Uuid::new_v4().to_string());
        cmd.env_remove(svode_tools::host::MANAGED_AGENT_TOKEN_ENV);
        if let Some(token) = &managed_token {
            cmd.env(svode_tools::host::MANAGED_AGENT_TOKEN_ENV, token);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        if let Some(discovery_path) = &host.discovery_path {
            cmd.env(
                svode_tools::host::MCP_DISCOVERY_ENV,
                system_path::user_facing_path(discovery_path),
            );
        }
        let mcp_project_path = mcp_project_path.map(|path| system_path::user_facing_path(&path));
        if let Some(path) = &mcp_project_path {
            cmd.env(svode_tools::host::MCP_PROJECT_PATH_ENV, path);
        }

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| AppError::General(format!("Failed to create terminal reader: {e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| AppError::General(format!("Failed to create terminal writer: {e}")))?;
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| AppError::General(format!("Failed to spawn terminal shell: {e}")))?;

        let pty_id = ulid::Ulid::new().to_string().to_lowercase();
        let input = master_ready(&*pair.master).and_then(|(read_ready, write_ready)| {
            let input =
                TerminalInput::start(&pty_id, writer, write_ready, self.agent_surfaces.clone())?;
            Ok((input, read_ready))
        });
        let (input, read_ready) = match input {
            Ok(input) => input,
            Err(error) => {
                let mut child = child;
                let _ = child.kill();
                return Err(error);
            }
        };
        let session = TerminalSession {
            pty_id: pty_id.clone(),
            cwd: cwd_display,
            shell: shell.display(),
            cols: size.cols,
            rows: size.rows,
        };

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let generated_resume = generated_resume.map(|mut prepared| {
            prepared.set_native_shell_program(&shell.program);
            prepared
        });
        let process = TerminalProcess {
            session: session.clone(),
            mcp_project_path,
            managed_token,
            private_sign_in: panel
                .as_ref()
                .is_some_and(|owner| owner.kind == TerminalViewKind::SignIn),
            shell_kind: shell.kind,
            child,
            master: Some(pair.master),
            input,
            _project_claim: project_claim.clone(),
            _work: work,
            generated_resume,
        };

        self.sessions
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?
            .insert(pty_id.clone(), process);
        // Held before the reader loop starts, which releases it on exit.
        if let Some(claim) = writer_claim {
            self.writer_claims
                .lock()
                .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?
                .insert(pty_id.clone(), claim);
        }

        let generic = panel.is_some();
        if let Some(owner) = panel {
            self.panels.lock().unwrap().insert(
                pty_id.clone(),
                PanelEntry {
                    owner,
                    created_at: now_rfc3339(),
                    tail: Default::default(),
                    attachments: Default::default(),
                    ended: None,
                    private_exit_error: None,
                },
            );
        }

        if let Err(e) = spawn_reader_loop(
            host,
            self.sessions.clone(),
            self.agent_surfaces.clone(),
            self.writer_claims.clone(),
            pty_id.clone(),
            reader,
            read_ready,
            project_claim,
            self.panels.clone(),
            generic,
        ) {
            if let Some(mut process) = self
                .sessions
                .lock()
                .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?
                .remove(&pty_id)
            {
                let _ = process.child.kill();
            }
            self.panels.lock().unwrap().remove(&pty_id);
            release_writer(&self.writer_claims, &pty_id);
            return Err(e);
        }

        #[cfg(windows)]
        if let Err(error) = windows_exit::follow(self.sessions.clone(), &pty_id) {
            // The reader is already running and can drain the pseudoconsole
            // on ordinary kill/retirement. Do not hand off an unobserved
            // Windows child that could never settle its work on natural exit.
            let _ = self.kill(&pty_id);
            return Err(error);
        }

        drop(retiring);
        Ok(session)
    }

    /// Native integration fixture for the existing generated command
    /// path. The actual server supplies its admitted Work, physical held
    /// project and terminal host, and binds its real Git turn before
    /// delivering this benign test command.
    #[cfg(all(
        feature = "test-support",
        any(target_os = "macos", target_os = "linux")
    ))]
    pub fn prepare_native_agent_bridge_fixture(
        &self,
        host: TerminalHost,
        runtime: &crate::identity::RuntimeHost,
        root: &Path,
        hold: crate::project_runtime::RetainedTerminalProject,
        work: WorkLease,
        program: String,
        args: Vec<String>,
    ) -> Result<(TerminalSession, AgentTerminalSpawn), AppError> {
        let project = TerminalProject::resolve(
            runtime.config_dir(),
            runtime.identity().machine.id,
            runtime.identity().instance_id,
            &system_path::user_facing_path(root),
        )?;
        let source = AgentAdapterKind::Codex.id();
        let cwd = system_path::user_facing_path(root);
        let spawn = AgentTerminalSpawn {
            agent_session_id: "codex:native-bridge-fixture".into(),
            title: Some("native bridge fixture".into()),
            source,
            source_session_id: "native-bridge-row".into(),
            resume_session_id: "native-bridge-resume".into(),
            command: AgentSessionResumeCommand {
                display: "native fixture".into(),
                program,
                args,
                cwd: Some(cwd.clone()),
            },
            cwd: cwd.clone(),
            mcp_project_path: Some(cwd),
        };
        let writer = self
            .writers
            .claim(
                &native_writer_key(&spawn.source, &spawn.resume_session_id),
                Writer::Pty,
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
            )
            .map_err(|error| AppError::General(format!("{error:?}")))?;
        let session = self.spawn_agent_shell_session(
            host,
            project,
            &spawn,
            writer,
            Some(TerminalProjectHold::Standalone(hold)),
            Some(work),
        )?;
        Ok((session, spawn))
    }

    /// Prepare the exact managed resume PTY. The accepted Git turn is bound
    /// before `start_agent_command` delivers the command to the shell.
    pub(crate) fn spawn_agent_shell_session(
        &self,
        host: TerminalHost,
        project: TerminalProject,
        spawn: &AgentTerminalSpawn,
        writer_claim: WriterClaim,
        project_claim: Option<TerminalProjectHold>,
        work: Option<WorkLease>,
    ) -> Result<TerminalSession, AppError> {
        let cwd = Path::new(&spawn.cwd).canonicalize()?;
        if !cwd.starts_with(&project.root) {
            return Err(AppError::PathNotAccessible(spawn.cwd.clone()));
        }
        // The historic cwd can fall back to the ready project. Address the
        // actual resolved cwd's registered Space, not the stale label.
        let scope = svode_core::page::ready_child_space_for_directory(&project.root, &cwd)
            .map(|(_, path)| path)
            .unwrap_or_else(|| project.root.clone());
        let (_, space_id) =
            resolve_terminal_space(&project.root, &system_path::user_facing_path(&scope))?;
        let generated_resume = GeneratedResume::prepare(
            &self.writers,
            &project,
            &cwd,
            space_id.as_deref(),
            spawn,
            &writer_claim,
        );
        let session = self.spawn_with_mcp_context(
            host,
            spawn.cwd.clone(),
            Some(system_path::user_facing_path(&project.root)),
            Some(writer_claim),
            DEFAULT_AGENT_TERMINAL_COLS,
            DEFAULT_AGENT_TERMINAL_ROWS,
            project_claim,
            Some(PanelOwner {
                origin: TerminalOrigin::Project(project),
                space_id,
                name: spawn.title.clone().unwrap_or_else(|| "Session".into()),
                kind: TerminalViewKind::Resume,
                attempt_id: None,
            }),
            work,
            generated_resume,
        )?;
        Ok(session)
    }

    pub(crate) fn register_addressed_session(
        &self,
        project: &TerminalProject,
        pty_id: &str,
        session: &crate::agent_sessions::catalog::AgentSession,
    ) -> Result<(), AppError> {
        self.require_panel(project, pty_id)?;
        let sessions = self.sessions.lock().unwrap();
        let process = sessions
            .get(pty_id)
            .ok_or_else(|| session_not_found(pty_id))?;
        let mut surfaces = self.agent_surfaces.lock().unwrap();
        if let Some(surface) = surfaces.get(pty_id) {
            return if session.is_addressed_by(&surface.agent_session_id)
                || (surface.source == session.source
                    && surface.source_session_id == session.source_session_id)
            {
                Ok(())
            } else {
                Err(AppError::General(
                    "Terminal follows a different agent session".into(),
                ))
            };
        }
        let panels = self.panels.lock().unwrap();
        let entry = panels
            .get(pty_id)
            .filter(|entry| {
                entry.owner.origin.project() == Some(project)
                    && entry.owner.kind != TerminalViewKind::Resume
            })
            .ok_or_else(|| session_not_found(pty_id))?;
        self.hold_existing_session_writer(pty_id, &session.source, &session.source_session_id)?;
        surfaces.insert(
            pty_id.into(),
            agent_surface_from_existing_session(
                pty_id.into(),
                session.id.clone(),
                Some(session.title.clone()),
                session.source.clone(),
                session.source_session_id.clone(),
                process.mcp_project_path.clone(),
                process.session.cwd.clone(),
                entry.created_at.clone(),
            ),
        );
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn register_existing_agent_session(
        &self,
        pty_id: String,
        agent_session_id: String,
        title: Option<String>,
        source: AgentId,
        source_session_id: String,
        shell_cwd: Option<String>,
        created_at: Option<String>,
    ) -> Result<(), AppError> {
        let (session_cwd, mcp_project_path) = {
            let sessions = self
                .sessions
                .lock()
                .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;
            let process = sessions.get(&pty_id).ok_or_else(|| {
                AppError::General(format!("Terminal session not found: {pty_id}"))
            })?;
            (
                process.session.cwd.clone(),
                process.mcp_project_path.clone(),
            )
        };

        self.hold_existing_session_writer(&pty_id, &source, &source_session_id)?;

        let surface = agent_surface_from_existing_session(
            pty_id,
            agent_session_id,
            title,
            source,
            source_session_id,
            mcp_project_path,
            shell_cwd.unwrap_or(session_cwd),
            created_at.unwrap_or_else(now_rfc3339),
        );

        self.register_agent_surface(surface)
    }

    /// A shell tab where the user started the agent CLI becomes the writer
    /// of the session it is linked to. The CLI already runs in this PTY, so
    /// the only evidence at hand about other processes is none.
    fn hold_existing_session_writer(
        &self,
        pty_id: &str,
        source: &AgentId,
        source_session_id: &str,
    ) -> Result<(), AppError> {
        let key = native_writer_key(source, source_session_id);
        let mut claims = self
            .writer_claims
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;
        if claims
            .get(pty_id)
            .is_some_and(|claim| claim.target() == &WriterTarget::Session(key.clone()))
        {
            return Ok(());
        }
        claims.remove(pty_id);
        let claim = self
            .writers
            .claim(
                &key,
                Writer::Pty,
                ExternalLiveness::Unknown,
                UnknownLiveness::NotConfirmed,
            )
            .map_err(|refusal| svode_agents::AgentRuntimeError::WriterRefused { refusal })?;
        claims.insert(pty_id.to_string(), claim);
        Ok(())
    }

    /// Queues `data` for the PTY of `pty_id` behind the earlier writes and
    /// returns at once; `done` gets the result of the write. The `sessions`
    /// lock is held only to queue it (DF-365 R2).
    fn queue_write(
        &self,
        pty_id: &str,
        data: String,
        done: impl FnOnce(Result<(), AppError>) + Send + 'static,
    ) -> Result<(), AppError> {
        self.queue_write_fenced(pty_id, data, None, done)
    }

    fn queue_write_fenced(
        &self,
        pty_id: &str,
        data: String,
        fence: Option<Arc<AtomicBool>>,
        done: impl FnOnce(Result<(), AppError>) + Send + 'static,
    ) -> Result<(), AppError> {
        let mut sessions = self.sessions.lock().unwrap();
        let process = sessions
            .get_mut(pty_id)
            .ok_or_else(|| session_not_found(pty_id))?;
        if !data.is_empty()
            && process
                .generated_resume
                .as_ref()
                .is_some_and(GeneratedResume::is_pending)
        {
            process.generated_resume = None;
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if !data.is_empty()
            && let Some(prepared) = process.generated_resume.as_mut()
        {
            prepared.cancel_pending_native_capture();
        }
        process.input.send(pty_id, data, fence, Box::new(done))
    }

    /// Queues `data` in call order and gives the result of its write as a
    /// future, which waits without holding a thread; for `terminal_write`.
    pub fn write_queued(
        &self,
        pty_id: &str,
        data: String,
    ) -> Result<impl Future<Output = Result<(), AppError>> + Send + use<>, AppError> {
        let (done, written) = tokio::sync::oneshot::channel();
        self.queue_write(pty_id, data, move |result| {
            let _ = done.send(result);
        })?;
        let pty_id = pty_id.to_string();
        Ok(async move {
            written
                .await
                .unwrap_or_else(|_| Err(session_not_found(&pty_id)))
        })
    }

    /// Writes `data` and waits for its result, for a caller off the main
    /// thread that goes on only after its input is in the PTY.
    fn write(&self, pty_id: &str, data: &str) -> Result<(), AppError> {
        let (done, written) = mpsc::sync_channel(1);
        self.queue_write(pty_id, data.to_string(), move |result| {
            let _ = done.send(result);
        })?;
        written
            .recv()
            .unwrap_or_else(|_| Err(session_not_found(pty_id)))
    }

    pub fn resize(&self, pty_id: &str, cols: u16, rows: u16) -> Result<(), AppError> {
        let size = pty_size(cols, rows);
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;
        let process = sessions
            .get_mut(pty_id)
            .ok_or_else(|| AppError::General(format!("Terminal session not found: {pty_id}")))?;

        process
            .master
            .as_mut()
            .ok_or_else(|| session_not_found(pty_id))?
            .resize(size)
            .map_err(|e| AppError::General(format!("Failed to resize terminal: {e}")))?;
        process.session.cols = size.cols;
        process.session.rows = size.rows;
        Ok(())
    }

    pub fn kill(&self, pty_id: &str) -> Result<(), AppError> {
        let panel = self.panels.lock().unwrap().remove(pty_id).map(|mut entry| {
            entry.end();
            entry
        });
        let process = self
            .sessions
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?
            .remove(pty_id);

        let kill_result = if let Some(mut process) = process {
            process.input.close();
            let result = process
                .child
                .kill()
                .map_err(|e| AppError::General(format!("Failed to kill terminal: {e}")));
            let _ = process.child.wait();
            result
        } else {
            Ok(())
        };
        self.finish_surface(
            pty_id,
            INTERRUPTED,
            None,
            "managed terminal stopped by user",
        );
        release_writer(&self.writer_claims, pty_id);

        drop(panel);
        kill_result
    }

    /// Embedded removal is explicit and retains its previous behavior of
    /// terminating project shells. Fence a concurrent terminal spawn
    /// until that removal has completed.
    pub fn begin_project_removal(&self, project: &Path) -> Result<TerminalRetirement, AppError> {
        let path = system_path::user_facing_path(
            &project
                .canonicalize()
                .unwrap_or_else(|_| project.to_owned()),
        );
        if !self.retiring.lock().unwrap().insert(path.clone()) {
            return Err(AppError::General(
                "The terminal project is being removed".into(),
            ));
        }
        let retirement = TerminalRetirement {
            retiring: self.retiring.clone(),
            path,
        };
        self.kill_project(project);
        Ok(retirement)
    }

    /// Explicit project removal, unlike closing a window, ends its shells
    /// and forgets their presentation history.
    fn kill_project(&self, project: &Path) {
        let path = system_path::user_facing_path(
            &project
                .canonicalize()
                .unwrap_or_else(|_| project.to_path_buf()),
        );
        let ids: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|p| p.mcp_project_path.as_deref() == Some(path.as_str()))
            .map(|p| p.session.pty_id.clone())
            .collect();
        for id in ids {
            if let Err(error) = self.kill(&id) {
                tracing::warn!(%error, "could not stop terminal {id}");
            }
        }
        self.panels.lock().unwrap().retain(|_, entry| {
            entry
                .owner
                .origin
                .project()
                .is_none_or(|project| system_path::user_facing_path(&project.root) != path)
        });
    }

    /// Project retirement on a separate host is fenced by Lifecycle. Once
    /// retirement commits there can only be ended panel records to forget.
    pub fn forget_retired_project(&self, project: &ProjectAddress) {
        self.panels.lock().unwrap().retain(|_, entry| {
            entry
                .owner
                .origin
                .project()
                .is_none_or(|owner| owner.address != *project)
                || entry.ended.is_none()
        });
    }

    pub fn kill_all(&self) {
        let mut panels = std::mem::take(&mut *self.panels.lock().unwrap());
        for panel in panels.values_mut() {
            panel.end();
        }
        let processes = match self.sessions.lock() {
            Ok(mut sessions) => sessions
                .drain()
                .map(|(_, process)| process)
                .collect::<Vec<_>>(),
            Err(_) => {
                tracing::error!("Failed to kill terminal sessions: state lock poisoned");
                return;
            }
        };

        for mut process in processes {
            if let Err(e) = process.child.kill() {
                tracing::warn!("Failed to kill terminal {}: {e}", process.session.pty_id);
            }
            let _ = process.child.wait();
        }
        let pty_ids = self
            .agent_surfaces
            .lock()
            .map(|surfaces| surfaces.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        for pty_id in pty_ids {
            self.finish_surface(
                &pty_id,
                INTERRUPTED,
                None,
                "managed terminal stopped during application shutdown",
            );
        }
        if let Ok(mut claims) = self.writer_claims.lock() {
            claims.clear();
        }
        drop(panels);
    }

    /// Signals every terminal process still here to stop and returns at
    /// once, for a host that exits without waiting for `kill_all` (DF-365 R3
    /// step 3, R4). It sends the signal `kill` starts with (SIGHUP to the
    /// shell, which hangs up its jobs; termination on Windows) without the
    /// grace sleep, `wait` or recorded outcome, and leaves the terminals
    /// listed. It waits for the state lock only a bounded moment, so a PTY
    /// write that does not progress under that lock cannot hold the exit.
    pub fn force_stop_all(&self) {
        let Some(mut sessions) = lock_within(&self.sessions, FORCED_STOP_LOCK_WAIT) else {
            tracing::warn!("terminals were not signalled at exit: their state stayed locked");
            return;
        };
        for process in sessions.values_mut() {
            process.generated_resume = None;
            if let Err(error) = process.child.clone_killer().kill() {
                tracing::warn!(
                    "Failed to signal terminal {}: {error}",
                    process.session.pty_id
                );
            }
        }
    }

    #[cfg(test)]
    fn list(&self) -> Result<Vec<TerminalSession>, AppError> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;

        Ok(sessions
            .values()
            .map(|process| process.session.clone())
            .collect())
    }

    pub fn prepare_paths(&self, pty_id: &str, paths: Vec<String>) -> Result<String, AppError> {
        let shell_kind = self.shell_kind(pty_id)?;
        prepare_terminal_paths(shell_kind, paths)
    }

    pub fn prepare_resource_paths(
        &self,
        pty_id: &str,
        resources: Vec<TerminalResourcePath>,
    ) -> Result<String, AppError> {
        let shell_kind = self.shell_kind(pty_id)?;
        let paths = resources
            .into_iter()
            .map(resolve_terminal_resource_path)
            .collect::<Result<Vec<_>, _>>()?;
        prepare_terminal_paths(shell_kind, paths)
    }

    fn shell_kind(&self, pty_id: &str) -> Result<TerminalShellKind, AppError> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;
        sessions
            .get(pty_id)
            .map(|process| process.shell_kind)
            .ok_or_else(|| AppError::General(format!("Terminal session not found: {pty_id}")))
    }

    #[allow(dead_code)]
    fn register_agent_surface(&self, surface: AgentTerminalSurface) -> Result<(), AppError> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;
        if !sessions.contains_key(&surface.pty_id) {
            return Err(AppError::General(format!(
                "Terminal session not found: {}",
                surface.pty_id
            )));
        }
        drop(sessions);

        self.agent_surfaces
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?
            .insert(surface.pty_id.clone(), surface);
        Ok(())
    }

    pub(crate) fn owns_session_surface(
        &self,
        pty_id: &str,
        session: &crate::agent_sessions::catalog::AgentSession,
    ) -> bool {
        let Some(runtime) = session.runtime.as_ref() else {
            return false;
        };
        self.agent_surfaces
            .lock()
            .unwrap()
            .get(pty_id)
            .is_some_and(|surface| {
                runtime.live == surface.live
                    && surface.source == session.source
                    && (session.is_addressed_by(&surface.agent_session_id)
                        || session.source_session_id == surface.source_session_id)
            })
    }

    pub fn list_agent_surfaces(&self) -> Result<Vec<AgentTerminalSurface>, AppError> {
        let surfaces = self
            .agent_surfaces
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;

        Ok(surfaces.values().cloned().collect())
    }

    /// The live PTYs with the running processes under their shells
    /// (DF-163 R2); the process table is read only when a PTY lives.
    pub fn live_pty_processes(&self) -> Result<Vec<LivePtyProcesses>, AppError> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;
        let shells = sessions
            .iter()
            .filter_map(|(pty_id, process)| {
                if process.private_sign_in {
                    return None;
                }
                Some((
                    pty_id.clone(),
                    process.session.cwd.clone(),
                    process.child.process_id()?,
                ))
            })
            .collect::<Vec<_>>();
        drop(sessions);
        let pids = shells.iter().map(|(_, _, pid)| *pid).collect::<Vec<_>>();
        let mut trees = process_tree::descendants(&pids);
        Ok(shells
            .into_iter()
            .map(|(pty_id, cwd, pid)| LivePtyProcesses {
                pty_id,
                cwd,
                processes: trees.remove(&pid).unwrap_or_default(),
            })
            .collect())
    }

    /// Moves each live PTY to the session its agent process runs now
    /// (DF-163 R3): the surface takes the session's keys and drops the
    /// approximate evidence read from the text of the session it leaves; its
    /// writer claim leaves the previous key and takes the new one. A PTY
    /// without a surface becomes the surface of that session, as a shell tab
    /// linked to its session does. A key another writer of Svode holds stays
    /// with it, and the surface moves all the same: the process already runs
    /// that session (R6). A finished agent command keeps its outcome, and a
    /// launch whose canonical session is not known yet moves by its launch id
    /// (R5).
    pub fn follow_current_sessions(&self, current: &[CurrentPtySession]) -> Result<(), AppError> {
        for current in current {
            // Held until the claim is taken: the reader of an exiting PTY
            // removes it here before it releases the writer.
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;
            let Some(process) = sessions.get_mut(&current.pty_id) else {
                continue;
            };
            {
                let mut surfaces = self
                    .agent_surfaces
                    .lock()
                    .map_err(|_| AppError::General("Terminal state lock poisoned".to_string()))?;
                match surfaces.get_mut(&current.pty_id) {
                    Some(surface) => {
                        if surface.finished_at.is_some()
                            || (surface.source == current.source
                                && surface.source_session_id == current.source_session_id)
                        {
                            continue;
                        }
                        process.generated_resume = None;
                        tracing::info!(
                            pty_id = current.pty_id,
                            from = surface.agent_session_id,
                            to = current.agent_session_id,
                            "managed terminal follows the session its agent process runs"
                        );
                        surface.agent_session_id = current.agent_session_id.clone();
                        surface.source = current.source.clone();
                        surface.source_session_id = current.source_session_id.clone();
                        surface.title = None;
                        surface.status_evidence = None;
                        surface.approximate_binding = current.approximate;
                    }
                    None => {
                        process.generated_resume = None;
                        surfaces.insert(
                            current.pty_id.clone(),
                            agent_surface_from_existing_session(
                                current.pty_id.clone(),
                                current.agent_session_id.clone(),
                                None,
                                current.source.clone(),
                                current.source_session_id.clone(),
                                process.mcp_project_path.clone(),
                                process.session.cwd.clone(),
                                now_rfc3339(),
                            ),
                        );
                    }
                }
            }
            if let Err(error) = self.hold_existing_session_writer(
                &current.pty_id,
                &current.source,
                &current.source_session_id,
            ) {
                tracing::warn!(
                    pty_id = current.pty_id,
                    agent_session_id = current.agent_session_id,
                    "managed terminal runs a session another writer holds: {error}"
                );
            }
            drop(sessions);
        }
        Ok(())
    }

    /// The surface stays with its exact outcome while the app runs
    /// (DF-169 R2); the writer goes with the process.
    fn finish_surface(
        &self,
        pty_id: &str,
        state: SessionState,
        exit_code: Option<i32>,
        reason: &str,
    ) {
        if let Ok(mut sessions) = self.sessions.lock()
            && let Some(process) = sessions.get_mut(pty_id)
        {
            process.generated_resume = None;
        }
        let observed_at = now_rfc3339();
        let outcome = AgentTerminalOutcomeEvidence {
            state,
            exit_code,
            reason: reason.to_string(),
            observed_at: observed_at.clone(),
        };
        let finished = self.agent_surfaces.lock().ok().and_then(|mut surfaces| {
            let surface = surfaces.get_mut(pty_id)?;
            surface.live = false;
            if surface.finished_at.is_some() {
                return None;
            }
            surface.finished_at = Some(observed_at.clone());
            surface.exit_code = exit_code;
            surface.failure_reason = Some(reason.to_string());
            surface.status_evidence = Some(outcome_status_evidence(
                state,
                reason.to_string(),
                observed_at.clone(),
            ));
            saved_outcome(surface, &outcome)
        });
        if let Some((project, saved)) = finished {
            persist_terminal_outcome(&project, &saved);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn insert_agent_surface_for_test(&self, surface: AgentTerminalSurface) {
        self.agent_surfaces
            .lock()
            .expect("agent surfaces lock")
            .insert(surface.pty_id.clone(), surface);
    }

    /// A live shell in a PTY as `terminal_spawn` starts it for a tab of the
    /// project at `cwd`, without the app-bound environment and output delivery.
    #[cfg(any(test, feature = "test-support"))]
    pub fn insert_shell_for_test(&self, pty_id: &str, cwd: &Path) {
        self.insert_program_for_test(pty_id, cwd, default_shell(), true);
    }

    /// The terminal `pty_id` running `shell` in a PTY, without the app-bound
    /// environment and output reader.
    #[cfg(any(test, feature = "test-support"))]
    fn insert_program_for_test(
        &self,
        pty_id: &str,
        cwd: &Path,
        shell: ShellCommand,
        drain_output: bool,
    ) {
        let size = pty_size(80, 24);
        let pair = native_pty_system().openpty(size).expect("open PTY");
        let reader = drain_output.then(|| pair.master.try_clone_reader().expect("PTY reader"));
        let child = pair
            .slave
            .spawn_command(shell_command(&shell, cwd))
            .expect("spawn shell");
        let writer = pair.master.take_writer().expect("PTY writer");
        let (read_ready, write_ready) = master_ready(&*pair.master).expect("PTY readiness");
        // A live shell may print a prompt or echo input. Drain its output so
        // the tty can finish exiting, without the production reader's
        // surface removal or outcome delivery. Raw backpressure fixtures
        // explicitly opt out so their assertions still exercise a full PTY.
        if let Some(mut reader) = reader {
            thread::spawn(move || {
                let mut buffer = [0_u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if !read_ready
                                .as_ref()
                                .is_some_and(|ready| ready.wait_readable().is_ok())
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }
        let input = TerminalInput::start(pty_id, writer, write_ready, self.agent_surfaces.clone())
            .expect("terminal writer");
        let process = TerminalProcess {
            session: TerminalSession {
                pty_id: pty_id.to_string(),
                cwd: system_path::user_facing_path(cwd),
                shell: shell.display(),
                cols: size.cols,
                rows: size.rows,
            },
            mcp_project_path: Some(system_path::user_facing_path(cwd)),
            managed_token: None,
            private_sign_in: false,
            shell_kind: shell.kind,
            child,
            master: Some(pair.master),
            input,
            _project_claim: None,
            _work: None,
            generated_resume: None,
        };
        self.sessions
            .lock()
            .expect("terminal sessions lock")
            .insert(pty_id.to_string(), process);
    }
}

fn deliver_output(
    host: &TerminalHost,
    agent_surfaces: &Arc<Mutex<HashMap<String, AgentTerminalSurface>>>,
    panels: &PanelRegistry,
    pty_id: &str,
    generic: bool,
    data: String,
) {
    if data.is_empty() {
        return;
    }
    update_agent_surface_output(agent_surfaces, pty_id, &data);
    if generic {
        if let Some(entry) = panels.lock().unwrap().get_mut(pty_id) {
            entry.output(data);
        }
    } else {
        (host.deliver)(TerminalEvent::Output(TerminalOutputEvent {
            pty_id: pty_id.to_owned(),
            data,
        }));
    }
}

fn spawn_reader_loop(
    host: TerminalHost,
    sessions: Arc<Mutex<HashMap<String, TerminalProcess>>>,
    agent_surfaces: Arc<Mutex<HashMap<String, AgentTerminalSurface>>>,
    writer_claims: WriterClaims,
    pty_id: String,
    mut reader: Box<dyn Read + Send>,
    ready: Option<PtyReady>,
    project_claim: Option<TerminalProjectHold>,
    panels: PanelRegistry,
    generic: bool,
) -> Result<(), AppError> {
    let thread_name = format!("terminal-reader-{pty_id}");
    thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let mut buffer = [0_u8; 8192];
            let mut decoder = OutputDecoder::default();

            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => {
                        deliver_output(
                            &host,
                            &agent_surfaces,
                            &panels,
                            &pty_id,
                            generic,
                            decoder.push(&buffer[..n]),
                        );
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        // A master that does not block has no output yet.
                        let e = match &ready {
                            Some(ready) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                match ready.wait_readable() {
                                    Ok(()) => continue,
                                    Err(e) => e,
                                }
                            }
                            _ => e,
                        };
                        let payload = TerminalErrorEvent {
                            pty_id: pty_id.clone(),
                            message: e.to_string(),
                        };
                        if generic {
                            if let Some(entry) = panels.lock().unwrap().get_mut(&pty_id) {
                                entry.error(payload.message);
                            }
                        } else {
                            (host.deliver)(TerminalEvent::Error(payload));
                        }
                        break;
                    }
                }
            }

            deliver_output(
                &host,
                &agent_surfaces,
                &panels,
                &pty_id,
                generic,
                decoder.finish(),
            );
            let private = sessions
                .lock()
                .unwrap()
                .get(&pty_id)
                .is_some_and(|process| process.private_sign_in);
            if private {
                local_sign_in::settle_private_sign_in(&sessions, &panels, &pty_id);
            } else {
                let process = sessions.lock().ok().and_then(|mut sessions| {
                    let process = sessions.remove(&pty_id);
                    if let Some(process) = &process {
                        if let Some(entry) = panels.lock().unwrap().get_mut(&pty_id) {
                            entry.ended = Some(process.session.clone());
                            entry.end();
                        }
                    }
                    process
                });
                if let Some(mut process) = process {
                    let _ = process.child.wait();
                }
            }

            finish_reader_surface(&agent_surfaces, &pty_id);
            release_writer(&writer_claims, &pty_id);
            (host.finished)(
                &pty_id,
                project_claim.map(TerminalProjectHold::into_turn_hold),
            );
            // Only the private sign-in compatibility consumer uses native events.
            if !generic {
                (host.deliver)(TerminalEvent::Exit(TerminalExitEvent {
                    pty_id: pty_id.clone(),
                }));
            }
        })
        .map(|_| ())
        .map_err(|e| AppError::General(format!("Failed to spawn terminal reader thread: {e}")))
}

/// Makes the master of a new terminal non-blocking where its reader and
/// writer must wait on it (Unix) and gives one waiter to each of them.
#[cfg(unix)]
fn master_ready(master: &dyn MasterPty) -> Result<(Option<PtyReady>, Option<PtyReady>), AppError> {
    Ok((Some(PtyReady::of(master)?), Some(PtyReady::of(master)?)))
}

/// The ConPTY pipes stay blocking: nothing to wait on.
#[cfg(not(unix))]
fn master_ready(_master: &dyn MasterPty) -> Result<(Option<PtyReady>, Option<PtyReady>), AppError> {
    Ok((None, None))
}

/// Takes `mutex` if it frees up within `wait`; a poisoned lock is taken too.
fn lock_within<T>(mutex: &Mutex<T>, wait: Duration) -> Option<MutexGuard<'_, T>> {
    let deadline = Instant::now() + wait;
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

fn session_not_found(pty_id: &str) -> AppError {
    AppError::General(format!("Terminal session not found: {pty_id}"))
}

/// Input reached the PTY of `pty_id`: an agent waiting for it goes on.
fn record_input(agent_surfaces: &Arc<Mutex<HashMap<String, AgentTerminalSurface>>>, pty_id: &str) {
    let Ok(mut surfaces) = agent_surfaces.lock() else {
        tracing::warn!("Failed to record terminal input: state lock poisoned");
        return;
    };
    if let Some(surface) = surfaces.get_mut(pty_id) {
        surface.last_input_at = Some(now_rfc3339());
        clear_waiting_status_after_input(surface);
    }
}

/// The terminal is gone, and with it the writer of its session.
fn release_writer(writer_claims: &WriterClaims, pty_id: &str) {
    if let Ok(mut claims) = writer_claims.lock() {
        claims.remove(pty_id);
    }
}

fn update_agent_surface_output(
    agent_surfaces: &Arc<Mutex<HashMap<String, AgentTerminalSurface>>>,
    pty_id: &str,
    data: &str,
) {
    let observed_at = now_rfc3339();
    let mut surfaces = match agent_surfaces.lock() {
        Ok(surfaces) => surfaces,
        Err(_) => {
            tracing::warn!("Failed to update agent terminal surface: state lock poisoned");
            return;
        }
    };
    let Some(surface) = surfaces.get_mut(pty_id) else {
        return;
    };

    surface.last_output_at = Some(observed_at.clone());
    if let Some(signal) = classify_agent_terminal_output(&surface.source, data) {
        surface.status_evidence = Some(AgentTerminalStatusEvidence {
            state: SessionState::RequiresAction {
                request: signal.request,
            },
            confidence: StatusConfidence::Approximate,
            reason: signal.reason.to_string(),
            observed_at,
        });
    }
}

fn finish_reader_surface(
    agent_surfaces: &Arc<Mutex<HashMap<String, AgentTerminalSurface>>>,
    pty_id: &str,
) {
    let observed_at = now_rfc3339();
    let outcome = agent_surfaces.lock().ok().and_then(|mut surfaces| {
        let surface = surfaces.get_mut(pty_id)?;
        surface.live = false;
        if surface.finished_at.is_some() {
            return None;
        }
        let reason =
            "managed terminal shell exited before terminal outcome was observed".to_string();
        surface.finished_at = Some(observed_at.clone());
        surface.failure_reason = Some(reason.clone());
        surface.status_evidence = Some(outcome_status_evidence(
            INTERRUPTED,
            reason.clone(),
            observed_at.clone(),
        ));
        let outcome = AgentTerminalOutcomeEvidence {
            state: INTERRUPTED,
            exit_code: None,
            reason,
            observed_at: observed_at.clone(),
        };
        saved_outcome(surface, &outcome)
    });
    if let Some((project, saved)) = outcome {
        persist_terminal_outcome(&project, &saved);
    }
}

fn persist_terminal_outcome(project: &Path, outcome: &SavedTerminalOutcome) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.block_on(save_terminal_outcome(project, outcome));
    } else if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        runtime.block_on(save_terminal_outcome(project, outcome));
    }
}

/// The outcome as the catalogue saves it in the project the terminal is
/// opened from; a terminal without a project keeps it in memory alone
/// (DF-164 R2).
fn saved_outcome(
    surface: &AgentTerminalSurface,
    outcome: &AgentTerminalOutcomeEvidence,
) -> Option<(PathBuf, SavedTerminalOutcome)> {
    let project = surface.mcp_project_path.as_deref()?;
    Some((
        PathBuf::from(project),
        SavedTerminalOutcome {
            agent_session_id: surface.agent_session_id.clone(),
            source: surface.source.clone(),
            source_session_id: surface.source_session_id.clone(),
            launch_id: None,
            state: outcome.state,
            exit_code: outcome.exit_code,
            reason: outcome.reason.clone(),
            observed_at: outcome.observed_at.clone(),
        },
    ))
}

/// The agent process ended without a turn result: stopped by the user, by the
/// application exit, or together with its shell.
const INTERRUPTED: SessionState = SessionState::Idle {
    stop_reason: Some(StopReason::Interrupted),
};

/// The process ended: Svode observed it, so the evidence is exact.
fn outcome_status_evidence(
    state: SessionState,
    reason: String,
    observed_at: String,
) -> AgentTerminalStatusEvidence {
    AgentTerminalStatusEvidence {
        state,
        confidence: StatusConfidence::Exact,
        reason,
        observed_at,
    }
}

fn clear_waiting_status_after_input(surface: &mut AgentTerminalSurface) {
    let should_clear = surface
        .status_evidence
        .as_ref()
        .is_some_and(|evidence| matches!(evidence.state, SessionState::RequiresAction { .. }));
    if should_clear {
        surface.status_evidence = None;
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn agent_surface_from_spawn(
    pty_id: String,
    shell_cwd: String,
    spawn: AgentTerminalSpawn,
    created_at: String,
) -> AgentTerminalSurface {
    let mut initial_agent_argv = vec![spawn.command.program.clone()];
    initial_agent_argv.extend(spawn.command.args.clone());

    AgentTerminalSurface {
        pty_id,
        agent_session_id: spawn.agent_session_id,
        mcp_project_path: spawn.mcp_project_path,
        title: spawn.title,
        source: spawn.source,
        source_session_id: spawn.source_session_id,
        live: true,
        initial_agent_argv,
        initial_agent_cwd: spawn.command.cwd,
        shell_cwd,
        created_at,
        last_output_at: None,
        last_input_at: None,
        finished_at: None,
        exit_code: None,
        failure_reason: None,
        status_evidence: None,
        approximate_binding: false,
    }
}

fn agent_surface_from_existing_session(
    pty_id: String,
    agent_session_id: String,
    title: Option<String>,
    source: AgentId,
    source_session_id: String,
    mcp_project_path: Option<String>,
    shell_cwd: String,
    created_at: String,
) -> AgentTerminalSurface {
    AgentTerminalSurface {
        pty_id,
        agent_session_id,
        mcp_project_path,
        title,
        initial_agent_argv: terminal_resume_argv(&source, &source_session_id, None)
            .unwrap_or_default(),
        source,
        source_session_id: source_session_id.clone(),
        live: true,
        initial_agent_cwd: None,
        shell_cwd,
        created_at,
        last_output_at: None,
        last_input_at: None,
        finished_at: None,
        exit_code: None,
        failure_reason: None,
        status_evidence: None,
        approximate_binding: false,
    }
}

fn agent_initial_shell_input(program: &str, args: &[String]) -> String {
    format!(
        "{}{}",
        quote_agent_shell_command(program, args),
        shell_submit_sequence()
    )
}

#[cfg(windows)]
fn shell_submit_sequence() -> &'static str {
    // ConPTY receives keyboard input rather than a redirected command stream.
    // PowerShell treats LF as a multiline line-feed, while CR is the Enter key.
    "\r"
}

#[cfg(not(windows))]
fn shell_submit_sequence() -> &'static str {
    "\n"
}

pub fn quote_agent_shell_command(program: &str, args: &[String]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(shell_quote_arg)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(not(windows))]
fn shell_quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    if arg.bytes().all(is_safe_unix_shell_byte) {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\"'\"'"))
}

#[cfg(not(windows))]
fn is_safe_unix_shell_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'a'..=b'z'
            | b'A'..=b'Z'
            | b'0'..=b'9'
            | b'_'
            | b'@'
            | b'%'
            | b'+'
            | b'='
            | b':'
            | b','
            | b'.'
            | b'/'
            | b'-'
    )
}

#[cfg(windows)]
fn shell_quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if arg.bytes().all(is_safe_windows_shell_byte) {
        return arg.to_string();
    }

    let mut quoted = String::from("\"");
    for ch in arg.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(windows)]
fn is_safe_windows_shell_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'a'..=b'z'
            | b'A'..=b'Z'
            | b'0'..=b'9'
            | b'_'
            | b'@'
            | b'%'
            | b'+'
            | b'='
            | b':'
            | b','
            | b'.'
            | b'/'
            | b'\\'
            | b'-'
    )
}

fn classify_agent_terminal_output(
    source: &AgentId,
    data: &str,
) -> Option<AgentTerminalStatusSignal> {
    let normalized = normalize_terminal_text(data);
    if normalized.trim().is_empty() {
        return None;
    }

    // Terminal heuristics exist only for the agents Svode starts in a
    // managed PTY.
    match source.builtin() {
        Some(AgentAdapterKind::Codex) => classify_codex_terminal_output(&normalized),
        Some(AgentAdapterKind::ClaudeCode) => classify_claude_terminal_output(&normalized),
        _ => None,
    }
}

fn classify_codex_terminal_output(text: &str) -> Option<AgentTerminalStatusSignal> {
    if text.contains("approval required")
        || text.contains("requires approval")
        || text.contains("approve command")
        || text.contains("allow this command")
        || (text.contains("do you want to allow")
            && (text.contains("command") || text.contains("operation")))
    {
        return Some(AgentTerminalStatusSignal {
            request: InteractionKind::Permission,
            reason: "codex approval prompt",
        });
    }

    if text.contains("waiting for user input")
        || text.contains("waiting on user input")
        || text.contains("please enter your response")
        || text.contains("please respond in the terminal")
    {
        return Some(AgentTerminalStatusSignal {
            request: InteractionKind::Question,
            reason: "codex user input prompt",
        });
    }

    None
}

fn classify_claude_terminal_output(text: &str) -> Option<AgentTerminalStatusSignal> {
    if text.contains("permission required")
        || text.contains("allow this tool")
        || text.contains("approve tool")
        || text.contains("do you want to proceed")
    {
        return Some(AgentTerminalStatusSignal {
            request: InteractionKind::Permission,
            reason: "claude approval prompt",
        });
    }

    if text.contains("waiting for your input")
        || text.contains("waiting on your input")
        || text.contains("please enter your response")
        || text.contains("please respond in the terminal")
    {
        return Some(AgentTerminalStatusSignal {
            request: InteractionKind::Question,
            reason: "claude user input prompt",
        });
    }

    None
}

fn normalize_terminal_text(data: &str) -> String {
    let mut out = String::new();
    let mut chars = data.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out.to_ascii_lowercase()
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.max(1),
        cols: cols.max(1),
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// The selected Space is exactly the registered ready Space, not an
/// arbitrary accessible directory or a similarly named project copy.
fn resolve_terminal_space(
    project: &Path,
    space_path: &str,
) -> Result<(PathBuf, Option<String>), AppError> {
    let space = Path::new(space_path).canonicalize()?;
    let space_id = if project == space {
        None
    } else {
        let (id, root) = svode_core::page::ready_child_space_for_directory(project, &space)
            .ok_or_else(|| AppError::PathNotAccessible(space_path.to_owned()))?;
        if root != space {
            return Err(AppError::PathNotAccessible(space_path.to_owned()));
        }
        Some(id)
    };
    let resolved = svode_core::page::resolve_space_target(project, space_id.as_deref())?;
    if resolved.space_path != space {
        return Err(AppError::PathNotAccessible(space_path.to_owned()));
    }
    Ok((space, space_id))
}

fn canonical_cwd(cwd: &str) -> Result<PathBuf, AppError> {
    let path = PathBuf::from(cwd);
    let canonical = path
        .canonicalize()
        .map_err(|_| AppError::PathNotAccessible(cwd.to_string()))?;

    if !canonical.is_dir() {
        return Err(AppError::PathNotAccessible(cwd.to_string()));
    }

    Ok(PathBuf::from(system_path::user_facing_path(&canonical)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ShellCommand {
    program: String,
    args: Vec<String>,
    kind: TerminalShellKind,
}

impl ShellCommand {
    fn display(&self) -> String {
        if self.args.is_empty() {
            self.program.clone()
        } else {
            format!("{} {}", self.program, self.args.join(" "))
        }
    }
}

/// The shell of a terminal in `cwd` with the app's environment, except the
/// Secret overrides, which a terminal Svode starts does not inherit.
fn shell_command(shell: &ShellCommand, cwd: &Path) -> CommandBuilder {
    let mut command = CommandBuilder::new(shell.program.clone());
    for arg in &shell.args {
        command.arg(arg);
    }
    command.cwd(cwd);
    for key in svode_core::variables::inherited_secret_environment() {
        command.env_remove(key);
    }
    command
}

#[cfg(windows)]
fn default_shell() -> ShellCommand {
    select_windows_shell(|candidate| {
        which::which(candidate)
            .ok()
            .map(|path| path.to_string_lossy().to_string())
    })
}

#[cfg(windows)]
fn select_windows_shell(mut resolve: impl FnMut(&str) -> Option<String>) -> ShellCommand {
    for candidate in ["pwsh", "powershell"] {
        if let Some(program) = resolve(candidate) {
            return ShellCommand {
                program,
                args: Vec::new(),
                kind: TerminalShellKind::PowerShell,
            };
        }
    }
    ShellCommand {
        program: "cmd.exe".to_string(),
        args: Vec::new(),
        kind: TerminalShellKind::Cmd,
    }
}

#[cfg(not(windows))]
fn default_shell() -> ShellCommand {
    ShellCommand {
        program: svode_agents::environment::login_shell(),
        args: vec!["-l".to_string()],
        kind: TerminalShellKind::Posix,
    }
}

fn prepare_terminal_paths(
    shell_kind: TerminalShellKind,
    paths: Vec<String>,
) -> Result<String, AppError> {
    if paths.is_empty() {
        return Err(AppError::General("No terminal paths supplied".to_string()));
    }

    paths
        .into_iter()
        .map(|path| {
            validate_terminal_path(&path)?;
            Ok(quote_terminal_path(shell_kind, &path))
        })
        .collect::<Result<Vec<_>, AppError>>()
        .map(|tokens| tokens.join(" "))
}

fn validate_terminal_path(path: &str) -> Result<(), AppError> {
    if path.is_empty() || path.chars().any(char::is_control) {
        return Err(AppError::General(
            "Terminal path contains unsupported characters".to_string(),
        ));
    }
    // A network share is not looked at: even its metadata reaches the server
    // (Stage 10 `08` security).
    let candidate = Path::new(path);
    if system_path::is_network_path(path) || !candidate.is_absolute() || !candidate.exists() {
        return Err(AppError::General(
            "Terminal path is not accessible".to_string(),
        ));
    }
    Ok(())
}

fn resolve_terminal_resource_path(resource: TerminalResourcePath) -> Result<String, AppError> {
    if resource.version != 1
        || !matches!(resource.kind.as_str(), "file" | "folder" | "collection")
        || resource.relative_path.is_empty()
        || resource.relative_path.chars().any(char::is_control)
    {
        return Err(AppError::General(
            "Invalid terminal resource payload".to_string(),
        ));
    }

    let relative = Path::new(&resource.relative_path);
    if relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(AppError::General(
            "Terminal resource escapes its scope".to_string(),
        ));
    }

    let project = Path::new(&resource.project_path)
        .canonicalize()
        .map_err(|_| {
            AppError::General("Terminal resource project is not accessible".to_string())
        })?;
    let space = Path::new(&resource.space_path)
        .canonicalize()
        .map_err(|_| AppError::General("Terminal resource scope is not accessible".to_string()))?;
    if !space.starts_with(&project) {
        return Err(AppError::General(
            "Terminal resource escapes its project".to_string(),
        ));
    }

    let resolved = space
        .join(relative)
        .canonicalize()
        .map_err(|_| AppError::General("Terminal resource is not accessible".to_string()))?;
    if !resolved.starts_with(&space) {
        return Err(AppError::General(
            "Terminal resource escapes its scope".to_string(),
        ));
    }

    Ok(system_path::user_facing_path(&resolved))
}

fn quote_terminal_path(shell_kind: TerminalShellKind, path: &str) -> String {
    match shell_kind {
        TerminalShellKind::Posix => format!("'{}'", path.replace('\'', "'\"'\"'")),
        TerminalShellKind::PowerShell => format!("'{}'", path.replace('\'', "''")),
        TerminalShellKind::Cmd => quote_cmd_terminal_path(path),
    }
}

fn quote_cmd_terminal_path(path: &str) -> String {
    let mut quoted = String::with_capacity(path.len());
    for ch in path.chars() {
        if matches!(
            ch,
            ' ' | '\t' | '&' | '<' | '>' | '|' | '(' | ')' | '^' | '!' | '%' | '\''
        ) {
            quoted.push('^');
        }
        quoted.push(ch);
    }
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R9 of DF-367: the shell of a terminal, and so an agent started in
    /// it, gets no `SVODE_SECRET_*` of the app; other variables stay.
    #[test]
    fn a_terminal_shell_does_not_inherit_secret_overrides() {
        const CHILD: &str = "SVODE_TERMINAL_SECRET_ENV_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let command = shell_command(&default_shell(), Path::new("/"));
            assert_eq!(command.get_env("SVODE_SECRET_LEAK"), None);
            assert_eq!(
                command.get_env("SVODE_VISIBLE"),
                Some(std::ffi::OsStr::new("visible"))
            );
            assert!(
                command
                    .iter_full_env_as_str()
                    .all(|(key, _)| !key.starts_with("SVODE_SECRET_"))
            );
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "terminal::tests::a_terminal_shell_does_not_inherit_secret_overrides",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("SVODE_SECRET_LEAK", "leak")
            .env("SVODE_VISIBLE", "visible")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("1 passed;"), "{stdout}");
    }

    fn test_surface() -> AgentTerminalSurface {
        AgentTerminalSurface {
            pty_id: "pty-agent".to_string(),
            agent_session_id: "codex:session".to_string(),
            mcp_project_path: None,
            title: Some("Test session".to_string()),
            source: AgentAdapterKind::Codex.id(),
            source_session_id: "session".to_string(),
            live: true,
            initial_agent_argv: vec![
                "codex".to_string(),
                "resume".to_string(),
                "session".to_string(),
            ],
            initial_agent_cwd: Some("/tmp/project".to_string()),
            shell_cwd: "/tmp/project".to_string(),
            created_at: "2026-07-04T10:00:00Z".to_string(),
            last_output_at: None,
            last_input_at: None,
            finished_at: None,
            exit_code: None,
            failure_reason: None,
            status_evidence: None,
            approximate_binding: false,
        }
    }

    fn test_spawn() -> AgentTerminalSpawn {
        AgentTerminalSpawn {
            agent_session_id: "codex:session".to_string(),
            title: Some("Test session".to_string()),
            source: AgentAdapterKind::Codex.id(),
            source_session_id: "session".to_string(),
            resume_session_id: "session".to_string(),
            command: AgentSessionResumeCommand {
                display: "codex resume session".to_string(),
                program: "/usr/local/bin/codex".to_string(),
                args: vec!["resume".to_string(), "session".to_string()],
                cwd: Some("/tmp/project".to_string()),
            },
            cwd: "/tmp/project".to_string(),
            mcp_project_path: Some("/tmp/project".to_string()),
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_shell_prefers_powershell_core() {
        let shell = select_windows_shell(|candidate| {
            (candidate == "pwsh").then(|| "C:\\Program Files\\PowerShell\\pwsh.exe".to_string())
        });

        assert_eq!(
            shell,
            ShellCommand {
                program: "C:\\Program Files\\PowerShell\\pwsh.exe".to_string(),
                args: Vec::new(),
                kind: TerminalShellKind::PowerShell,
            }
        );
    }

    #[test]
    fn terminal_paths_are_quoted_for_each_shell() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("кириллица & it's 100%.md");
        std::fs::write(&path, "test").expect("write path");
        let display = system_path::user_facing_path(&path);

        assert_eq!(
            prepare_terminal_paths(TerminalShellKind::Posix, vec![display.clone()])
                .expect("posix path"),
            format!("'{}'", display.replace('\'', "'\"'\"'"))
        );
        assert_eq!(
            prepare_terminal_paths(TerminalShellKind::PowerShell, vec![display.clone()])
                .expect("powershell path"),
            format!("'{}'", display.replace('\'', "''"))
        );
        assert_eq!(
            prepare_terminal_paths(TerminalShellKind::Cmd, vec![display.clone()])
                .expect("cmd path"),
            display
                .chars()
                .flat_map(|ch| {
                    if matches!(
                        ch,
                        ' ' | '\t' | '&' | '<' | '>' | '|' | '(' | ')' | '^' | '!' | '%' | '\''
                    ) {
                        vec!['^', ch]
                    } else {
                        vec![ch]
                    }
                })
                .collect::<String>()
        );
    }

    #[test]
    fn terminal_paths_keep_multiple_paths_as_separate_tokens() {
        let temp = tempfile::tempdir().expect("temp dir");
        let first = temp.path().join("first file.md");
        let second = temp.path().join("second.md");
        std::fs::write(&first, "one").expect("write first");
        std::fs::write(&second, "two").expect("write second");

        let prepared = prepare_terminal_paths(
            TerminalShellKind::Posix,
            vec![
                system_path::user_facing_path(&first),
                system_path::user_facing_path(&second),
            ],
        )
        .expect("multiple paths");

        assert!(prepared.contains("' '"));
        assert!(!prepared.contains('\n'));
        assert!(!prepared.contains('\r'));
    }

    #[test]
    fn terminal_paths_reject_control_characters() {
        let error = prepare_terminal_paths(
            TerminalShellKind::Posix,
            vec![format!("{}\nunsafe", std::env::temp_dir().display())],
        )
        .expect_err("control character should fail");

        assert!(error.to_string().contains("unsupported characters"));
    }

    #[test]
    fn terminal_paths_reject_a_network_share_unread() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, "notes").unwrap();
        let mut paths = vec![
            r"\\server\share\a.md".to_string(),
            "//server/share/a.md".to_string(),
        ];
        // On Unix the same file through two separators.
        if cfg!(unix) {
            paths.push(format!("/{}", file.display()));
        }
        for path in paths {
            assert!(
                prepare_terminal_paths(TerminalShellKind::Posix, vec![path.clone()]).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn terminal_resource_path_resolves_inside_scope() {
        let project = tempfile::tempdir().expect("project");
        let space = project.path().join("space");
        std::fs::create_dir(&space).expect("create space");
        let document = space.join("docs").join("note.md");
        std::fs::create_dir(space.join("docs")).expect("create docs");
        std::fs::write(&document, "note").expect("write document");

        let resolved = resolve_terminal_resource_path(TerminalResourcePath {
            version: 1,
            kind: "file".to_string(),
            project_path: system_path::user_facing_path(project.path()),
            space_path: system_path::user_facing_path(&space),
            relative_path: "docs/note.md".to_string(),
        })
        .expect("resource path");

        assert_eq!(
            resolved,
            system_path::user_facing_path(&document.canonicalize().expect("canonical document"))
        );
    }

    #[test]
    fn terminal_resource_path_rejects_scope_traversal() {
        let project = tempfile::tempdir().expect("project");
        let space = project.path().join("space");
        std::fs::create_dir(&space).expect("create space");
        std::fs::write(project.path().join("outside.md"), "outside").expect("write outside");

        let error = resolve_terminal_resource_path(TerminalResourcePath {
            version: 1,
            kind: "file".to_string(),
            project_path: system_path::user_facing_path(project.path()),
            space_path: system_path::user_facing_path(&space),
            relative_path: "../outside.md".to_string(),
        })
        .expect_err("traversal should fail");

        assert!(error.to_string().contains("escapes its scope"));
    }

    #[cfg(unix)]
    #[test]
    fn terminal_resource_path_rejects_symlink_traversal() {
        use std::os::unix::fs::symlink;

        let project = tempfile::tempdir().expect("project");
        let space = project.path().join("space");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::create_dir(&space).expect("create space");
        std::fs::write(outside.path().join("secret.md"), "secret").expect("write outside");
        symlink(outside.path(), space.join("escape")).expect("create symlink");

        let error = resolve_terminal_resource_path(TerminalResourcePath {
            version: 1,
            kind: "file".to_string(),
            project_path: system_path::user_facing_path(project.path()),
            space_path: system_path::user_facing_path(&space),
            relative_path: "escape/secret.md".to_string(),
        })
        .expect_err("symlink traversal should fail");

        assert!(error.to_string().contains("escapes its scope"));
    }

    #[test]
    fn terminal_prepare_paths_rejects_unknown_or_exited_session() {
        let manager = TerminalManager::new(WriterRegistry::default());
        let error = manager
            .prepare_paths(
                "missing-pty",
                vec![std::env::temp_dir().display().to_string()],
            )
            .expect_err("unknown session should fail");

        assert!(error.to_string().contains("Terminal session not found"));
    }

    #[test]
    fn terminal_agent_classifier_detects_codex_approval_prompt() {
        let signal = classify_agent_terminal_output(
            &AgentAdapterKind::Codex.id(),
            "\u{1b}[33mApproval required: approve command?\u{1b}[0m",
        )
        .expect("approval signal");

        assert_eq!(signal.request, InteractionKind::Permission);
    }

    #[test]
    fn terminal_agent_classifier_detects_claude_user_input_prompt() {
        let signal = classify_agent_terminal_output(
            &AgentAdapterKind::ClaudeCode.id(),
            "Claude is waiting for your input. Please enter your response.",
        )
        .expect("input signal");

        assert_eq!(signal.request, InteractionKind::Question);
    }

    #[test]
    fn terminal_agent_classifier_ignores_weak_waiting_hints() {
        assert!(
            classify_agent_terminal_output(
                &AgentAdapterKind::Codex.id(),
                "The task may require approval later, continuing for now.",
            )
            .is_none()
        );
        assert!(
            classify_agent_terminal_output(
                &AgentAdapterKind::ClaudeCode.id(),
                "Waiting can happen when a tool asks permission.",
            )
            .is_none()
        );
    }

    fn codex_key(session_id: &str) -> svode_agents::identity::SessionKey {
        native_writer_key(&AgentAdapterKind::Codex.id(), session_id)
    }

    #[test]
    fn a_linked_agent_terminal_holds_its_session_writer_until_it_is_killed() {
        let writers = WriterRegistry::default();
        let manager = TerminalManager::new(writers.clone());
        manager
            .hold_existing_session_writer("pty-a", &AgentAdapterKind::Codex.id(), "s1")
            .expect("first terminal");
        // Linking the same terminal again keeps its claim.
        manager
            .hold_existing_session_writer("pty-a", &AgentAdapterKind::Codex.id(), "s1")
            .expect("same terminal");
        assert_eq!(writers.writer(&codex_key("s1")), Some(Writer::Pty));
        assert!(
            manager
                .hold_existing_session_writer("pty-b", &AgentAdapterKind::Codex.id(), "s1")
                .is_err()
        );
        assert_eq!(
            writers
                .claim(
                    &codex_key("s1"),
                    Writer::Acp,
                    ExternalLiveness::Free,
                    UnknownLiveness::NotConfirmed
                )
                .err(),
            Some(svode_agents::writer::WriterRefusal::WriterActive {
                writer: Writer::Pty
            })
        );

        manager.kill("pty-a").expect("kill");
        assert_eq!(writers.writer(&codex_key("s1")), None);
        manager
            .hold_existing_session_writer("pty-b", &AgentAdapterKind::Codex.id(), "s1")
            .expect("the slot is free again");
    }

    #[test]
    fn a_new_session_terminal_registered_to_its_session_writes_it_and_keeps_its_outcome() {
        let cwd = tempfile::tempdir().expect("terminal cwd");
        let writers = WriterRegistry::default();
        let manager = TerminalManager::new(writers.clone());
        manager.insert_shell_for_test("pty-new", cwd.path());

        manager
            .register_existing_agent_session(
                "pty-new".to_string(),
                "codex:s1".to_string(),
                Some("Started in the terminal".to_string()),
                AgentAdapterKind::Codex.id(),
                "s1".to_string(),
                None,
                Some("2026-10-18T10:00:00Z".to_string()),
            )
            .expect("the terminal becomes the surface of its session");

        let surface = manager.list_agent_surfaces().unwrap().pop().unwrap();
        assert_eq!(surface.pty_id, "pty-new");
        assert_eq!(surface.agent_session_id, "codex:s1");
        assert!(surface.live);
        assert_eq!(writers.writer(&codex_key("s1")), Some(Writer::Pty));
        // Continuing the session in the chat is refused while the PTY lives.
        assert_eq!(
            writers
                .claim(
                    &codex_key("s1"),
                    Writer::Acp,
                    ExternalLiveness::Free,
                    UnknownLiveness::NotConfirmed
                )
                .err(),
            Some(svode_agents::writer::WriterRefusal::WriterActive {
                writer: Writer::Pty
            })
        );

        manager.kill("pty-new").unwrap();

        let retained = manager.list_agent_surfaces().unwrap().pop().unwrap();
        assert!(!retained.live);
        let evidence = retained.status_evidence.expect("terminal outcome");
        assert_eq!(evidence.state, INTERRUPTED);
        assert_eq!(evidence.confidence, StatusConfidence::Exact);
        assert_eq!(writers.writer(&codex_key("s1")), None);
    }

    fn claude_key(session_id: &str) -> svode_agents::identity::SessionKey {
        native_writer_key(&AgentAdapterKind::ClaudeCode.id(), session_id)
    }

    fn claude_now(pty_id: &str, session_id: &str) -> CurrentPtySession {
        CurrentPtySession {
            pty_id: pty_id.to_string(),
            agent_session_id: format!("claude-code:{session_id}"),
            source: AgentAdapterKind::ClaudeCode.id(),
            source_session_id: session_id.to_string(),
            approximate: false,
        }
    }

    fn acp_claim(
        writers: &WriterRegistry,
        session_id: &str,
    ) -> Result<WriterClaim, svode_agents::writer::WriterRefusal> {
        writers.claim(
            &claude_key(session_id),
            Writer::Acp,
            ExternalLiveness::Free,
            UnknownLiveness::NotConfirmed,
        )
    }

    fn surface_of(manager: &TerminalManager, pty_id: &str) -> AgentTerminalSurface {
        manager
            .list_agent_surfaces()
            .unwrap()
            .into_iter()
            .find(|surface| surface.pty_id == pty_id)
            .expect("surface")
    }

    fn register_claude(manager: &TerminalManager, pty_id: &str, session_id: &str) {
        manager
            .register_existing_agent_session(
                pty_id.to_string(),
                format!("claude-code:{session_id}"),
                Some(format!("Session {session_id}")),
                AgentAdapterKind::ClaudeCode.id(),
                session_id.to_string(),
                None,
                None,
            )
            .expect("register the terminal");
    }

    #[test]
    fn a_terminal_moves_with_its_writer_and_outcome_to_the_session_its_process_runs_now() {
        let cwd = tempfile::tempdir().expect("terminal cwd");
        let writers = WriterRegistry::default();
        let manager = TerminalManager::new(writers.clone());
        manager.insert_shell_for_test("pty-a", cwd.path());
        register_claude(&manager, "pty-a", "s1");
        manager
            .agent_surfaces
            .lock()
            .unwrap()
            .get_mut("pty-a")
            .unwrap()
            .status_evidence = Some(AgentTerminalStatusEvidence {
            state: SessionState::RequiresAction {
                request: InteractionKind::Permission,
            },
            confidence: StatusConfidence::Approximate,
            reason: "approval prompt of the session it leaves".to_string(),
            observed_at: now_rfc3339(),
        });

        manager
            .follow_current_sessions(&[claude_now("pty-a", "s2")])
            .unwrap();
        // The next boundary finds the same session: nothing moves.
        manager
            .follow_current_sessions(&[claude_now("pty-a", "s2")])
            .unwrap();

        let moved = surface_of(&manager, "pty-a");
        assert_eq!(moved.agent_session_id, "claude-code:s2");
        assert_eq!(moved.source_session_id, "s2");
        assert!(moved.live);
        assert!(moved.title.is_none());
        assert!(moved.status_evidence.is_none(), "evidence of s1 is dropped");
        assert_eq!(writers.writer(&claude_key("s2")), Some(Writer::Pty));
        assert_eq!(writers.writer(&claude_key("s1")), None);
        assert_eq!(
            acp_claim(&writers, "s2").err(),
            Some(svode_agents::writer::WriterRefusal::WriterActive {
                writer: Writer::Pty
            }),
            "continuing the new session in the chat is refused while the PTY lives"
        );
        drop(acp_claim(&writers, "s1").expect("the previous session continues"));

        manager.kill("pty-a").unwrap();
        let closed = surface_of(&manager, "pty-a");
        assert_eq!(closed.agent_session_id, "claude-code:s2");
        assert_eq!(
            closed.status_evidence.expect("terminal outcome").state,
            INTERRUPTED
        );
        assert_eq!(writers.writer(&claude_key("s2")), None);
    }

    #[test]
    fn a_terminal_moves_to_a_session_the_chat_writes_and_leaves_the_key_to_it() {
        let cwd = tempfile::tempdir().expect("terminal cwd");
        let writers = WriterRegistry::default();
        let manager = TerminalManager::new(writers.clone());
        manager.insert_shell_for_test("pty-a", cwd.path());
        register_claude(&manager, "pty-a", "s1");
        let chat = acp_claim(&writers, "s2").expect("the chat writes s2");

        manager
            .follow_current_sessions(&[claude_now("pty-a", "s2")])
            .unwrap();

        assert_eq!(
            surface_of(&manager, "pty-a").agent_session_id,
            "claude-code:s2"
        );
        assert_eq!(writers.writer(&claude_key("s2")), Some(Writer::Acp));
        assert_eq!(writers.writer(&claude_key("s1")), None, "s1 is released");
        drop(chat);
        assert_eq!(writers.writer(&claude_key("s2")), None);
        manager.kill("pty-a").unwrap();
    }

    #[test]
    fn a_plain_terminal_becomes_the_surface_of_the_session_its_process_runs() {
        let cwd = tempfile::tempdir().expect("terminal cwd");
        let writers = WriterRegistry::default();
        let manager = TerminalManager::new(writers.clone());
        manager.insert_shell_for_test("pty-tab", cwd.path());

        manager
            .follow_current_sessions(&[claude_now("pty-tab", "s1"), claude_now("pty-gone", "s9")])
            .unwrap();

        let surfaces = manager.list_agent_surfaces().unwrap();
        assert_eq!(surfaces.len(), 1, "a PTY that no longer lives gets none");
        let surface = &surfaces[0];
        assert_eq!(surface.agent_session_id, "claude-code:s1");
        assert!(surface.live);
        assert_eq!(writers.writer(&claude_key("s1")), Some(Writer::Pty));
        assert_eq!(writers.writer(&claude_key("s9")), None);
        manager.kill("pty-tab").unwrap();
    }

    #[test]
    fn the_processes_of_a_live_terminal_start_with_its_shell() {
        let cwd = tempfile::tempdir().expect("terminal cwd");
        let manager = TerminalManager::new(WriterRegistry::default());
        manager.insert_shell_for_test("pty-a", cwd.path());
        let shell = manager
            .sessions
            .lock()
            .unwrap()
            .get("pty-a")
            .and_then(|process| process.child.process_id())
            .expect("shell pid");

        let ptys = manager.live_pty_processes().unwrap();
        manager.kill("pty-a").unwrap();

        assert_eq!(ptys.len(), 1);
        assert_eq!(ptys[0].pty_id, "pty-a");
        let first = ptys[0].processes.first().expect("the shell runs");
        assert_eq!((first.pid, first.depth), (shell, 0));
        assert!(manager.live_pty_processes().unwrap().is_empty());
    }

    #[test]
    fn a_session_continued_over_acp_is_not_linked_to_a_terminal() {
        let writers = WriterRegistry::default();
        let manager = TerminalManager::new(writers.clone());
        let _acp = writers
            .claim(
                &codex_key("s1"),
                Writer::Acp,
                ExternalLiveness::Free,
                UnknownLiveness::NotConfirmed,
            )
            .unwrap();
        let error = manager
            .hold_existing_session_writer("pty-a", &AgentAdapterKind::Codex.id(), "s1")
            .expect_err("ACP writes the session");
        assert_eq!(error.kind(), "agent_runtime");
    }

    #[test]
    fn terminal_agent_surfaces_do_not_change_generic_terminal_list() {
        let manager = TerminalManager::new(WriterRegistry::default());
        manager.insert_agent_surface_for_test(test_surface());

        assert!(manager.list().expect("list terminals").is_empty());
        assert_eq!(
            manager
                .list_agent_surfaces()
                .expect("list agent surfaces")
                .len(),
            1
        );
    }

    #[test]
    fn terminal_agent_input_clears_waiting_status_evidence() {
        let mut surface = test_surface();
        surface.status_evidence = Some(AgentTerminalStatusEvidence {
            state: SessionState::RequiresAction {
                request: InteractionKind::Question,
            },
            confidence: StatusConfidence::Approximate,
            reason: "input prompt".to_string(),
            observed_at: "2026-07-04T10:01:00Z".to_string(),
        });

        clear_waiting_status_after_input(&mut surface);

        assert!(surface.status_evidence.is_none());
    }

    #[test]
    fn terminal_agent_exit_maps_any_non_zero_code_to_error() {
        for exit_code in [1, 130, 143] {
            let (state, reason) = agent_exit_outcome(exit_code);

            assert_eq!(
                state,
                SessionState::Idle {
                    stop_reason: Some(StopReason::Error)
                }
            );
            assert!(reason.contains(&exit_code.to_string()));
        }
        assert_eq!(
            agent_exit_outcome(0).0,
            SessionState::Idle { stop_reason: None }
        );
    }

    /// Whether the shell of `pty_id` exits within a few seconds; the
    /// terminal stays listed, so nothing else reaps it meanwhile.
    fn shell_exits(manager: &TerminalManager, pty_id: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let exited = manager
                .sessions
                .lock()
                .unwrap()
                .get_mut(pty_id)
                .expect("the terminal stays listed")
                .child
                .try_wait()
                .expect("try_wait")
                .is_some();
            if exited {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn a_forced_stop_signals_every_terminal_and_then_its_shell_exits() {
        let cwd = tempfile::tempdir().expect("terminal cwd");
        let manager = TerminalManager::new(WriterRegistry::default());
        manager.insert_shell_for_test("pty-a", cwd.path());
        manager.insert_shell_for_test("pty-b", cwd.path());

        manager.force_stop_all();

        assert!(shell_exits(&manager, "pty-a"));
        assert!(shell_exits(&manager, "pty-b"));
    }

    #[test]
    fn a_forced_stop_returns_while_a_stuck_write_holds_the_terminal_state() {
        let manager = TerminalManager::new(WriterRegistry::default());
        let held = manager.sessions.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = thread::spawn(move || {
            let _sessions = held.lock().unwrap();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let stopping = manager.clone();
        thread::spawn(move || {
            stopping.force_stop_all();
            let _ = done_tx.send(());
        });

        let returned = done_rx.recv_timeout(Duration::from_secs(5));

        release_tx.send(()).unwrap();
        holder.join().unwrap();
        returned.expect("the forced stop returns instead of waiting for the lock");
    }

    /// Runs `body` on its own thread and fails if it does not return within
    /// `limit`, so a call that waits for a PTY fails the test, not hangs it.
    fn within<T: Send + 'static>(limit: Duration, body: impl FnOnce() -> T + Send + 'static) -> T {
        let (done, result) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(body());
        });
        result
            .recv_timeout(limit)
            .expect("the call returns instead of waiting for the PTY")
    }

    /// The terminal `pty_id` running `script` under `sh` with its PTY in raw
    /// mode without echo, once the script has started (`ready` exists).
    #[cfg(unix)]
    fn insert_raw_script(manager: &TerminalManager, pty_id: &str, cwd: &Path, script: &str) {
        let ready = cwd.join(format!("{pty_id}.ready"));
        manager.insert_program_for_test(
            pty_id,
            cwd,
            ShellCommand {
                program: "/bin/sh".to_string(),
                args: vec![
                    "-c".to_string(),
                    format!("stty raw -echo && touch '{}' && {script}", ready.display()),
                ],
                kind: TerminalShellKind::Posix,
            },
            false,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "the script of {pty_id} starts");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_write_a_program_does_not_read_holds_no_caller_and_no_other_terminal_command() {
        // DF-365 acceptance 3(a): the write waits only in the terminal's
        // writer; the old write under the `sessions` lock fails here by time.
        let cwd = tempfile::tempdir().expect("terminal cwd");
        let manager = TerminalManager::new(WriterRegistry::default());
        // Programs that print nothing: no reader drains these PTYs, and a
        // process whose output stays undrained cannot finish exiting.
        insert_raw_script(&manager, "pty-stuck", cwd.path(), "exec sleep 600");
        insert_raw_script(&manager, "pty-other", cwd.path(), "exec sleep 600");

        within(Duration::from_secs(10), move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime");
            runtime.block_on(async move {
                let write = tokio::spawn(
                    manager
                        .write_queued("pty-stuck", "x".repeat(1 << 20))
                        .expect("the write is queued"),
                );
                // Another task of the only runtime thread goes on meanwhile.
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(!write.is_finished(), "the PTY takes no more input");

                for pty_id in ["pty-stuck", "pty-other"] {
                    manager.resize(pty_id, 100, 40).expect("resize");
                }
                assert_eq!(manager.list().expect("list").len(), 2);
                manager.kill("pty-other").expect("kill the other terminal");
                manager
                    .kill("pty-stuck")
                    .expect("kill the terminal of the write");
                assert!(manager.list().expect("list").is_empty());
                // Its call still gets its result: the stop ends the write.
                let written = tokio::time::timeout(Duration::from_secs(5), write)
                    .await
                    .expect("the stop ends the write")
                    .expect("write task");
                assert!(written.is_err(), "the write into the stopped PTY fails");
            })
        });
    }

    #[cfg(unix)]
    #[test]
    fn writes_queued_without_waiting_reach_the_program_in_call_order() {
        let cwd = tempfile::tempdir().expect("terminal cwd");
        let out = cwd.path().join("out");
        let manager = TerminalManager::new(WriterRegistry::default());
        insert_raw_script(
            &manager,
            "pty-cat",
            cwd.path(),
            &format!("exec cat > '{}'", out.display()),
        );
        let expected = (0..500).map(|n| format!("{n:04}\n")).collect::<String>();

        let writes = (0..500)
            .map(|n| {
                manager
                    .write_queued("pty-cat", format!("{n:04}\n"))
                    .expect("the write is queued")
            })
            .collect::<Vec<_>>();
        let results = within(Duration::from_secs(10), move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("current-thread runtime")
                .block_on(async move {
                    let mut results = Vec::new();
                    for write in writes {
                        results.push(write.await);
                    }
                    results
                })
        });
        assert!(
            results.iter().all(Result::is_ok),
            "every write gets its result"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut received = String::new();
        while Instant::now() < deadline {
            received = std::fs::read_to_string(&out).unwrap_or_default();
            if received.len() >= expected.len() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(received, expected);
        manager.kill("pty-cat").expect("kill");
    }

    #[cfg(unix)]
    #[test]
    fn a_write_to_a_closed_terminal_returns_its_error() {
        let cwd = tempfile::tempdir().expect("terminal cwd");
        let manager = TerminalManager::new(WriterRegistry::default());
        insert_raw_script(&manager, "pty-closed", cwd.path(), "exec cat > /dev/null");
        manager
            .write("pty-closed", "true\n")
            .expect("a live terminal takes input");
        manager.kill("pty-closed").expect("kill");

        let not_found = "Terminal session not found: pty-closed";
        let error = manager.write("pty-closed", "x").expect_err("closed");
        assert!(error.to_string().contains(not_found), "{error}");
        let error = manager
            .write_queued("pty-closed", "x".to_string())
            .err()
            .expect("closed");
        assert!(error.to_string().contains(not_found), "{error}");
    }

    #[test]
    fn writes_still_queued_when_the_terminal_closes_fail_as_for_a_closed_terminal() {
        let manager = TerminalManager::new(WriterRegistry::default());
        let (started, start) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let writer = HeldWriter {
            started,
            released: Some(released),
        };
        let input = TerminalInput::start(
            "pty-held",
            Box::new(writer),
            None,
            manager.agent_surfaces.clone(),
        )
        .expect("terminal writer");
        let (done, results) = std::sync::mpsc::channel();
        for data in ["first", "second"] {
            let done = done.clone();
            input
                .send(
                    "pty-held",
                    data.to_string(),
                    None,
                    Box::new(move |result| {
                        let _ = done.send(result);
                    }),
                )
                .expect("queued");
        }
        start.recv().expect("the first write starts");

        drop(input);
        release.send(()).expect("release the first write");

        assert!(results.recv().expect("first result").is_ok());
        let error = results.recv().expect("second result").expect_err("closed");
        assert!(
            error
                .to_string()
                .contains("Terminal session not found: pty-held")
        );
    }

    /// A PTY writer whose first write waits for the test.
    struct HeldWriter {
        started: std::sync::mpsc::Sender<()>,
        released: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl Write for HeldWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if let Some(released) = self.released.take() {
                let _ = self.started.send(());
                let _ = released.recv();
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn killing_a_managed_agent_terminal_interrupts_its_session() {
        let manager = TerminalManager::new(WriterRegistry::default());
        manager.insert_agent_surface_for_test(test_surface());

        manager.kill("pty-agent").unwrap();

        let evidence = manager
            .list_agent_surfaces()
            .unwrap()
            .pop()
            .unwrap()
            .status_evidence
            .unwrap();
        assert_eq!(evidence.state, INTERRUPTED);
        assert_eq!(evidence.confidence, StatusConfidence::Exact);
    }

    #[test]
    fn killing_a_session_terminal_keeps_its_interrupted_outcome_and_frees_its_writer() {
        for source in [
            AgentAdapterKind::ClaudeCode.id(),
            AgentAdapterKind::Codex.id(),
        ] {
            let writers = WriterRegistry::default();
            let manager = TerminalManager::new(writers.clone());
            let mut surface = test_surface();
            surface.source = source.clone();
            manager.insert_agent_surface_for_test(surface);
            manager
                .hold_existing_session_writer("pty-agent", &source, "session")
                .expect("the terminal writes the session");

            manager.kill("pty-agent").unwrap();

            let retained = manager
                .list_agent_surfaces()
                .unwrap()
                .pop()
                .expect("the surface of a session outside Routines stays");
            assert!(!retained.live);
            let evidence = retained.status_evidence.expect("terminal outcome");
            assert_eq!(evidence.state, INTERRUPTED);
            assert_eq!(evidence.confidence, StatusConfidence::Exact);
            assert_eq!(writers.writer(&native_writer_key(&source, "session")), None);
        }
    }

    #[test]
    fn a_session_shell_that_exits_or_stops_with_the_app_keeps_its_outcome() {
        let manager = TerminalManager::new(WriterRegistry::default());
        manager.insert_agent_surface_for_test(test_surface());
        let mut stopped = test_surface();
        stopped.pty_id = "pty-stopped".to_string();
        manager.insert_agent_surface_for_test(stopped);

        finish_reader_surface(&manager.agent_surfaces, "pty-agent");
        manager.kill_all();

        let surfaces = manager.list_agent_surfaces().unwrap();
        assert_eq!(surfaces.len(), 2);
        for surface in surfaces {
            assert!(!surface.live);
            let evidence = surface.status_evidence.expect("terminal outcome");
            assert_eq!(evidence.state, INTERRUPTED);
            assert_eq!(evidence.confidence, StatusConfidence::Exact);
            let reason = if surface.pty_id == "pty-agent" {
                "managed terminal shell exited before terminal outcome was observed"
            } else {
                "managed terminal stopped during application shutdown"
            };
            assert_eq!(evidence.reason, reason);
        }
    }

    #[test]
    fn closing_a_shell_after_its_agent_command_ended_keeps_that_outcome() {
        let manager = TerminalManager::new(WriterRegistry::default());
        let mut surface = test_surface();
        surface.finished_at = Some("2026-08-07T10:00:00Z".to_string());
        surface.exit_code = Some(0);
        surface.status_evidence = Some(AgentTerminalStatusEvidence {
            state: SessionState::Idle { stop_reason: None },
            confidence: StatusConfidence::Exact,
            reason: "initial agent command exited successfully".to_string(),
            observed_at: "2026-08-07T10:00:00Z".to_string(),
        });
        manager.insert_agent_surface_for_test(surface);

        manager.finish_surface(
            "pty-agent",
            INTERRUPTED,
            None,
            "managed terminal stopped by user",
        );

        let retained = manager.list_agent_surfaces().unwrap().pop().unwrap();
        assert!(!retained.live);
        assert_eq!(retained.exit_code, Some(0));
        assert_eq!(
            retained.status_evidence.unwrap().state,
            SessionState::Idle { stop_reason: None }
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn terminal_agent_shell_input_quotes_structured_resume_command() {
        let input = agent_initial_shell_input(
            "/tmp/my codex",
            &[
                "resume".to_string(),
                "session with spaces".to_string(),
                "quote'and;separator".to_string(),
            ],
        );

        assert_eq!(
            input,
            "'/tmp/my codex' resume 'session with spaces' 'quote'\"'\"'and;separator'\n"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn terminal_agent_shell_resume_input_does_not_exec_initial_command() {
        let input =
            agent_initial_shell_input("codex", &["resume".to_string(), "session".to_string()]);

        assert_eq!(input, "codex resume session\n");
        assert!(!input.starts_with("exec "));
    }

    #[cfg(windows)]
    #[test]
    fn terminal_agent_shell_resume_input_submits_with_conpty_enter() {
        let input =
            agent_initial_shell_input("codex", &["resume".to_string(), "session".to_string()]);

        assert_eq!(input, "codex resume session\r");
        assert!(!input.contains('\n'));
    }

    #[test]
    fn terminal_agent_spawn_metadata_includes_initial_command_and_shell_cwd() {
        let surface = agent_surface_from_spawn(
            "pty-spawn".to_string(),
            "/tmp/project".to_string(),
            test_spawn(),
            "2026-07-04T10:00:00Z".to_string(),
        );

        assert_eq!(surface.pty_id, "pty-spawn");
        assert_eq!(surface.agent_session_id, "codex:session");
        assert_eq!(
            surface.initial_agent_argv,
            vec!["/usr/local/bin/codex", "resume", "session"]
        );
        assert_eq!(surface.initial_agent_cwd.as_deref(), Some("/tmp/project"));
        assert_eq!(surface.shell_cwd, "/tmp/project");
        assert!(surface.finished_at.is_none());
    }

    /// A Svode project the terminal is opened from.
    fn svode_project() -> tempfile::TempDir {
        let project = tempfile::tempdir().expect("project");
        std::fs::create_dir_all(project.path().join(".svode")).expect(".svode");
        project
    }

    /// The surface of a session terminal opened from `project`; a Routine
    /// launch also carries its run and launch.
    fn project_surface(
        project: &Path,
        pty_id: &str,
        source: &AgentId,
        session_id: &str,
    ) -> AgentTerminalSurface {
        let mut surface = test_surface();
        surface.pty_id = pty_id.to_string();
        surface.agent_session_id = format!("{}:{session_id}", source.as_str());
        surface.source = source.clone();
        surface.source_session_id = session_id.to_string();
        surface.mcp_project_path = Some(system_path::user_facing_path(project));
        surface
    }

    /// What a later start of the app reads from the project.
    fn saved_after_restart(project: &Path) -> Vec<SavedTerminalOutcome> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("catalogue test runtime")
            .block_on(crate::agent_sessions::read_terminal_outcomes(project))
    }

    /// DF-164 acceptance 2: the outcome of a closed terminal, of the app
    /// exit and of a shell exit is saved in the terminal's project for
    /// sessions of Claude Code and Codex, as the same observation the surface
    /// keeps.
    #[test]
    fn every_outcome_of_a_session_terminal_is_saved_in_its_project() {
        for source in [
            AgentAdapterKind::ClaudeCode.id(),
            AgentAdapterKind::Codex.id(),
        ] {
            let project = svode_project();
            let manager = TerminalManager::new(WriterRegistry::default());
            for (pty_id, session_id) in [
                ("pty-closed", "s-closed"),
                ("pty-shell", "s-shell"),
                ("pty-quit", "s-quit"),
            ] {
                manager.insert_agent_surface_for_test(project_surface(
                    project.path(),
                    pty_id,
                    &source,
                    session_id,
                ));
            }

            manager.kill("pty-closed").unwrap();
            finish_reader_surface(&manager.agent_surfaces, "pty-shell");
            manager.kill_all();

            let saved = saved_after_restart(project.path());
            assert_eq!(saved.len(), 3, "{source:?}");
            for surface in manager.list_agent_surfaces().unwrap() {
                let outcome = saved
                    .iter()
                    .find(|outcome| outcome.agent_session_id == surface.agent_session_id)
                    .unwrap_or_else(|| panic!("no saved outcome of {}", surface.pty_id));
                let evidence = surface.status_evidence.expect("terminal outcome");
                assert_eq!(outcome.source, source);
                assert_eq!(outcome.source_session_id, surface.source_session_id);
                assert_eq!(outcome.launch_id, None);
                assert_eq!(outcome.state, evidence.state, "{}", surface.pty_id);
                assert_eq!(outcome.reason, evidence.reason, "{}", surface.pty_id);
                assert_eq!(outcome.observed_at, evidence.observed_at);
                assert_eq!(outcome.exit_code, surface.exit_code);
            }
            let quit = saved
                .iter()
                .find(|outcome| outcome.source_session_id == "s-quit")
                .unwrap();
            assert_eq!(quit.state, INTERRUPTED);
            assert_eq!(
                quit.reason,
                "managed terminal stopped during application shutdown"
            );
        }
    }

    /// A tab where the user started the agent CLI saves the outcome of its
    /// session in the project the tab is opened from.
    #[test]
    fn a_tab_linked_to_a_session_saves_its_outcome_in_its_project() {
        let project = svode_project();
        let manager = TerminalManager::new(WriterRegistry::default());
        manager.insert_shell_for_test("pty-tab", project.path());
        manager
            .register_existing_agent_session(
                "pty-tab".to_string(),
                "claude-code:c1".to_string(),
                None,
                AgentAdapterKind::ClaudeCode.id(),
                "c1".to_string(),
                None,
                None,
            )
            .unwrap();

        manager.kill("pty-tab").unwrap();

        let saved = saved_after_restart(project.path());
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].agent_session_id, "claude-code:c1");
        assert_eq!(saved[0].source_session_id, "c1");
        assert_eq!(saved[0].state, INTERRUPTED);
        assert_eq!(saved[0].reason, "managed terminal stopped by user");
    }

    /// The last outcome of a session replaces the saved one.
    #[test]
    fn a_newer_outcome_of_a_session_replaces_the_saved_one() {
        let project = svode_project();
        let source = AgentAdapterKind::Codex.id();
        let manager = TerminalManager::new(WriterRegistry::default());
        manager.insert_agent_surface_for_test(project_surface(
            project.path(),
            "pty-first",
            &source,
            "s1",
        ));
        manager.kill("pty-first").unwrap();
        manager.insert_agent_surface_for_test(project_surface(
            project.path(),
            "pty-resumed",
            &source,
            "s1",
        ));
        manager.kill_all();
        manager.insert_agent_surface_for_test(project_surface(
            project.path(),
            "pty-other",
            &source,
            "s2",
        ));
        manager.kill("pty-other").unwrap();

        let saved = saved_after_restart(project.path());
        assert_eq!(saved.len(), 2);
        let s1 = saved
            .iter()
            .find(|outcome| outcome.agent_session_id == "codex:s1")
            .expect("the newer outcome of the session");
        assert_eq!(
            s1.reason,
            "managed terminal stopped during application shutdown"
        );
        assert!(
            saved
                .iter()
                .any(|outcome| outcome.agent_session_id == "codex:s2")
        );
    }

    /// DF-163 R3 with DF-164 R2: a terminal closed after its process moved
    /// to another session saves the outcome of that session alone, without
    /// the launch it was started for.
    #[test]
    fn a_terminal_closed_after_a_re_bind_saves_the_outcome_of_its_new_session_alone() {
        let project = svode_project();
        let manager = TerminalManager::new(WriterRegistry::default());
        manager.insert_shell_for_test("pty-tab", project.path());
        register_claude(&manager, "pty-tab", "s1");
        manager.insert_shell_for_test("pty-launch", project.path());
        manager.insert_agent_surface_for_test(project_surface(
            project.path(),
            "pty-launch",
            &AgentAdapterKind::ClaudeCode.id(),
            "s3",
        ));

        manager
            .follow_current_sessions(&[claude_now("pty-tab", "s2"), claude_now("pty-launch", "s4")])
            .unwrap();
        manager.kill("pty-tab").unwrap();
        manager.kill("pty-launch").unwrap();

        let mut saved = saved_after_restart(project.path());
        saved.sort_by(|a, b| a.agent_session_id.cmp(&b.agent_session_id));
        let sessions = saved
            .iter()
            .map(|outcome| {
                (
                    outcome.agent_session_id.as_str(),
                    outcome.launch_id.as_deref(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            sessions,
            [("claude-code:s2", None), ("claude-code:s4", None)]
        );
        assert!(saved.iter().all(|outcome| outcome.state == INTERRUPTED));
    }

    /// A terminal without a known Svode project keeps its outcome in memory
    /// alone and creates nothing on disk.
    #[test]
    fn a_terminal_without_a_project_saves_no_outcome() {
        let project = svode_project();
        let plain = tempfile::tempdir().expect("plain directory");
        let manager = TerminalManager::new(WriterRegistry::default());
        let mut unknown = project_surface(
            project.path(),
            "pty-unknown",
            &AgentAdapterKind::Codex.id(),
            "s1",
        );
        unknown.mcp_project_path = None;
        manager.insert_agent_surface_for_test(unknown);
        manager.insert_agent_surface_for_test(project_surface(
            plain.path(),
            "pty-plain",
            &AgentAdapterKind::Codex.id(),
            "s2",
        ));

        manager.kill_all();

        assert!(
            manager
                .list_agent_surfaces()
                .unwrap()
                .iter()
                .all(|surface| surface.status_evidence.is_some())
        );
        assert!(!project.path().join(".svode/agent-sessions.db").exists());
        assert_eq!(std::fs::read_dir(plain.path()).unwrap().count(), 0);
    }

    #[test]
    fn terminal_existing_agent_session_metadata_uses_source_resume_argv() {
        let surface = agent_surface_from_existing_session(
            "pty-existing".to_string(),
            "codex:session".to_string(),
            Some("Existing session".to_string()),
            AgentAdapterKind::Codex.id(),
            "session".to_string(),
            None,
            "/tmp/project".to_string(),
            "2026-07-04T10:00:00Z".to_string(),
        );

        assert_eq!(surface.pty_id, "pty-existing");
        assert_eq!(surface.agent_session_id, "codex:session");
        assert_eq!(surface.title.as_deref(), Some("Existing session"));
        assert_eq!(
            surface.initial_agent_argv,
            vec![
                "codex".to_string(),
                "resume".to_string(),
                "session".to_string()
            ]
        );
        assert_eq!(surface.initial_agent_cwd, None);
        assert_eq!(surface.shell_cwd, "/tmp/project");
    }
}

impl crate::agent_sessions::CatalogTerminals for TerminalManager {
    fn list_agent_surfaces(&self) -> Result<Vec<AgentTerminalSurface>, AppError> {
        TerminalManager::list_agent_surfaces(self)
    }

    fn live_pty_processes(&self) -> Result<Vec<LivePtyProcesses>, AppError> {
        TerminalManager::live_pty_processes(self)
    }

    fn follow_current_sessions(&self, current: &[CurrentPtySession]) -> Result<(), AppError> {
        TerminalManager::follow_current_sessions(self, current)
    }
}

#[cfg(test)]
mod panel_tests {
    use super::*;

    fn project(
        root: &Path,
        config: &Path,
        id: &str,
        identity: &crate::identity::RuntimeHost,
    ) -> TerminalProject {
        svode_core::project::scaffold::scaffold(
            root,
            id,
            "",
            "",
            svode_core::project::scaffold::Storage::Own,
        )
        .unwrap();
        svode_core::project::registry::add(config, id, root.to_str().unwrap()).unwrap();
        TerminalProject::resolve(
            config,
            identity.identity().machine.id,
            identity.identity().instance_id,
            root.to_str().unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn output_decoder_keeps_utf8_split_across_reads() {
        let mut decoder = OutputDecoder::default();
        assert_eq!(decoder.push(&[b'a', 0xe2]), "a");
        assert_eq!(decoder.push(&[0x82]), "");
        assert_eq!(decoder.push(&[0xac, b'b', 0xff]), "€b�");
        assert_eq!(decoder.finish(), "");
    }

    #[test]
    fn positional_tail_retains_a_bounded_range_without_reordering() {
        let mut tail = OutputTail::default();
        let chunk = "a".repeat(8192);
        for _ in 0..300 {
            tail.push(chunk.clone());
        }
        assert!(tail.size <= MAX_TAIL_BYTES);
        assert_eq!(tail.evicted_through, 44);
        assert_eq!(tail.chunks.front().unwrap().position, 45);
        assert_eq!(tail.chunks.back().unwrap().position, 300);
        assert_eq!(tail.chunks.len(), 256);
    }

    #[cfg(unix)]
    #[test]
    fn embedded_panels_retain_their_claim_and_process_across_project_detach() {
        use crate::local::LocalOwner;
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let identity = crate::identity::RuntimeHost::open(&config).unwrap();
        let owner = LocalOwner::embedded(&identity).unwrap();
        let competing =
            LocalOwner::embedded(&crate::identity::RuntimeHost::open(&config).unwrap()).unwrap();
        let a = project(&fixture.path().join("a"), &config, "a", &identity);
        let b = project(&fixture.path().join("b"), &config, "b", &identity);
        let manager = TerminalManager::new(WriterRegistry::default());
        // Keep cleanup explicit, including an assertion failure.
        struct Cleanup(TerminalManager);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                self.0.kill_all();
            }
        }
        let _cleanup = Cleanup(manager.clone());
        let first = manager
            .spawn_panel(
                TerminalHost::default(),
                a.clone(),
                a.root.to_str().unwrap().into(),
                80,
                24,
                Some(TerminalProjectHold::Embedded(Arc::new(
                    owner.claim_project(&a.root).unwrap(),
                ))),
                None,
            )
            .unwrap();
        let first_id = &first.session.pty_id;
        let shell = manager
            .sessions
            .lock()
            .unwrap()
            .get(first_id)
            .unwrap()
            .child
            .process_id();
        assert!(competing.claim_project(&a.root).is_err());

        // Opening a different project does not release the first terminal
        // or create a second shell when the first project is listed again.
        let second = manager
            .spawn_panel(
                TerminalHost::default(),
                b.clone(),
                b.root.to_str().unwrap().into(),
                80,
                24,
                Some(TerminalProjectHold::Embedded(Arc::new(
                    owner.claim_project(&b.root).unwrap(),
                ))),
                None,
            )
            .unwrap();
        assert_eq!(
            manager.panel_list(&b).unwrap()[0].session.pty_id,
            second.session.pty_id
        );
        assert_eq!(manager.panel_list(&a).unwrap()[0].session.pty_id, *first_id);
        assert_eq!(
            manager
                .sessions
                .lock()
                .unwrap()
                .get(first_id)
                .unwrap()
                .child
                .process_id(),
            shell
        );
        assert!(manager.require_panel(&b, first_id).is_err());
        let mut other_instance = a.clone();
        other_instance.instance_id = Uuid::new_v4();
        assert!(manager.panel_list(&other_instance).unwrap().is_empty());
        manager.resize(first_id, 99, 33).unwrap();
        assert_eq!(manager.panel_list(&a).unwrap()[0].session.cols, 99);

        // Explicit deletion/termination differs from project detach.
        let retirement = manager.begin_project_removal(&a.root).unwrap();
        assert!(
            manager
                .spawn_panel(
                    TerminalHost::default(),
                    a.clone(),
                    a.root.to_str().unwrap().into(),
                    80,
                    24,
                    None,
                    None
                )
                .is_err()
        );
        assert!(manager.panel_list(&a).unwrap().is_empty());
        assert_eq!(
            manager.panel_list(&b).unwrap()[0].session.pty_id,
            second.session.pty_id
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while competing.claim_project(&a.root).is_err() {
            assert!(
                Instant::now() < deadline,
                "terminal did not release its project claim"
            );
            thread::sleep(Duration::from_millis(20));
        }
        drop(retirement);
        manager.kill_all();
        assert!(manager.panel_list(&b).unwrap().is_empty());
    }
}
