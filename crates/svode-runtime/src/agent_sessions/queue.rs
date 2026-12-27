//! Server-owned FIFO for one participant, project and canonical session.
//! The queue never infers success from a projection, subscription or idle state.
mod send;
use super::operations_host::{AgentHost, prompt_admitted};
use crate::{
    channel::StreamSource,
    error::AppError,
    session_attachments::{QueuedFiles, SendPart, project_id},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex},
};
use svode_agents::{
    AgentRuntimeError, InteractiveSession, SessionWriterWitness, TurnReceipt,
    host::sessions::AgentClientId,
    identity::SessionKey,
    prompt::{PromptAdmission, PromptPart},
    status::StopReason,
    turns::TurnMark,
};
use svode_core::runtime::identity::CallerIdentity;
use svode_protocol::{RuntimeError, stream::PositionedItem};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct QueueCaller {
    pub identity: CallerIdentity,
    pub local: bool,
}

impl QueueCaller {
    /// Check the current device before cancellation or injection without
    /// opening a version boundary. Ordinary prompt admission checks again.
    pub fn author(
        self,
        host: &crate::identity::RuntimeHost,
    ) -> Option<svode_core::git::version_context::AuthorSource> {
        use svode_core::git::version_context::AuthorSource;
        if self.local {
            (self.identity == host.identity().owner()).then_some(AuthorSource::GitConfig)
        } else {
            host.identity()
                .read_owner_profile(host.config_dir(), self.identity)
                .ok()
                .map(AuthorSource::Participant)
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Message {
    parts: Vec<SendPart>,
    attempt: Option<Uuid>,
    mark: Option<TurnMark>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Source {
    Draft {
        message: Message,
    },
    Row {
        row: Uuid,
        version: u64,
        #[serde(default)]
        confirm_duplicate: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Prompt,
    Steer,
    Replace,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Action {
    Send {
        source: Source,
        mode: Mode,
    },
    Enqueue {
        message: Message,
    },
    Edit {
        row: Uuid,
        version: u64,
    },
    Save {
        row: Uuid,
        version: u64,
        message: Message,
    },
    CancelEdit {
        row: Uuid,
        version: u64,
    },
    Remove {
        row: Uuid,
        version: u64,
    },
    Resume {
        revision: u64,
    },
    Stop,
}
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Request {
    operation: Uuid,
    expected_turn: Option<String>,
    action: Action,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Pause {
    Stopped,
    EditorLost,
    WriterLost,
    AccessLost,
    SendFailed,
    Unconfirmed,
    Stale,
    Unsupported,
    PromptRequired,
    Refused,
    CancelTimeout,
    Turn { reason: StopReason },
}

struct Row {
    id: Uuid,
    version: u64,
    message: Message,
    caller: QueueCaller,
    editor: Option<AgentClientId>,
    files: Option<Arc<QueuedFiles>>,
    sending: bool,
    uncertain: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    id: Uuid,
    version: u64,
    message: Message,
    editing: bool,
    sending: bool,
    uncertain: bool,
}

#[derive(Clone, Default, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    revision: u64,
    rows: Vec<Item>,
    paused: Option<Pause>,
    waiting_for: Option<String>,
    sending_operation: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) steer_turn: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Reply {
    applied: bool,
    snapshot: Snapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<Pause>,
    #[serde(rename = "turnId", skip_serializing_if = "Option::is_none")]
    turn_id: Option<String>,
}

#[derive(Default)]
struct State {
    rows: VecDeque<Row>,
    revision: u64,
    pause: Option<Pause>,
    retired: bool,
    reservation: Option<(Uuid, Option<String>)>,
    // Only this generation may spend a successful turn.
    generation: u64,
    waiting: Option<String>,
    // If Stop races the commit, revoke the remaining automatic run, but
    // never send cancellation to the new turn.
    predecessor: Option<String>,
}
impl State {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            revision: self.revision,
            paused: self.pause,
            waiting_for: self.waiting.clone(),
            sending_operation: self.reservation.as_ref().map(|r| r.0),
            steer_turn: None,
            rows: self
                .rows
                .iter()
                .map(|row| Item {
                    id: row.id,
                    version: row.version,
                    message: row.message.clone(),
                    editing: row.editor.is_some(),
                    sending: row.sending,
                    uncertain: row.uncertain,
                })
                .collect(),
        }
    }
    fn running(&self) -> bool {
        !self.retired && !self.rows.is_empty() && self.pause.is_none()
    }
    fn pause(&mut self, reason: Pause) {
        self.pause = (!self.rows.is_empty()).then_some(reason);
        self.waiting = None;
        self.predecessor = None;
        self.generation += 1;
    }
    fn row(&mut self, id: Uuid, version: u64) -> Option<&mut Row> {
        self.rows
            .iter_mut()
            .find(|r| r.id == id && r.version == version && !r.sending)
    }
    fn release(&mut self, client: AgentClientId) -> bool {
        let mut lost = false;
        for row in &mut self.rows {
            if row.editor == Some(client) {
                row.editor = None;
                row.version += 1;
                lost = true;
            }
        }
        if lost {
            self.pause(Pause::EditorLost);
        }
        lost
    }
}

pub(super) struct Queue {
    pub(super) gate: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    changes: watch::Sender<Snapshot>,
}
impl Default for Queue {
    fn default() -> Self {
        Self {
            gate: Default::default(),
            state: Default::default(),
            changes: watch::channel(Snapshot::default()).0,
        }
    }
}
impl Queue {
    fn publish(&self, s: &mut State) {
        s.revision += 1;
        self.changes.send_replace(s.snapshot());
    }
    pub(super) fn running(&self) -> bool {
        self.state.lock().unwrap().running()
    }
    pub(super) fn snapshot(&self) -> Snapshot {
        self.state.lock().unwrap().snapshot()
    }
    fn pause(&self, reason: Pause) {
        let mut state = self.state.lock().unwrap();
        if state.running() || state.reservation.is_some() {
            state.pause(reason);
            self.publish(&mut state);
        }
    }
    pub(super) fn stop(&self) {
        self.pause(Pause::Stopped);
    }
    pub(super) fn writer_lost(&self) {
        self.pause(Pause::WriterLost);
    }
    fn retire(&self) {
        let mut state = self.state.lock().unwrap();
        state.retired = true;
        state.rows.clear();
        state.pause(Pause::WriterLost);
        self.publish(&mut state);
    }
}

#[derive(Default)]
pub struct Queues(Mutex<HashMap<(Uuid, String, SessionKey), Arc<Queue>>>);

impl Queues {
    pub(super) fn get(&self, participant: Uuid, project: &str, key: &SessionKey) -> Arc<Queue> {
        let mut queues = self.0.lock().unwrap();
        queues.retain(|_, queue| {
            Arc::strong_count(queue) > 1
                || queue.changes.receiver_count() > 0
                || !queue.state.lock().unwrap().rows.is_empty()
        });
        queues
            .entry((participant, project.into(), key.clone()))
            .or_default()
            .clone()
    }
    pub fn release_client(&self, client: AgentClientId) {
        let queues: Vec<_> = self.0.lock().unwrap().values().cloned().collect();
        for queue in queues {
            let mut s = queue.state.lock().unwrap();
            if s.release(client) {
                queue.publish(&mut s);
            }
        }
    }
    pub fn delete_session(&self, project: &str, key: &SessionKey) {
        self.0.lock().unwrap().retain(|(_, id, session), queue| {
            if id == project && key == session {
                queue.retire();
                false
            } else {
                true
            }
        });
    }
    pub fn stream(&self, participant: Uuid, project: &str, key: &SessionKey) -> StreamSource {
        let receiver = self.get(participant, project, key).changes.subscribe();
        StreamSource::positioned(futures_util::stream::unfold(
            (receiver, true),
            |(mut rx, first)| async move {
                if !first {
                    rx.changed().await.ok()?;
                }
                let snapshot = rx.borrow_and_update().clone();
                let position = snapshot.revision;
                let value = serde_json::to_value(snapshot).ok()?;
                // Changes are complete replacements, including after coalescing.
                let item = if first {
                    PositionedItem::Snapshot { position, value }
                } else {
                    PositionedItem::Delta { position, value }
                };
                Some((item, (rx, false)))
            },
        ))
    }
}

pub(super) fn scope(
    host: &impl AgentHost,
    project: &Path,
    key: &SessionKey,
) -> Result<(String, Arc<Queue>), RuntimeError> {
    let id = project_id(host.identity_host(), project)?;
    let participant = host.queue_caller().identity.participant_id;
    let queue = host.identity_host().queues().get(participant, &id, key);
    Ok((id, queue))
}

impl Message {
    fn resolve(
        &self,
        host: &impl AgentHost,
        project: &Path,
        files: Option<&QueuedFiles>,
    ) -> Result<Vec<PromptPart>, RuntimeError> {
        let mut prompt = vec![];
        let mut slots = std::collections::HashSet::new();
        for part in self.parts.clone() {
            match part {
                SendPart::Text { text } => prompt.push(PromptPart::text(text)),
                SendPart::File { path, name } => prompt.extend(
                    host.resolve_prompt(vec![PromptPart::File { path, name }], Some(project))?,
                ),
                SendPart::Device { slot, name } => {
                    if !slots.insert(slot) {
                        return Err(RuntimeError::AddressDenied);
                    }
                    prompt.push(files.ok_or(RuntimeError::AddressDenied)?.part(slot, name)?);
                }
            }
        }
        if files.map_or(0, QueuedFiles::len) != slots.len()
            || !prompt
                .iter()
                .any(|part| !matches!(part,PromptPart::Text{text} if text.trim().is_empty()))
        {
            return Err(RuntimeError::AddressDenied);
        }
        svode_agents::prompt::check(&prompt).map_err(AppError::from)?;
        Ok(prompt)
    }
    fn retain(
        &self,
        host: &impl AgentHost,
        project: &Path,
        id: &str,
        key: &SessionKey,
        old: Option<&Arc<QueuedFiles>>,
    ) -> Result<Option<Arc<QueuedFiles>>, RuntimeError> {
        let files = match self.attempt {
            Some(attempt) if old.is_some_and(|f| f.attempt() == attempt) => old.cloned(),
            Some(attempt) => Some(Arc::new(
                host.identity_host()
                    .session_attachments()
                    .retain_queue_files(host.queue_consumer(), id, key, attempt)?,
            )),
            None => None,
        };
        self.resolve(host, project, files.as_deref())?;
        Ok(files)
    }
}

pub(super) async fn change(
    host: &impl AgentHost,
    project: String,
    key: SessionKey,
    request: Request,
) -> Result<Reply, RuntimeError> {
    let (id, queue) = scope(host, Path::new(&project), &key)?;
    if let Action::Send { source, mode } = request.action {
        return send::explicit(
            host,
            project,
            id,
            key,
            queue,
            request.operation,
            request.expected_turn,
            source,
            mode,
        )
        .await;
    }
    host.authorize_session(&key, Some(&project))
        .await
        .inspect_err(|_| queue.pause(Pause::AccessLost))?;
    let stop = matches!(&request.action, Action::Stop);
    // Stop can revoke a reservation while Git preparation awaits.
    let _guard = if stop {
        None
    } else {
        Some(queue.gate.lock().await)
    };
    let runtime = host.sessions().runtime();
    let staged = if let Action::Enqueue { message } = &request.action {
        Some(message.retain(host, Path::new(&project), &id, &key, None)?)
    } else {
        None
    };
    // Finish slow file validation before the writer/turn check. Never acquire
    // the projection inside the queue lock: custody enters in reverse order.
    let current = runtime.interactive_session(&key);
    let active = current.as_ref().and_then(|c| c.active.as_ref());
    let mut s = queue.state.lock().unwrap();
    let client = host.agent_client();
    let caller = host.queue_caller();
    let expected = request.expected_turn.as_deref();
    let mut start = false;
    let mut cancel = false;
    let mut applied = false;
    if s.retired {
        return Err(RuntimeError::AddressDenied);
    }
    if stop && expected.is_some() {
        cancel = active.is_some_and(|turn| Some(turn.turn_id()) == expected)
            && !current.as_ref().unwrap().cancelling;
        if cancel
            || s.waiting.as_deref() == expected
            || s.predecessor.as_deref() == expected
            || s.reservation
                .as_ref()
                .is_some_and(|r| r.1.as_deref() == expected)
        {
            s.pause(Pause::Stopped);
            applied = true;
        }
    } else if let Some(current) = &current {
        if !current.pending && !current.cancelling && active.map(|a| a.turn_id()) == expected {
            match request.action {
                Action::Enqueue { message } if active.is_some() => {
                    let files = staged.unwrap();
                    if s.rows.is_empty() || s.pause.is_some() || s.waiting.as_deref() == expected {
                        start = s.rows.is_empty();
                        s.rows.push_back(Row {
                            id: request.operation,
                            version: 1,
                            message,
                            files,
                            editor: None,
                            caller,
                            sending: false,
                            uncertain: false,
                        });
                        applied = true;
                    }
                }
                Action::Resume { revision }
                    if s.revision == revision
                        && s.pause.is_some()
                        && s.rows.front().is_some_and(|r| !r.uncertain && !r.sending) =>
                {
                    s.pause = None;
                    start = true;
                    applied = true;
                }
                Action::Edit { row, version } => {
                    if let Some(row) = s.row(row, version)
                        && row.editor.is_none()
                        && !row.uncertain
                    {
                        row.editor = Some(client);
                        row.version += 1;
                        applied = true;
                    }
                }
                Action::CancelEdit { row, version } => {
                    if let Some(row) = s.row(row, version)
                        && row.editor == Some(client)
                    {
                        row.editor = None;
                        row.version += 1;
                        applied = true;
                    }
                }
                Action::Save {
                    row,
                    version,
                    message,
                } => {
                    if let Some(row) = s.row(row, version)
                        && row.editor == Some(client)
                    {
                        row.files = message.retain(
                            host,
                            Path::new(&project),
                            &id,
                            &key,
                            row.files.as_ref(),
                        )?;
                        row.message = message;
                        row.caller = caller;
                        row.editor = None;
                        row.version += 1;
                        applied = true;
                    }
                }
                Action::Remove { row, version } => {
                    if let Some(r) = s.row(row, version)
                        && r.editor.is_none_or(|e| e == client)
                    {
                        s.rows.retain(|r| r.id != row);
                        if s.rows.is_empty() {
                            s.pause(Pause::Stopped);
                        }
                        applied = true;
                    }
                }
                _ => {}
            }
        }
    } else if s.running() {
        s.pause(Pause::WriterLost);
        queue.publish(&mut s);
    }
    if start {
        s.generation += 1;
        s.waiting = request.expected_turn;
    }
    let generation = s.generation;
    if applied {
        queue.publish(&mut s);
    }
    let mut reply = Reply {
        applied,
        reason: None,
        turn_id: None,
        snapshot: s.snapshot(),
    };
    drop(s);
    if cancel {
        runtime.cancel_current_turn(active.unwrap());
    }
    if start {
        let current = current.unwrap();
        let hold = host.queue_hold(Path::new(&project));
        match (hold, host.queue_worker(caller)) {
            (Some(hold), Some(worker)) => {
                let queue = queue.clone();
                tokio::spawn(async move {
                    let _hold = hold;
                    drive(worker, queue.clone(), project, id, key, generation, current).await;
                });
            }
            _ => {
                queue.pause(Pause::AccessLost);
                reply.snapshot = queue.snapshot();
            }
        }
    }
    Ok(reply)
}

struct Dispatch {
    queue: Arc<Queue>,
    generation: u64,
    files: Option<Arc<QueuedFiles>>,
    writer: SessionWriterWitness,
    runtime: svode_agents::AgentRuntime,
    explicit: bool,
    retry: bool,
}
impl PromptAdmission for Dispatch {
    fn claim(&self, session: &SessionKey, turn: &str) -> Result<(), AgentRuntimeError> {
        if !self.runtime.same_session_writer(&self.writer) {
            return Err(AgentRuntimeError::WriterRequired);
        }
        let s = self.queue.state.lock().unwrap();
        if self.generation != s.generation || s.retired || (!self.explicit && !s.running()) {
            return Err(AgentRuntimeError::WriterRequired);
        }
        if let Some(files) = &self.files {
            files.claim(session, turn, self.retry)?;
        }
        Ok(())
    }
}

impl Dispatch {
    async fn send(
        &self,
        host: &impl AgentHost,
        caller: QueueCaller,
        project: &str,
        id: &str,
        key: &SessionKey,
        current: &InteractiveSession,
        message: Message,
    ) -> Result<String, Pause> {
        let path = Path::new(project);
        let runtime = &self.runtime;
        let worker = host.queue_worker(caller).ok_or(Pause::AccessLost)?;
        let work = worker.queue_version().ok_or(Pause::AccessLost)?;
        worker
            .authorize_session(key, Some(project))
            .await
            .map_err(|_| Pause::AccessLost)?;
        if project_id(worker.identity_host(), path).ok().as_deref() != Some(id) {
            return Err(Pause::AccessLost);
        }
        let prompt = message
            .resolve(&worker, path, self.files.as_deref())
            .map_err(|_| Pause::SendFailed)?;
        let fresh = runtime.interactive_session(key).ok_or(Pause::WriterLost)?;
        if fresh.active.is_some()
            || fresh.pending
            || !runtime.same_session_writer(&self.writer)
            || fresh.latest.as_ref().map(|t| &t.id) != current.latest.as_ref().map(|t| &t.id)
        {
            return Err(Pause::WriterLost);
        }
        let send = prompt_admitted(&worker, key, Some(path), &prompt, message.mark, Some(self));
        svode_core::git::version_context::scope_project(path.to_owned(), work.scope(send))
            .await
            .map_err(|error| {
                if matches!(error, RuntimeError::OperationOutcomeUnknown)
                    || self.files.as_ref().is_some_and(|files| files.uncertain())
                {
                    Pause::Unconfirmed
                } else {
                    Pause::SendFailed
                }
            })
    }
}

pub(super) async fn settled(receipt: &mut TurnReceipt) -> StopReason {
    loop {
        if let Some(reason) = *receipt.settled.borrow_and_update() {
            return reason;
        }
        if receipt.settled.changed().await.is_err() {
            return StopReason::Interrupted;
        }
    }
}

async fn drive(
    host: impl AgentHost,
    queue: Arc<Queue>,
    project: String,
    id: String,
    key: SessionKey,
    generation: u64,
    mut current: InteractiveSession,
) {
    let runtime = host.sessions().runtime();
    let mut changes = queue.changes.subscribe();
    loop {
        changes.borrow_and_update();
        let (waiting, held) = {
            let s = queue.state.lock().unwrap();
            if s.generation != generation || !s.running() {
                return;
            }
            (s.waiting.clone(), s.rows[0].editor.is_some())
        };
        if let Some(receipt) = current.latest.as_mut() {
            let reason = tokio::select! {
                reason=settled(receipt)=>reason,
                _=changes.changed()=>continue,
            };
            if let Some(turn) = &waiting {
                if receipt.id != *turn || reason != StopReason::EndTurn {
                    // A replacement may already own the successor slot.
                    let _gate = queue.gate.lock().await;
                    let mut s = queue.state.lock().unwrap();
                    if s.generation == generation {
                        s.pause(Pause::Turn { reason });
                        queue.publish(&mut s);
                    }
                    return;
                }
            }
        } else if waiting.is_some() {
            queue.writer_lost();
            return;
        }
        if held {
            // Writer retirement can happen while an editor holds a settled
            // head indefinitely. Activity only wakes a recheck, never grants admission.
            let mut events = runtime.watch(&key).ok().map(|watch| watch.deltas);
            if let Some(events) = events.as_mut()
                && runtime.same_session_writer(&current.writer)
            {
                tokio::select! {
                    _=changes.changed()=>continue,
                    _=events.recv()=>continue,
                }
            }
            let mut s = queue.state.lock().unwrap();
            if s.generation == generation {
                s.pause(Pause::WriterLost);
                queue.publish(&mut s);
            }
            return;
        }
        let _gate = queue.gate.lock().await;
        let (message, caller, files) = {
            let mut s = queue.state.lock().unwrap();
            if s.generation != generation || !s.running() {
                return;
            }
            let row = &mut s.rows[0];
            if row.editor.is_some() {
                continue;
            }
            if row.uncertain {
                s.pause(Pause::Unconfirmed);
                queue.publish(&mut s);
                return;
            }
            row.sending = true;
            let data = (row.message.clone(), row.caller, row.files.clone());
            queue.publish(&mut s);
            data
        };
        let dispatch = Dispatch {
            queue: queue.clone(),
            generation,
            files,
            writer: current.writer.clone(),
            runtime: runtime.clone(),
            explicit: false,
            retry: false,
        };
        let result = dispatch
            .send(&host, caller, &project, &id, &key, &current, message)
            .await;
        let next = runtime.interactive_session(&key);
        let mut s = queue.state.lock().unwrap();
        if s.retired {
            return;
        }
        match result {
            Ok(turn) => {
                if let Some(files) = &dispatch.files {
                    files.complete(&key, &turn);
                }
                s.rows.pop_front();
                if s.rows.is_empty() {
                    s.pause(Pause::Stopped);
                } else if s.generation == generation {
                    if let Some(next) = next
                        && next.latest.as_ref().is_some_and(|r| r.id == turn)
                    {
                        s.predecessor = s.waiting.replace(turn);
                        current = next;
                    } else {
                        s.pause(Pause::WriterLost);
                    }
                }
            }
            Err(reason) => {
                s.rows[0].sending = false;
                s.rows[0].uncertain = reason == Pause::Unconfirmed;
                if s.generation == generation || reason == Pause::Unconfirmed {
                    s.pause(reason);
                }
            }
        }
        queue.publish(&mut s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::RuntimeHost;
    #[test]
    fn queue_author_rejects_an_unregistered_device_even_for_the_same_participant() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        let mut caller = QueueCaller {
            identity: host.identity().owner(),
            local: true,
        };
        assert!(caller.author(&host).is_some());
        caller.identity.device_id = Uuid::new_v4();
        assert!(caller.author(&host).is_none());
        caller.local = false;
        assert!(caller.author(&host).is_none());
    }

    #[test]
    fn queue_owner_isolates_participant_project_and_session_and_retires_deletions() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        let owner = host.identity().owner();
        let key = SessionKey::from_acp("codex", "session", true);
        let queues = host.queues();
        let queue = queues.get(owner.participant_id, "project", &key);
        let mut s = queue.state.lock().unwrap();
        let row = Row {
            id: Uuid::new_v4(),
            version: 1,
            message: Message {
                parts: vec![SendPart::Text {
                    text: "only in memory".into(),
                }],
                attempt: None,
                mark: None,
            },
            caller: QueueCaller {
                identity: owner,
                local: true,
            },
            editor: None,
            files: None,
            sending: false,
            uncertain: false,
        };
        s.rows.push_back(row);
        s.waiting = Some("turn".into());
        queue.publish(&mut s);
        drop(s);
        for other in [
            queues.get(Uuid::new_v4(), "project", &key),
            queues.get(owner.participant_id, "other", &key),
            queues.get(
                owner.participant_id,
                "project",
                &SessionKey::from_acp("codex", "fork", true),
            ),
        ] {
            assert!(other.snapshot().rows.is_empty());
        }
        queue.writer_lost();
        assert_eq!(queue.snapshot().paused, Some(Pause::WriterLost));
        assert_eq!(queue.snapshot().rows.len(), 1);
        let restarted = RuntimeHost::open(temp.path()).unwrap();
        assert!(
            restarted
                .queues()
                .get(owner.participant_id, "project", &key)
                .snapshot()
                .rows
                .is_empty()
        );
        host.session_attachments()
            .delete_session("project", &key)
            .unwrap();
        assert!(queue.state.lock().unwrap().retired);
        assert!(queue.snapshot().rows.is_empty());
        assert!(queue.snapshot().paused.is_none());
        assert!(!queue.running());
    }
}
