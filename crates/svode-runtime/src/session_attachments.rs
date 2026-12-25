//! Durable custody of files delivered with an agent prompt. This owner is
//! installation/participant scoped and never writes the project's tree.
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use svode_agents::{
    SettingValue,
    identity::SessionKey,
    prompt::{PromptAdmission, PromptPart},
    turns::TurnMark,
};
use svode_core::{project::registry, runtime::identity::RuntimeIdentity};
use tokio::{io::AsyncWriteExt, sync::watch};
use uuid::Uuid;

use crate::{
    Address, RuntimeError,
    agent_sessions::{
        StartedSession, catalog_session_id,
        operations_host::{AgentHost, prompt_resolved, start_resolved},
    },
    channel::ByteStream,
    error::AppError,
    locked_file::LockedFile,
    registry::operations,
};

const MAX_FILES: usize = 32;
const MAX_STAGING: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SendTarget {
    New {
        agent: String,
        space_id: Option<String>,
    },
    Existing {
        session: SessionKey,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum SendPart {
    Text { text: String },
    File { path: PathBuf, name: String },
    Device { slot: usize, name: String },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttachmentFile {
    pub name: String,
    pub size_bytes: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SendIntent {
    pub target: SendTarget,
    pub parts: Vec<SendPart>,
    pub files: Vec<AttachmentFile>,
    pub settings: Vec<SettingValue>,
    pub hold: Option<u64>,
    pub mark: Option<TurnMark>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SendOutcome {
    /// Incomplete delivery or proof of refusal before prompt admission.
    NotSent {
        reason: String,
    },
    Pending,
    /// The accepted prompt is identified rather than guessed from the latest turn.
    Accepted {
        session: SessionKey,
        session_id: String,
        turn_id: String,
    },
    /// A runtime ended after claiming prompt custody, before confirming it.
    Unknown,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedSend {
    upload_tokens: Vec<String>,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAttachmentDescriptor {
    reference: String,
    name: String,
    size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Phase {
    Staging,
    Dispatching,
    Claimed { session: SessionKey, turn: String },
    Finished { outcome: SendOutcome },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    project_id: String,
    project_path: PathBuf,
    scope_path: Option<PathBuf>,
    instance: Uuid,
    intent: SendIntent,
    uploads: Vec<Uuid>,
    received: Vec<bool>,
    phase: Phase,
}
struct Live {
    parts: Vec<SendPart>,
    _lock: LockedFile,
    consumer: String,
    cancel: watch::Sender<bool>,
    receiving: HashSet<usize>,
    proofs: HashMap<usize, StageProof>,
}
struct StageProof {
    identity: same_file::Handle,
    modified: std::time::SystemTime,
}
impl StageProof {
    fn read(path: &Path) -> Result<Self, RuntimeError> {
        Ok(Self {
            identity: same_file::Handle::from_path(path).map_err(disk_error)?,
            modified: fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .map_err(disk_error)?,
        })
    }
    fn current(&self, path: &Path) -> bool {
        Self::read(path)
            .is_ok_and(|proof| proof.identity == self.identity && proof.modified == self.modified)
    }
}

/// One store per serving RuntimeHost. Durable state is the source of truth;
/// connection state only owns actively receiving streams and their cancellation.
#[derive(Clone)]
pub struct SessionAttachments(Arc<Store>);
struct Store {
    queues: std::sync::OnceLock<std::sync::Weak<crate::agent_sessions::queue::Queues>>,
    config_dir: PathBuf,
    root: PathBuf,
    instance: Uuid,
    active: Mutex<HashMap<Uuid, Live>>,
}

fn failure(reason: &'static str) -> RuntimeError {
    RuntimeError::operation("session_attachment", serde_json::json!({"kind":reason}))
}
fn disk_error(_: impl std::fmt::Display) -> RuntimeError {
    failure("attachment_storage_unavailable")
}
fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', '\0', ':', '<', '>', '"', '|', '?', '*'])
        && !name.ends_with(['.', ' '])
        && name.len() <= 255
}

impl SessionAttachments {
    pub(crate) fn bind_queues(&self, queues: &Arc<crate::agent_sessions::queue::Queues>) {
        let _ = self.0.queues.set(Arc::downgrade(queues));
    }
    pub fn new(config: &Path, identity: &RuntimeIdentity) -> Self {
        let config_dir = config.canonicalize().unwrap_or_else(|_| config.to_owned());
        let root = config_dir
            .join("session-attachments")
            .join(identity.machine.id.to_string())
            .join(identity.owner().participant_id.to_string());
        let store = Self(Arc::new(Store {
            queues: Default::default(),
            config_dir,
            root,
            instance: identity.instance_id,
            active: Mutex::new(HashMap::new()),
        }));
        store.recover_interrupted();
        store
    }
    fn dir(&self, attempt: Uuid) -> PathBuf {
        self.0.root.join(attempt.to_string())
    }
    fn record(&self, attempt: Uuid) -> PathBuf {
        self.dir(attempt).join("manifest.json")
    }
    fn attempt_lock(&self, attempt: Uuid) -> Result<Option<LockedFile>, RuntimeError> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir(attempt).join(".lock"))
            .map_err(disk_error)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(LockedFile::new(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(disk_error(error)),
        }
    }
    fn recover_interrupted(&self) {
        let Ok(entries) = fs::read_dir(&self.0.root) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(attempt) = entry
                .file_name()
                .to_str()
                .and_then(|name| Uuid::parse_str(name).ok())
            else {
                continue;
            };
            let Ok(record) = self.read(attempt) else {
                continue;
            };
            if matches!(
                record.phase,
                Phase::Staging
                    | Phase::Dispatching
                    | Phase::Finished {
                        outcome: SendOutcome::NotSent { .. }
                    }
            ) {
                let _ = self.check(&record.project_id, attempt);
            }
        }
    }

    fn file(&self, attempt: Uuid, slot: usize, name: &str) -> PathBuf {
        self.dir(attempt)
            .join("files")
            .join(slot.to_string())
            .join(name)
    }
    fn read_optional(&self, attempt: Uuid) -> Result<Option<Record>, RuntimeError> {
        match fs::read(self.record(attempt)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(disk_error),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(disk_error(error)),
        }
    }
    fn read(&self, attempt: Uuid) -> Result<Record, RuntimeError> {
        self.read_optional(attempt)?
            .ok_or(RuntimeError::OperationOutcomeUnknown)
    }
    fn fence_absent(&self, project: &str, attempt: Uuid) -> Result<SendOutcome, RuntimeError> {
        // The Check itself closes admission for this undispatched key. A
        // renderer can reload before the original prepare reaches the host.
        // A naked "not found" is therefore not negative effect evidence.
        let outcome = SendOutcome::NotSent {
            reason: "attachment_transfer_interrupted".into(),
        };
        let record = Record {
            project_id: project.into(),
            project_path: PathBuf::new(),
            scope_path: None,
            instance: self.0.instance,
            intent: SendIntent {
                target: SendTarget::New {
                    agent: String::new(),
                    space_id: None,
                },
                parts: vec![],
                files: vec![],
                settings: vec![],
                hold: None,
                mark: None,
            },
            uploads: vec![],
            received: vec![],
            phase: Phase::Finished {
                outcome: outcome.clone(),
            },
        };
        self.write(attempt, &record)?;
        self.sync_attempt_root()?;
        Ok(outcome)
    }
    fn write(&self, attempt: Uuid, record: &Record) -> Result<(), RuntimeError> {
        let value = serde_json::to_value(record).map_err(disk_error)?;
        svode_core::variables::files::atomic_write(&self.record(attempt), &value)
            .map_err(disk_error)
    }
    fn sync_attempt_root(&self) -> Result<(), RuntimeError> {
        // Persist the installation/owner/attempt directory entries before
        // a later claim can rely on these bytes and the manifest.
        for directory in self.0.root.ancestors().take(4) {
            svode_core::variables::files::sync(directory).map_err(disk_error)?;
        }
        Ok(())
    }

    fn clean_files(&self, attempt: Uuid) {
        let _ = fs::remove_dir_all(self.dir(attempt).join("files"));
    }
    fn refuse(
        &self,
        attempt: Uuid,
        record: &mut Record,
        reason: String,
    ) -> Result<(), RuntimeError> {
        record.phase = Phase::Finished {
            outcome: SendOutcome::NotSent { reason },
        };
        record.intent.parts.clear();
        record.intent.files.clear();
        record.intent.settings.clear();
        record.intent.hold = None;
        record.intent.mark = None;
        record.uploads.clear();
        record.received.clear();
        self.write(attempt, record)?;
        self.clean_files(attempt);
        Ok(())
    }
    fn exact(record: &Record, project: &str) -> Result<(), RuntimeError> {
        if record.project_id != project {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }
    fn prepare(
        &self,
        consumer: &str,
        project_id: String,
        project_path: PathBuf,
        scope_path: Option<PathBuf>,
        attempt: Uuid,
        intent: SendIntent,
    ) -> Result<PreparedSend, RuntimeError> {
        let mut active = self.0.active.lock().unwrap();
        if active
            .values()
            .filter(|live| live.consumer == consumer)
            .count()
            >= MAX_STAGING
        {
            return Err(RuntimeError::TransportBusy);
        }
        if intent.files.is_empty()
            || intent.files.len() > MAX_FILES
            || intent.files.iter().any(|file| !safe_name(&file.name))
            || intent
                .files
                .iter()
                .try_fold(0u64, |n, file| n.checked_add(file.size_bytes))
                .is_none()
        {
            return Err(failure("attachment_invalid"));
        }
        let mut slots = HashSet::new();
        for part in &intent.parts {
            if let SendPart::Device { slot, .. } = part {
                if *slot >= intent.files.len() || !slots.insert(*slot) {
                    return Err(failure("attachment_invalid"));
                }
            }
        }
        if slots.len() != intent.files.len() {
            return Err(failure("attachment_invalid"));
        }
        fs::create_dir_all(&self.0.root).map_err(disk_error)?;
        match fs::create_dir(self.dir(attempt)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // An attempt key can never be used to start a second send.
                return Err(RuntimeError::OperationKeyMismatch);
            }
            Err(error) => return Err(disk_error(error)),
        }
        let lock = self
            .attempt_lock(attempt)?
            .ok_or(RuntimeError::TransportBusy)?;
        if self.read_optional(attempt)?.is_some() {
            return Err(RuntimeError::OperationKeyMismatch);
        }
        let uploads: Vec<_> = intent.files.iter().map(|_| Uuid::new_v4()).collect();
        // Recovery never retries an interrupted staging operation. Its
        // text and references belong only to the live sender or queue.
        let mut intent = intent;
        let parts = std::mem::take(&mut intent.parts);
        let record = Record {
            project_id,
            project_path,
            scope_path,
            instance: self.0.instance,
            received: vec![false; intent.files.len()],
            intent,
            uploads: uploads.clone(),
            phase: Phase::Staging,
        };
        self.write(attempt, &record)?;
        self.sync_attempt_root()?;
        active.insert(
            attempt,
            Live {
                parts,
                _lock: lock,
                consumer: consumer.into(),
                cancel: watch::channel(false).0,
                receiving: HashSet::new(),
                proofs: HashMap::new(),
            },
        );
        Ok(PreparedSend {
            upload_tokens: uploads
                .into_iter()
                .map(|token| format!("{attempt}:{token}"))
                .collect(),
        })
    }
    fn reserve(
        &self,
        consumer: &str,
        project: &str,
        object: &str,
        length: u64,
    ) -> Result<(Receiving, AttachmentFile, watch::Receiver<bool>), RuntimeError> {
        let (attempt, token) = object.split_once(':').ok_or(RuntimeError::AddressDenied)?;
        let attempt = Uuid::parse_str(attempt).map_err(|_| RuntimeError::AddressDenied)?;
        let token = Uuid::parse_str(token).map_err(|_| RuntimeError::AddressDenied)?;
        let mut active = self.0.active.lock().unwrap();
        let live = active
            .get_mut(&attempt)
            .filter(|live| live.consumer == consumer)
            .ok_or(RuntimeError::AddressDenied)?;
        let record = self.read(attempt)?;
        Self::exact(&record, project)?;
        if !matches!(record.phase, Phase::Staging) || record.instance != self.0.instance {
            return Err(RuntimeError::AddressDenied);
        }
        let slot = record
            .uploads
            .iter()
            .position(|key| *key == token)
            .ok_or(RuntimeError::AddressDenied)?;
        let file = record
            .intent
            .files
            .get(slot)
            .filter(|f| f.size_bytes == length)
            .ok_or(RuntimeError::AddressDenied)?;
        if record.received[slot] || !live.receiving.insert(slot) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok((
            Receiving {
                owner: self.clone(),
                attempt,
                slot,
                ready: false,
            },
            file.clone(),
            live.cancel.subscribe(),
        ))
    }
    pub async fn receive(
        &self,
        consumer: &str,
        project: &str,
        object: &str,
        mut bytes: ByteStream,
    ) -> Result<(), RuntimeError> {
        let length = bytes.length().ok_or(RuntimeError::AddressDenied)?;
        let (mut receiving, spec, mut cancel) = self.reserve(consumer, project, object, length)?;
        let path = self.file(receiving.attempt, receiving.slot, &spec.name);
        let parent = path.parent().ok_or(RuntimeError::AddressDenied)?;
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(disk_error)?;
        let partial = parent.join(".partial");
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
            .await
            .map_err(disk_error)?;
        let lifetime = bytes.lifetime();
        let mut delivered = 0u64;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.wait_for(|cancelled| *cancelled) => return Err(failure("attachment_cancelled")),
                result = bytes.read_unconfirmed() => result.map_err(|_| failure("attachment_cancelled"))?,
            };
            let Some((chunk, credit)) = next else { break };
            delivered = delivered
                .checked_add(chunk.len() as u64)
                .filter(|n| *n <= length)
                .ok_or(RuntimeError::AddressDenied)?;
            file.write_all(&chunk).await.map_err(disk_error)?;
            credit.confirm();
        }
        if delivered != length || lifetime.disconnected() || *cancel.borrow() {
            return Err(failure("attachment_cancelled"));
        }
        file.sync_all().await.map_err(disk_error)?;
        drop(file);
        receiving.commit(&partial, &path)
    }
    fn scope_current(&self, record: &Record) -> Result<(), RuntimeError> {
        let entry = registry::resolve_id(&self.0.config_dir, &record.project_id)
            .map_err(|_| RuntimeError::AddressDenied)?;
        if Path::new(&entry.path).canonicalize().ok().as_ref() != Some(&record.project_path) {
            return Err(RuntimeError::AddressDenied);
        }
        if let SendTarget::New { space_id, .. } = &record.intent.target {
            let scope =
                svode_core::page::resolve_space_target(&record.project_path, space_id.as_deref())
                    .map_err(|_| RuntimeError::AddressDenied)?;
            if record.scope_path.as_ref() != Some(&scope.space_path) {
                return Err(RuntimeError::AddressDenied);
            }
        }
        Ok(())
    }
    fn files_current(
        &self,
        attempt: Uuid,
        record: &Record,
        live: &Live,
    ) -> Result<(), RuntimeError> {
        for (slot, spec) in record.intent.files.iter().enumerate() {
            let path = self.file(attempt, slot, &spec.name);
            if !fs::symlink_metadata(&path).is_ok_and(|meta| {
                meta.is_file() && !meta.file_type().is_symlink() && meta.len() == spec.size_bytes
            }) || path.canonicalize().ok().as_ref() != Some(&path)
                || !live
                    .proofs
                    .get(&slot)
                    .is_some_and(|proof| proof.current(&path))
            {
                return Err(failure("attachment_incomplete"));
            }
        }
        Ok(())
    }
    fn dispatch(
        &self,
        consumer: &str,
        project: &str,
        attempt: Uuid,
    ) -> Result<(Record, Arc<Claim>), RuntimeError> {
        let active = self.0.active.lock().unwrap();
        let live = active
            .get(&attempt)
            .filter(|live| live.consumer == consumer)
            .ok_or(RuntimeError::AddressDenied)?;
        let mut record = self.read(attempt)?;
        Self::exact(&record, project)?;
        if !matches!(record.phase, Phase::Staging)
            || record.instance != self.0.instance
            || !record.received.iter().all(|ready| *ready)
            || !live.receiving.is_empty()
        {
            return Err(failure("attachment_incomplete"));
        }
        self.scope_current(&record)?;
        self.files_current(attempt, &record, live)?;
        record.phase = Phase::Dispatching;
        self.write(attempt, &record)?;
        record.intent.parts = live.parts.clone();
        Ok((
            record,
            Arc::new(Claim {
                owner: self.clone(),
                attempt,
            }),
        ))
    }
    fn finish(
        &self,
        attempt: Uuid,
        result: Result<SendOutcome, RuntimeError>,
    ) -> Result<SendOutcome, RuntimeError> {
        let mut active = self.0.active.lock().unwrap();
        let result = (|| {
            let mut record = self.read(attempt)?;
            let outcome = match (&record.phase, result) {
                (Phase::Claimed { session, turn }, Ok(outcome @ SendOutcome::Accepted { .. })) => {
                    let SendOutcome::Accepted {
                        session: accepted_session,
                        turn_id,
                        ..
                    } = &outcome
                    else {
                        unreachable!()
                    };
                    if session != accepted_session || turn != turn_id {
                        return Err(RuntimeError::OperationOutcomeUnknown);
                    }
                    record.phase = Phase::Finished {
                        outcome: outcome.clone(),
                    };
                    self.write(attempt, &record)?;
                    outcome
                }
                (Phase::Claimed { .. }, _) => SendOutcome::Unknown,
                (Phase::Finished { outcome }, _) => outcome.clone(),
                (_, result) => {
                    let reason = match result {
                        Ok(SendOutcome::NotSent { reason }) => reason,
                        _ => "attachment_send_refused".into(),
                    };
                    self.refuse(attempt, &mut record, reason.clone())?;
                    SendOutcome::NotSent { reason }
                }
            };
            Ok(outcome)
        })();
        active.remove(&attempt);
        result
    }
    fn cancel(&self, consumer: &str, project: &str, attempt: Uuid) -> Result<(), RuntimeError> {
        let mut active = self.0.active.lock().unwrap();
        let Some(live) = active.get(&attempt) else {
            if let Some(record) = self.read_optional(attempt)? {
                Self::exact(&record, project)?;
                return Ok(());
            }
            fs::create_dir_all(&self.0.root).map_err(disk_error)?;
            match fs::create_dir(self.dir(attempt)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(disk_error(error)),
            }
            let Some(_lock) = self.attempt_lock(attempt)? else {
                return Ok(());
            };
            if let Some(record) = self.read_optional(attempt)? {
                Self::exact(&record, project)?;
            } else {
                self.fence_absent(project, attempt)?;
            }
            return Ok(());
        };
        if live.consumer != consumer {
            return Err(RuntimeError::AddressDenied);
        }
        let mut record = self.read(attempt)?;
        Self::exact(&record, project)?;
        if matches!(record.phase, Phase::Staging | Phase::Dispatching) {
            live.cancel.send_replace(true);
            self.refuse(attempt, &mut record, "attachment_cancelled".into())?;
            active.remove(&attempt);
        }
        Ok(())
    }
    pub fn release_consumer(&self, consumer: &str) {
        let ids: Vec<_> = self
            .0
            .active
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, live)| live.consumer == consumer)
            .map(|(attempt, _)| *attempt)
            .collect();
        for id in ids {
            if let Ok(record) = self.read(id) {
                let _ = self.cancel(consumer, &record.project_id, id);
            }
        }
    }
    fn check(&self, project: &str, attempt: Uuid) -> Result<SendOutcome, RuntimeError> {
        let active = self.0.active.lock().unwrap();
        if let Some(record) = self.read_optional(attempt)? {
            Self::exact(&record, project)?;
            if let Phase::Finished {
                outcome: outcome @ SendOutcome::Accepted { .. },
            } = &record.phase
            {
                return Ok(outcome.clone());
            }
        }
        if active.contains_key(&attempt) {
            return Ok(SendOutcome::Pending);
        }
        fs::create_dir_all(&self.0.root).map_err(disk_error)?;
        match fs::create_dir(self.dir(attempt)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(disk_error(error)),
        }
        let Some(_lock) = self.attempt_lock(attempt)? else {
            return Ok(SendOutcome::Pending);
        };
        // Another runtime with the installation's identity may hold this
        // attempt. Only a released process lock proves it can no longer claim.
        let Some(mut record) = self.read_optional(attempt)? else {
            return self.fence_absent(project, attempt);
        };
        Self::exact(&record, project)?;
        match &record.phase {
            Phase::Finished { outcome } => {
                if matches!(outcome, SendOutcome::NotSent { .. }) {
                    self.clean_files(attempt);
                }
                Ok(outcome.clone())
            }
            Phase::Claimed { .. } => Ok(SendOutcome::Unknown),
            Phase::Staging | Phase::Dispatching => {
                self.refuse(
                    attempt,
                    &mut record,
                    "attachment_transfer_interrupted".into(),
                )?;
                Ok(SendOutcome::NotSent {
                    reason: "attachment_transfer_interrupted".into(),
                })
            }
        }
    }

    /// Resolve an exact stable reference owned by a session, not an arbitrary
    /// host path. This is the source seam for the later session viewer.
    fn reference_path(
        &self,
        project: &str,
        session: &SessionKey,
        reference: &str,
    ) -> Result<(PathBuf, u64), RuntimeError> {
        let (attempt, slot) = parse_ref(reference)?;
        let record = self.read(attempt)?;
        Self::exact(&record, project)?;
        let owned = match &record.phase {
            Phase::Claimed { session: owner, .. } => owner == session,
            Phase::Finished {
                outcome: SendOutcome::Accepted { session: owner, .. },
            } => owner == session,
            _ => false,
        };
        if !owned {
            return Err(RuntimeError::AddressDenied);
        }
        let spec = record
            .intent
            .files
            .get(slot)
            .ok_or(RuntimeError::AddressDenied)?;
        Ok((self.file(attempt, slot, &spec.name), spec.size_bytes))
    }

    pub fn resolve(
        &self,
        project: &str,
        session: &SessionKey,
        reference: &str,
    ) -> Result<PathBuf, RuntimeError> {
        let (path, size) = self.reference_path(project, session, reference)?;
        if !fs::symlink_metadata(&path).is_ok_and(|meta| {
            meta.is_file() && !meta.file_type().is_symlink() && meta.len() == size
        }) || fs::canonicalize(&path).ok().as_deref() != Some(path.as_path())
        {
            return Err(failure("attachment_missing"));
        }
        Ok(path)
    }
    /// Translate only a path that the same session actually claimed. No
    /// path-shaped token from another session becomes a readable reference.
    pub fn history_reference(
        &self,
        project: &str,
        session: &SessionKey,
        path: &Path,
    ) -> Option<String> {
        let relative = path.strip_prefix(&self.0.root).ok()?;
        let mut parts = relative.components();
        let attempt = Uuid::parse_str(parts.next()?.as_os_str().to_str()?).ok()?;
        if parts.next()?.as_os_str() != "files" {
            return None;
        }
        let slot: usize = parts.next()?.as_os_str().to_str()?.parse().ok()?;
        let reference = format!("svode-session-attachment:{attempt}:{slot}");
        (self
            .reference_path(project, session, &reference)
            .ok()?
            .0
            .as_path()
            == path)
            .then_some(reference)
    }
    // An authoritative user message with the original runtime turn id
    // confirms admission. A replayed path by itself does not prove that
    // this attempt was the prompt which reached the provider.
    fn confirm_history(
        &self,
        project: &str,
        session: &SessionKey,
        reference: &str,
        observed_turn: Option<&str>,
    ) -> Result<(), RuntimeError> {
        let (attempt, _) = parse_ref(reference)?;
        self.reference_path(project, session, reference)?;
        let active = self.0.active.lock().unwrap();
        let _lock = if active.contains_key(&attempt) {
            None
        } else {
            let Some(lock) = self.attempt_lock(attempt)? else {
                return Ok(());
            };
            Some(lock)
        };
        let mut record = self.read(attempt)?;
        Self::exact(&record, project)?;
        let Phase::Claimed { session: key, turn } = &record.phase else {
            return Ok(());
        };
        if key != session {
            return Err(RuntimeError::AddressDenied);
        }
        if observed_turn != Some(turn.as_str()) {
            return Ok(());
        }
        let source = svode_core::agent_adapters::AgentId::parse(&session.agent)
            .map_err(|_| RuntimeError::AddressDenied)?;
        record.phase = Phase::Finished {
            outcome: SendOutcome::Accepted {
                session: session.clone(),
                session_id: catalog_session_id(&source, session),
                turn_id: turn.clone(),
            },
        };
        self.write(attempt, &record)
    }

    /// Only a conclusive hard-delete owner may use this; closing a view,
    /// connection or provider list is never proof of session deletion.
    pub fn delete_session(&self, project: &str, session: &SessionKey) -> Result<(), RuntimeError> {
        if let Some(queues) = self.0.queues.get().and_then(std::sync::Weak::upgrade) {
            queues.delete_session(project, session);
        }
        let _active = self.0.active.lock().unwrap();
        let Ok(entries) = fs::read_dir(&self.0.root) else {
            return Ok(());
        };
        for entry in entries {
            let entry = entry.map_err(disk_error)?;
            let Some(attempt) = entry
                .file_name()
                .to_str()
                .and_then(|name| Uuid::parse_str(name).ok())
            else {
                continue;
            };
            let record = self.read(attempt)?;
            if record.project_id == project
                && matches!(&record.phase, Phase::Finished { outcome: SendOutcome::Accepted { session: key, .. }} if key == session)
            {
                // Keep the tiny accepted-result tombstone: a late Check must
                // not mistake final deletion for a never-dispatched prompt.
                match fs::remove_dir_all(self.dir(attempt).join("files")) {
                    Ok(()) => svode_core::variables::files::sync(&self.dir(attempt))
                        .map_err(disk_error)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(disk_error(error)),
                }
            }
        }
        Ok(())
    }
}
fn parse_ref(reference: &str) -> Result<(Uuid, usize), RuntimeError> {
    let (attempt, slot) = reference
        .strip_prefix("svode-session-attachment:")
        .and_then(|value| value.split_once(':'))
        .ok_or(RuntimeError::AddressDenied)?;
    Ok((
        Uuid::parse_str(attempt).map_err(|_| RuntimeError::AddressDenied)?,
        slot.parse().map_err(|_| RuntimeError::AddressDenied)?,
    ))
}
struct Receiving {
    owner: SessionAttachments,
    attempt: Uuid,
    slot: usize,
    ready: bool,
}
impl Receiving {
    fn commit(&mut self, partial: &Path, path: &Path) -> Result<(), RuntimeError> {
        let mut active = self.owner.0.active.lock().unwrap();
        let live = active
            .get_mut(&self.attempt)
            .ok_or(RuntimeError::AddressDenied)?;
        let mut record = self.owner.read(self.attempt)?;
        if !matches!(record.phase, Phase::Staging) || *live.cancel.borrow() {
            return Err(failure("attachment_cancelled"));
        }
        fs::rename(partial, path).map_err(disk_error)?;
        for directory in path.ancestors().skip(1).take(3) {
            svode_core::variables::files::sync(directory).map_err(disk_error)?;
        }
        let proof = StageProof::read(path)?;
        record.received[self.slot] = true;
        self.owner.write(self.attempt, &record)?;
        live.receiving.remove(&self.slot);
        live.proofs.insert(self.slot, proof);
        self.ready = true;
        Ok(())
    }
}
impl Drop for Receiving {
    fn drop(&mut self) {
        if self.ready {
            return;
        }
        let mut active = self.owner.0.active.lock().unwrap();
        if let Some(live) = active.remove(&self.attempt) {
            live.cancel.send_replace(true);
            if let Ok(mut record) = self.owner.read(self.attempt) {
                let _ = self.owner.refuse(
                    self.attempt,
                    &mut record,
                    "attachment_transfer_interrupted".into(),
                );
            }
        }
        // The directory may have been removed while an async writer still
        // held its file. Ensure the interrupted partial is never retained.
        self.owner.clean_files(self.attempt);
    }
}
/// A completed upload now belongs to a queue row, not a byte client.
/// Refusals before ACP custody leave the same files available for repair.
pub(crate) struct QueuedFiles {
    claim: Arc<Claim>,
    project: String,
    consumer: String,
    files: Vec<AttachmentFile>,
}

impl SessionAttachments {
    pub(crate) fn retain_queue_files(
        &self,
        consumer: &str,
        project: &str,
        session: &SessionKey,
        attempt: Uuid,
    ) -> Result<QueuedFiles, RuntimeError> {
        let mut active = self.0.active.lock().unwrap();
        let live = active
            .get_mut(&attempt)
            .filter(|live| live.consumer == consumer)
            .ok_or(RuntimeError::AddressDenied)?;
        let mut record = self.read(attempt)?;
        Self::exact(&record, project)?;
        if !matches!(&record.intent.target, SendTarget::Existing{session:key} if key==session)
            || !matches!(record.phase, Phase::Staging)
            || record.instance != self.0.instance
            || !record.received.iter().all(|v| *v)
            || !live.receiving.is_empty()
        {
            return Err(failure("attachment_incomplete"));
        }
        self.scope_current(&record)?;
        self.files_current(attempt, &record, live)?;
        record.phase = Phase::Dispatching;
        self.write(attempt, &record)?;
        live.consumer = format!("queue:{}", Uuid::new_v4());
        live.parts.clear();
        Ok(QueuedFiles {
            claim: Arc::new(Claim {
                owner: self.clone(),
                attempt,
            }),
            project: project.into(),
            consumer: live.consumer.clone(),
            files: record.intent.files,
        })
    }
}

impl QueuedFiles {
    pub(crate) fn len(&self) -> usize {
        self.files.len()
    }
    pub(crate) fn attempt(&self) -> Uuid {
        self.claim.attempt
    }
    pub(crate) fn validate(&self) -> Result<(), RuntimeError> {
        let owner = &self.claim.owner;
        let active = owner.0.active.lock().unwrap();
        let live = active
            .get(&self.attempt())
            .filter(|live| live.consumer == self.consumer)
            .ok_or(RuntimeError::AddressDenied)?;
        let record = owner.read(self.attempt())?;
        owner.scope_current(&record)?;
        owner.files_current(self.attempt(), &record, live)
    }
    // A definitive refusal of an injection returns custody to the row.
    // Unknown delivery keeps the claim until an explicit retry or deletion.
    pub(crate) fn release_injection(
        &self,
        session: &SessionKey,
        turn: &str,
    ) -> Result<(), RuntimeError> {
        let owner = &self.claim.owner;
        let _active = owner.0.active.lock().unwrap();
        let mut record = owner.read(self.attempt())?;
        if !matches!(&record.phase, Phase::Claimed{session:key,turn:id} if key==session && id==turn)
        {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        record.phase = Phase::Dispatching;
        owner.write(self.attempt(), &record)
    }
    pub(crate) fn claim(
        &self,
        session: &SessionKey,
        turn: &str,
        retry: bool,
    ) -> Result<(), svode_agents::AgentRuntimeError> {
        self.claim
            .admit(session, turn, retry.then_some(self.consumer.as_str()))
    }
    pub(crate) fn part(&self, slot: usize, name: String) -> Result<PromptPart, RuntimeError> {
        let file = self
            .files
            .get(slot)
            .filter(|file| file.name == name)
            .ok_or(failure("attachment_invalid"))?;
        Ok(PromptPart::File {
            path: self.claim.owner.file(self.claim.attempt, slot, &file.name),
            name,
        })
    }
    pub(crate) fn complete(&self, session: &SessionKey, turn: &str) {
        let session_id = svode_core::agent_adapters::AgentId::parse(&session.agent)
            .map(|id| catalog_session_id(&id, session))
            .unwrap_or_default();
        let _ = self.claim.owner.finish(
            self.claim.attempt,
            Ok(SendOutcome::Accepted {
                session: session.clone(),
                turn_id: turn.into(),
                session_id,
            }),
        );
    }
    pub(crate) fn uncertain(&self) -> bool {
        !self
            .claim
            .owner
            .read(self.claim.attempt)
            .is_ok_and(|record| matches!(record.phase, Phase::Dispatching))
    }
}
impl Drop for QueuedFiles {
    fn drop(&mut self) {
        let owner = &self.claim.owner;
        let _ = owner.cancel(&self.consumer, &self.project, self.claim.attempt);
        owner.0.active.lock().unwrap().remove(&self.claim.attempt);
    }
}

pub(crate) struct Claim {
    owner: SessionAttachments,
    attempt: Uuid,
}
impl PromptAdmission for Claim {
    fn claim(
        &self,
        session: &SessionKey,
        turn: &str,
    ) -> Result<(), svode_agents::AgentRuntimeError> {
        self.admit(session, turn, None)
    }
}
impl Claim {
    fn admit(
        &self,
        session: &SessionKey,
        turn: &str,
        retry_consumer: Option<&str>,
    ) -> Result<(), svode_agents::AgentRuntimeError> {
        let error = |_| svode_agents::AgentRuntimeError::SessionOrigin {
            message: "Cannot retain session attachment custody".into(),
        };
        let active = self.owner.0.active.lock().unwrap();
        let mut record = self.owner.read(self.attempt).map_err(error)?;
        // An uncertain queue row can be explicitly retried with the
        // original files. Only its live queue owner can make this claim.
        let retry = matches!(&record.phase, Phase::Claimed{session:key,..} if key==session)
            && active
                .get(&self.attempt)
                .is_some_and(|live| retry_consumer == Some(live.consumer.as_str()));
        if (!matches!(record.phase, Phase::Dispatching) && !retry)
            || matches!(&record.intent.target, SendTarget::Existing { session: expected } if expected != session)
            || matches!(&record.intent.target, SendTarget::New { agent, .. } if *agent != session.agent)
        {
            return Err(error(RuntimeError::AddressDenied));
        }
        // Launch/attach may await provider calls. Re-check the registered
        // target and staged source at the actual prompt admission boundary.
        self.owner.scope_current(&record).map_err(error)?;
        let live = active
            .get(&self.attempt)
            .ok_or_else(|| error(RuntimeError::AddressDenied))?;
        self.owner
            .files_current(self.attempt, &record, live)
            .map_err(error)?;
        record.phase = Phase::Claimed {
            session: session.clone(),
            turn: turn.into(),
        };
        record.intent.parts.clear();
        record.intent.settings.clear();
        record.intent.hold = None;
        record.intent.mark = None;
        record.uploads.clear();
        record.received.clear();
        self.owner.write(self.attempt, &record).map_err(error)
    }
}

operations! {
    capability SessionAttachments;
    trait SessionAttachmentOperations {
        Prepare => session_attachments_prepare(project_path: String, attempt: Uuid, intent: SendIntent)
            -> PreparedSend, RuntimeError; Project, Read; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Send => session_attachments_send(project_path: String, attempt: Uuid)
            -> SendOutcome, RuntimeError; Project, Create; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Cancel => session_attachments_cancel(project_path: String, attempt: Uuid)
            -> (), RuntimeError; Project, Read; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Check => session_attachments_check(project_path: String, attempt: Uuid)
            -> SendOutcome, RuntimeError; Project, Read; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Describe => session_attachments_describe(project_path: String, session: SessionKey, reference: String)
            -> SessionAttachmentDescriptor, RuntimeError; Project, Read; |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
    }
}
pub trait SessionAttachmentHost: AgentHost {
    fn attachment_consumer(&self) -> &str;
}
pub fn project_id(
    host: &crate::identity::RuntimeHost,
    project: &Path,
) -> Result<String, RuntimeError> {
    Ok(registry::find_by_path(host.config_dir(), project)
        .map_err(AppError::from)?
        .id)
}
impl<T: SessionAttachmentHost> SessionAttachmentOperations for T {
    async fn session_attachments_prepare(
        &self,
        project_path: String,
        attempt: Uuid,
        intent: SendIntent,
    ) -> Result<PreparedSend, RuntimeError> {
        let project = fs::canonicalize(&project_path).map_err(|_| RuntimeError::AddressDenied)?;
        let scope = match &intent.target {
            SendTarget::Existing { session } => {
                self.authorize_session(session, Some(&project_path)).await?;
                None
            }
            SendTarget::New { space_id, .. } => Some(
                svode_core::page::resolve_space_target(&project, space_id.as_deref())
                    .map_err(AppError::from)?
                    .space_path,
            ),
        };
        let id = project_id(self.identity_host(), &project)?;
        self.identity_host().session_attachments().prepare(
            self.attachment_consumer(),
            id,
            project,
            scope,
            attempt,
            intent,
        )
    }
    async fn session_attachments_send(
        &self,
        project_path: String,
        attempt: Uuid,
    ) -> Result<SendOutcome, RuntimeError> {
        let project = fs::canonicalize(&project_path).map_err(|_| RuntimeError::AddressDenied)?;
        let id = project_id(self.identity_host(), &project)?;
        let owner = self.identity_host().session_attachments();
        let (record, claim) = owner.dispatch(self.attachment_consumer(), &id, attempt)?;
        let result = Box::pin(dispatch_attachment_prompt(
            self,
            &project_path,
            project,
            attempt,
            record,
            claim,
        ))
        .await;
        owner.finish(attempt, result)
    }
    async fn session_attachments_cancel(
        &self,
        project_path: String,
        attempt: Uuid,
    ) -> Result<(), RuntimeError> {
        let id = project_id(self.identity_host(), Path::new(&project_path))?;
        self.identity_host()
            .session_attachments()
            .cancel(self.attachment_consumer(), &id, attempt)
    }
    async fn session_attachments_check(
        &self,
        project_path: String,
        attempt: Uuid,
    ) -> Result<SendOutcome, RuntimeError> {
        let id = project_id(self.identity_host(), Path::new(&project_path))?;
        self.identity_host()
            .session_attachments()
            .check(&id, attempt)
    }
    async fn session_attachments_describe(
        &self,
        project_path: String,
        session: SessionKey,
        reference: String,
    ) -> Result<SessionAttachmentDescriptor, RuntimeError> {
        // Retained custody is exact session/project authority independently
        // of a live provider writer. Other session operations stay unchanged.
        let id = project_id(self.identity_host(), Path::new(&project_path))?;
        let owner = self.identity_host().session_attachments();
        let path = owner.resolve(&id, &session, &reference)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(RuntimeError::AddressDenied)?
            .to_owned();
        let size_bytes = fs::metadata(&path).map_err(disk_error)?.len();
        Ok(SessionAttachmentDescriptor {
            reference,
            name,
            size_bytes,
        })
    }
}
async fn dispatch_attachment_prompt(
    host: &impl SessionAttachmentHost,
    project_path: &str,
    project: PathBuf,
    attempt: Uuid,
    record: Record,
    claim: Arc<Claim>,
) -> Result<SendOutcome, RuntimeError> {
    if project != record.project_path {
        return Err(RuntimeError::AddressDenied);
    }
    let owner = host.identity_host().session_attachments();
    let mut prompt = Vec::with_capacity(record.intent.parts.len());
    for part in record.intent.parts {
        match part {
            SendPart::Text { text } => prompt.push(PromptPart::Text { text }),
            SendPart::File { path, name } => prompt.extend(
                host.resolve_prompt(vec![PromptPart::File { path, name }], Some(&project))?,
            ),
            SendPart::Device { slot, name } => prompt.push(PromptPart::File {
                path: owner.file(attempt, slot, &record.intent.files[slot].name),
                name,
            }),
        }
    }
    let mark = record.intent.mark;
    match record.intent.target {
        SendTarget::Existing { session } => {
            host.authorize_session(&session, Some(project_path)).await?;
            let turn_id = prompt_resolved(
                host,
                &session,
                Some(&project),
                &prompt,
                mark,
                Some(claim.as_ref()),
            )
            .await?;
            let source = svode_core::agent_adapters::AgentId::parse(&session.agent)
                .map_err(|_| RuntimeError::AddressDenied)?;
            Ok(SendOutcome::Accepted {
                session_id: catalog_session_id(&source, &session),
                session,
                turn_id,
            })
        }
        SendTarget::New { agent, space_id } => {
            let cwd = svode_core::page::resolve_space_target(&project, space_id.as_deref())
                .map_err(AppError::from)?
                .space_path;
            if record.scope_path.as_ref() != Some(&cwd) {
                return Err(RuntimeError::AddressDenied);
            }
            let admitted_project = host.session_project(&cwd, Some(&project)).await?;
            if admitted_project.as_ref() != Some(&project) {
                return Err(RuntimeError::AddressDenied);
            }
            match start_resolved(
                host,
                &agent,
                &cwd,
                &record.intent.settings,
                &prompt,
                record.intent.hold,
                mark,
                Some(project),
                Some(claim),
            )
            .await?
            {
                StartedSession::Started {
                    session,
                    session_id,
                    turn_id,
                } => Ok(SendOutcome::Accepted {
                    session_id,
                    session,
                    turn_id,
                }),
                StartedSession::Unavailable { .. } => Ok(SendOutcome::NotSent {
                    reason: "agent_unavailable".into(),
                }),
            }
        }
    }
}

impl SessionAttachments {
    /// The authoritative session stream projects durable attachment refs on
    /// live items and replay. Native provider paths are never client sources.
    pub fn project_history(
        &self,
        project: &str,
        session: &SessionKey,
        value: &mut serde_json::Value,
    ) {
        fn uri_path(uri: &str) -> Option<PathBuf> {
            url::Url::parse(uri).ok()?.to_file_path().ok()
        }
        fn parts(
            owner: &SessionAttachments,
            project: &str,
            session: &SessionKey,
            text: &str,
            turn: Option<&str>,
        ) -> Option<Vec<serde_json::Value>> {
            static LINKS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"\[@([^\]\n]+)\]\((file://[^)\s]+)\)").unwrap()
            });
            let mut start = 0;
            let mut segments = Vec::new();
            for m in LINKS.captures_iter(text) {
                let Some(reference) = uri_path(&m[2])
                    .and_then(|path| owner.history_reference(project, session, &path))
                else {
                    continue;
                };
                let _ = owner.confirm_history(project, session, &reference, turn);
                let matched = m.get(0).unwrap();
                if matched.start() > start {
                    segments.push(
                        serde_json::json!({"type":"text", "text":&text[start..matched.start()]}),
                    );
                }
                segments.push(serde_json::json!({"type":"link", "uri":reference, "name":&m[1]}));
                start = matched.end();
            }
            if start == 0 {
                return None;
            }
            if start < text.len() {
                segments.push(serde_json::json!({"type":"text", "text":&text[start..]}));
            }
            Some(segments)
        }
        fn item(
            owner: &SessionAttachments,
            project: &str,
            session: &SessionKey,
            value: &mut serde_json::Value,
        ) {
            if value["kind"] != "user_message" {
                return;
            }
            let turn_id = value["turnId"].as_str().map(str::to_owned);
            let turn = turn_id.as_deref();
            if let Some(segments) = value["segments"].as_array()
                && !segments.is_empty()
            {
                let mut result = Vec::new();
                for mut segment in segments.iter().cloned() {
                    if let Some(uri) = segment["uri"].as_str() {
                        if let Some(reference) = uri_path(uri)
                            .and_then(|path| owner.history_reference(project, session, &path))
                        {
                            let _ = owner.confirm_history(project, session, &reference, turn);
                            segment["uri"] = serde_json::json!(reference);
                        } else if uri.starts_with("svode-session-attachment:")
                            && owner.reference_path(project, session, uri).is_err()
                        {
                            segment["uri"] = serde_json::Value::Null;
                        }
                    }
                    if let Some(s) = segment["text"]
                        .as_str()
                        .and_then(|text| parts(owner, project, session, text, turn))
                    {
                        result.extend(s);
                    } else {
                        result.push(segment);
                    }
                }
                value["segments"] = serde_json::Value::Array(result);
            } else if let Some(s) = value["summary"]
                .as_str()
                .and_then(|text| parts(owner, project, session, text, turn))
            {
                value["segments"] = serde_json::Value::Array(s);
            }
        }
        if let Some(items) = value
            .get_mut("items")
            .and_then(serde_json::Value::as_array_mut)
        {
            for entry in items {
                item(self, project, session, entry);
            }
        } else if value["change"] == "item" {
            item(self, project, session, &mut value["value"]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_agents::identity::IdentityNamespace;

    fn owner(root: &Path) -> SessionAttachments {
        let config_dir = root.canonicalize().unwrap();
        let project = config_dir.join("project");
        fs::create_dir_all(&project).unwrap();
        if registry::find_by_path(&config_dir, &project).is_err() {
            registry::add(&config_dir, "project", project.to_str().unwrap()).unwrap();
        }
        SessionAttachments(Arc::new(Store {
            queues: Default::default(),
            root: config_dir
                .join("session-attachments")
                .join("machine")
                .join("participant"),
            config_dir,
            instance: Uuid::new_v4(),
            active: Mutex::new(HashMap::new()),
        }))
    }
    fn session(id: &str) -> SessionKey {
        SessionKey {
            agent: "codex".into(),
            namespace: IdentityNamespace::Acp,
            session_id: id.into(),
        }
    }
    fn intent(session: SessionKey) -> SendIntent {
        SendIntent {
            target: SendTarget::Existing { session },
            parts: vec![
                SendPart::Text {
                    text: "Compare ".into(),
                },
                SendPart::Device {
                    slot: 0,
                    name: "a.txt".into(),
                },
                SendPart::Device {
                    slot: 1,
                    name: "b.png".into(),
                },
            ],
            files: vec![
                AttachmentFile {
                    name: "a.txt".into(),
                    size_bytes: 3,
                },
                AttachmentFile {
                    name: "b.png".into(),
                    size_bytes: 4,
                },
            ],
            settings: vec![],
            hold: None,
            mark: None,
        }
    }
    fn prepare(owner: &SessionAttachments, attempt: Uuid) -> PreparedSend {
        owner
            .prepare(
                "consumer",
                "project".into(),
                owner.0.config_dir.join("project"),
                None,
                attempt,
                intent(session("s1")),
            )
            .unwrap()
    }
    fn receive(owner: &SessionAttachments, token: &str, payload: &[u8]) {
        let (mut slot, spec, _) = owner
            .reserve("consumer", "project", token, payload.len() as u64)
            .unwrap();
        let path = owner.file(slot.attempt, slot.slot, &spec.name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let partial = path.with_extension("part");
        fs::write(&partial, payload).unwrap();
        slot.commit(&partial, &path).unwrap();
    }

    #[test]
    fn queue_attachment_claim_requires_explicit_retry_after_unconfirmed_injection() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = owner(tmp.path());
        let attempt = Uuid::new_v4();
        let staged = prepare(&storage, attempt);
        receive(&storage, &staged.upload_tokens[0], b"abc");
        receive(&storage, &staged.upload_tokens[1], b"data");
        let key = session("s1");
        let files = storage
            .retain_queue_files("consumer", "project", &key, attempt)
            .unwrap();
        files.validate().unwrap();
        files.claim(&key, "refused", false).unwrap();
        files.release_injection(&key, "refused").unwrap();
        files.validate().unwrap();
        files.claim(&key, "unconfirmed", false).unwrap();
        assert!(files.claim(&key, "duplicate", false).is_err());
        assert!(files.claim(&session("s2"), "other", true).is_err());
        files.claim(&key, "retry", true).unwrap();
        files.complete(&key, "retry");
        drop(files);
        assert!(
            matches!(storage.check("project",attempt).unwrap(),SendOutcome::Accepted{turn_id,..} if turn_id=="retry")
        );
    }

    #[test]
    fn queue_custody_is_live_only_and_refuses_a_lost_file() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = owner(tmp.path());
        let attempt = Uuid::new_v4();
        let staged = prepare(&storage, attempt);
        assert!(
            !fs::read_to_string(storage.record(attempt))
                .unwrap()
                .contains("Compare")
        );
        receive(&storage, &staged.upload_tokens[0], b"abc");
        assert!(
            storage
                .retain_queue_files("consumer", "project", &session("s1"), attempt)
                .is_err()
        );
        receive(&storage, &staged.upload_tokens[1], b"data");
        assert!(
            storage
                .retain_queue_files("consumer", "project", &session("other"), attempt)
                .is_err()
        );
        let files = storage
            .retain_queue_files("consumer", "project", &session("s1"), attempt)
            .unwrap();
        storage.release_consumer("consumer");
        assert!(storage.file(attempt, 0, "a.txt").exists());
        assert!(files.part(0, "b.png".into()).is_err());
        assert!(files.part(2, "a.txt".into()).is_err());
        assert!(
            !fs::read_to_string(storage.record(attempt))
                .unwrap()
                .contains("Compare")
        );
        fs::remove_file(storage.file(attempt, 1, "b.png")).unwrap();
        assert!(files.claim(&session("s1"), "turn", false).is_err());
        drop(files);
        assert!(!storage.file(attempt, 0, "a.txt").exists());
        assert!(matches!(
            storage.check("project", attempt).unwrap(),
            SendOutcome::NotSent { .. }
        ));
    }

    #[test]
    fn attachment_check_fences_a_late_prepare_and_holds_live_other_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let one = owner(tmp.path());
        let two = owner(tmp.path());
        let attempt = Uuid::new_v4();
        assert!(matches!(
            two.check("project", attempt).unwrap(),
            SendOutcome::NotSent { .. }
        ));
        assert!(matches!(
            one.prepare(
                "consumer",
                "project".into(),
                PathBuf::from("/project"),
                None,
                attempt,
                intent(session("s1"))
            ),
            Err(RuntimeError::OperationKeyMismatch)
        ));
        assert!(two.check("other", attempt).is_err());
        let active = Uuid::new_v4();
        let pending = prepare(&one, active);
        receive(&one, &pending.upload_tokens[0], b"abc");
        // On Unix a forked child can keep the same open file description.
        #[cfg(unix)]
        let inherited_attempt = one.0.active.lock().unwrap()[&active]
            ._lock
            .try_clone()
            .unwrap();
        assert!(matches!(
            two.check("project", active).unwrap(),
            SendOutcome::Pending
        ));
        assert!(one.file(active, 0, "a.txt").is_file());
        // A live directory/lock without its first manifest cannot prove NotSent.
        let writing = Uuid::new_v4();
        fs::create_dir(one.dir(writing)).unwrap();
        let lock = one.attempt_lock(writing).unwrap().unwrap();
        assert!(matches!(
            two.check("project", writing).unwrap(),
            SendOutcome::Pending
        ));
        drop(lock);
        assert!(matches!(
            two.check("project", writing).unwrap(),
            SendOutcome::NotSent { .. }
        ));
        // A malformed durable record is not evidence of non-admission.
        let malformed = Uuid::new_v4();
        fs::create_dir(one.dir(malformed)).unwrap();
        fs::write(one.record(malformed), b"invalid").unwrap();
        assert!(two.check("project", malformed).is_err());
        drop(one);
        two.recover_interrupted();
        let outcome = two.check("project", active).unwrap();
        assert!(
            matches!(
                &outcome,
                SendOutcome::NotSent { reason } if reason == "attachment_transfer_interrupted"
            ),
            "expected the abandoned attempt to be recovered, got {outcome:?}"
        );
        assert!(!two.file(active, 0, "a.txt").exists());
        #[cfg(unix)]
        drop(inherited_attempt);
    }

    #[test]
    fn attachment_claim_preserves_exact_session_and_replay_across_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let one = owner(tmp.path());
        let attempt = Uuid::new_v4();
        let pending = prepare(&one, attempt);
        assert!(
            one.reserve("foreign", "project", &pending.upload_tokens[0], 3)
                .is_err()
        );
        assert!(
            one.reserve("consumer", "other", &pending.upload_tokens[0], 3)
                .is_err()
        );
        receive(&one, &pending.upload_tokens[0], b"abc");
        assert!(one.dispatch("consumer", "project", attempt).is_err());
        receive(&one, &pending.upload_tokens[1], b"data");
        let (_, claim) = one.dispatch("consumer", "project", attempt).unwrap();
        assert!(claim.claim(&session("wrong"), "turn").is_err());
        claim.claim(&session("s1"), "turn").unwrap();
        one.cancel("consumer", "project", attempt).unwrap();
        one.release_consumer("consumer");
        assert!(one.file(attempt, 0, "a.txt").exists());
        let accepted = SendOutcome::Accepted {
            session: session("s1"),
            session_id: "cat".into(),
            turn_id: "turn".into(),
        };
        one.finish(attempt, Ok(accepted)).unwrap();
        drop(claim);
        drop(one);
        let two = owner(tmp.path());
        assert!(
            matches!(two.check("project",attempt).unwrap(),SendOutcome::Accepted{turn_id,..} if turn_id=="turn")
        );
        assert!(two.check("other", attempt).is_err());
        let path = two.file(attempt, 0, "a.txt");
        let uri = url::Url::from_file_path(&path).unwrap().to_string();
        let reference = two
            .history_reference("project", &session("s1"), &path)
            .unwrap();
        let mut replay = serde_json::json!({"items":[{"kind":"user_message","segments":[],"summary":format!("Read [@a.txt]({uri}) now")}]});
        two.project_history("project", &session("s1"), &mut replay);
        assert_eq!(replay["items"][0]["segments"][1]["uri"], reference);
        assert_eq!(
            fs::read(two.resolve("project", &session("s1"), &reference).unwrap()).unwrap(),
            b"abc"
        );
        assert!(
            two.resolve("project", &session("wrong"), &reference)
                .is_err()
        );
        assert!(two.resolve("other", &session("s1"), &reference).is_err());
        two.delete_session("project", &session("wrong")).unwrap();
        assert!(path.exists());
        two.delete_session("project", &session("s1")).unwrap();
        assert!(!path.exists());
        assert_eq!(
            two.history_reference("project", &session("s1"), &path),
            Some(reference)
        );
        assert!(matches!(
            two.check("project", attempt).unwrap(),
            SendOutcome::Accepted { .. }
        ));
    }

    #[test]
    fn attachment_unknown_claim_survives_disconnect_restart_and_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let one = owner(tmp.path());
        let attempt = Uuid::new_v4();
        let prepared = prepare(&one, attempt);
        receive(&one, &prepared.upload_tokens[0], b"abc");
        receive(&one, &prepared.upload_tokens[1], b"data");
        let (_, claim) = one.dispatch("consumer", "project", attempt).unwrap();
        claim.claim(&session("s1"), "turn").unwrap();
        one.cancel("consumer", "project", attempt).unwrap();
        one.release_consumer("consumer");
        drop(claim);
        drop(one);
        let two = owner(tmp.path());
        two.recover_interrupted();
        assert!(matches!(
            two.check("project", attempt).unwrap(),
            SendOutcome::Unknown
        ));
        assert!(two.file(attempt, 0, "a.txt").is_file());
        let uri = url::Url::from_file_path(two.file(attempt, 0, "a.txt"))
            .unwrap()
            .to_string();
        let mut foreign = serde_json::json!({"items":[{"kind":"user_message","turnId":"another-turn","segments":[{"type":"link","uri":uri,"name":"a.txt"}]}]});
        two.project_history("project", &session("wrong"), &mut foreign);
        assert!(matches!(
            two.check("project", attempt).unwrap(),
            SendOutcome::Unknown
        ));
        two.project_history("project", &session("s1"), &mut foreign);
        assert!(matches!(
            two.check("project", attempt).unwrap(),
            SendOutcome::Unknown
        ));
        let mut exact = serde_json::json!({"items":[{"kind":"user_message","turnId":"turn","segments":[{"type":"link","uri":uri,"name":"a.txt"}]}]});
        two.project_history("project", &session("s1"), &mut exact);
        assert!(matches!(
            two.check("project", attempt).unwrap(),
            SendOutcome::Accepted { .. }
        ));
        assert!(matches!(
            two.prepare(
                "consumer",
                "project".into(),
                PathBuf::from("/project"),
                None,
                attempt,
                intent(session("s1"))
            ),
            Err(RuntimeError::OperationKeyMismatch)
        ));
    }

    #[test]
    fn attachment_final_claim_checks_registered_space_and_staged_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let one = owner(tmp.path());
        let project = one.0.config_dir.join("project");
        svode_core::project::scaffold::scaffold(
            &project,
            "Fixture",
            "",
            "",
            svode_core::project::scaffold::Storage::Own,
        )
        .unwrap();
        let child = project.join("notes");
        svode_core::project::scaffold::scaffold(
            &child,
            "Notes",
            "",
            "",
            svode_core::project::scaffold::Storage::Inherited,
        )
        .unwrap();
        let child_id =
            svode_core::project::scaffold::connect_child(&project, "notes", "notes", "", None)
                .unwrap()
                .id;
        let attempt = Uuid::new_v4();
        let mut send = intent(session("s1"));
        send.target = SendTarget::New {
            agent: "codex".into(),
            space_id: Some(child_id),
        };
        let pending = one
            .prepare(
                "consumer",
                "project".into(),
                project.clone(),
                Some(child),
                attempt,
                send,
            )
            .unwrap();
        receive(&one, &pending.upload_tokens[0], b"abc");
        receive(&one, &pending.upload_tokens[1], b"data");
        let (_, claim) = one.dispatch("consumer", "project", attempt).unwrap();
        let mut config = svode_core::space_config::read(&project).unwrap();
        config.spaces = Some(vec![]);
        svode_core::space_config::write(&project, &config).unwrap();
        assert!(claim.claim(&session("s1"), "turn").is_err());
        assert!(matches!(
            one.finish(attempt, Err(RuntimeError::AddressDenied))
                .unwrap(),
            SendOutcome::NotSent { .. }
        ));
        assert!(!one.file(attempt, 0, "a.txt").exists());
        let changed = Uuid::new_v4();
        let pending = prepare(&one, changed);
        receive(&one, &pending.upload_tokens[0], b"abc");
        receive(&one, &pending.upload_tokens[1], b"data");
        let (_, claim) = one.dispatch("consumer", "project", changed).unwrap();
        let file = one.file(changed, 0, "a.txt");
        let replacement = file.with_extension("replacement");
        fs::write(&replacement, b"xyz").unwrap();
        fs::rename(replacement, &file).unwrap();
        assert!(claim.claim(&session("s1"), "turn").is_err());
        assert!(matches!(
            one.finish(changed, Err(RuntimeError::AddressDenied))
                .unwrap(),
            SendOutcome::NotSent { .. }
        ));
    }

    #[test]
    fn attachment_cancel_cleans_batch_and_prevents_partial_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let one = owner(tmp.path());
        let attempt = Uuid::new_v4();
        let prepared = prepare(&one, attempt);
        receive(&one, &prepared.upload_tokens[0], b"abc");
        let (receiving, _, cancel) = one
            .reserve("consumer", "project", &prepared.upload_tokens[1], 4)
            .unwrap();
        one.cancel("consumer", "other", attempt).unwrap_err();
        one.cancel("consumer", "project", attempt).unwrap();
        assert!(*cancel.borrow());
        drop(receiving);
        assert!(!one.file(attempt, 0, "a.txt").exists());
        assert!(one.dispatch("consumer", "project", attempt).is_err());
        assert!(matches!(
            one.check("project", attempt).unwrap(),
            SendOutcome::NotSent { .. }
        ));
    }
}
