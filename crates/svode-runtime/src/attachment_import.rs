//! The shared owner of a managed import's admitted destination and staged
//! bytes. The core publishes the existing transaction; the runtime owns its
//! connection/consumer lifetime and the host effects.
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::SystemTime;

use serde::Serialize;
use svode_core::attachments::import::{
    ImportRuntime, ManagedImportDelivery, ManagedImportResult, ManagedImportSourceInfo,
    MutationOrigin, execute_managed_import_cancellable, inspect_import_source, plan_managed_import,
    resolve_managed_import_destination, validate_import_file_name,
};
use svode_core::git::path::{RootMode, normalize_repo_relative};
use svode_core::git::state::GitRuntime;
use svode_core::page::PageError;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::sync::watch;

use crate::channel::{ByteStream, TransferLifetime};
use crate::error::AppError;
use crate::pages::operations_host::{PageHost, PagePathChange};
use crate::registry::operations;
use crate::signals::{
    AttachmentChange, AttachmentInvalidationKind, AttachmentsInvalidation,
    AttachmentsInvalidationPayload, Signal,
};
use crate::{Address, RuntimeError};

operations! {
    capability AttachmentImport;
    trait AttachmentImportOperations {
        Prepare => attachments_import_prepare(project_path: String, space_id: Option<String>, content_path: String, file_name: String, size_bytes: u64)
            -> PreparedImport, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Publish => attachments_import_file(project_path: String, space_id: Option<String>, content_path: String, upload_token: String)
            -> ManagedImportResult, RuntimeError; Project, Create;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Cancel => attachments_import_cancel(project_path: String, upload_token: String)
            -> (), RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
    }
}

// Transfer memory is credit bounded by R2. Disk staging is capped by the
// declared file length, and only a bounded number of objects can be held
// by one consumer. Native managed imports retain their existing file size
// policy; there is no new in-memory or JSON size limit.
const MAX_PENDING_IMPORTS: usize = 8;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedImport {
    pub upload_token: String,
}

struct Intent {
    consumer: String,
    project: PathBuf,
    space_id: Option<String>,
    space_path: PathBuf,
    content_path: String,
    requested_content: String,
    identity: same_file::Handle,
    name: String,
    size: u64,
    cancelled: watch::Sender<bool>,
}
impl Intent {
    fn admits(&self, consumer: &str, project: &Path) -> bool {
        self.consumer == consumer && self.project == project
    }
    fn cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }
    async fn cancellation(&self) {
        let mut flag = self.cancelled.subscribe();
        let _ = flag.wait_for(|cancelled| *cancelled).await;
    }
    fn exact_owner_current(&self) -> Result<(), PageError> {
        let current =
            svode_core::page::resolve_space_target(&self.project, self.space_id.as_deref())?;
        let file = self.space_path.join(&self.content_path);
        if current.space_path != self.space_path
            || !fs::canonicalize(&file).is_ok_and(|canonical| canonical == file)
            || !same_file::Handle::from_path(&file).is_ok_and(|identity| identity == self.identity)
        {
            return Err(PageError::SourceStale {
                path: self.content_path.clone(),
            });
        }
        Ok(())
    }
    async fn confirm(
        &self,
        index: &svode_core::index::state::IndexRuntimeState,
    ) -> Result<(), RuntimeError> {
        if self.cancelled() {
            return Err(cancelled_error());
        }
        let current = resolve_managed_import_destination(
            index,
            &self.project,
            self.space_id.as_deref(),
            &self.content_path,
        )
        .await
        .map_err(import_error)?;
        if current.space_path != self.space_path
            || current.content_path != self.content_path
            || same_file::Handle::from_path(current.space_path.join(&current.content_path))
                .map_err(|_| stale())?
                != self.identity
        {
            return Err(stale());
        }
        Ok(())
    }
}

struct Staged {
    _dir: tempfile::TempDir,
    path: PathBuf,
    lifetime: Option<TransferLifetime>,
}
impl Staged {
    fn disconnected(&self) -> bool {
        self.lifetime
            .as_ref()
            .is_some_and(TransferLifetime::disconnected)
    }
}
enum Phase {
    Prepared,
    Receiving,
    Ready(Staged),
    Publishing,
}
struct Entry {
    intent: Arc<Intent>,
    phase: Phase,
}

/// One placement-owned registry. Standalone has one registry per authenticated
/// channel; embedded shares a window-labelled registry. No token crosses copies
/// or can be interpreted as a path.
#[derive(Default)]
pub struct AttachmentImports {
    entries: Mutex<HashMap<String, Entry>>,
}
impl AttachmentImports {
    fn prepare(&self, intent: Intent) -> Result<PreparedImport, RuntimeError> {
        let mut entries = self.entries.lock().unwrap();
        if entries
            .values()
            .filter(|entry| entry.intent.consumer == intent.consumer)
            .count()
            >= MAX_PENDING_IMPORTS
        {
            return Err(RuntimeError::TransportBusy);
        }
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        entries.insert(
            token.clone(),
            Entry {
                intent: Arc::new(intent),
                phase: Phase::Prepared,
            },
        );
        Ok(PreparedImport {
            upload_token: token,
        })
    }
    fn start_receive<'a>(
        &'a self,
        consumer: &str,
        project: &Path,
        token: &str,
        length: u64,
    ) -> Result<Reservation<'a>, RuntimeError> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries
            .get_mut(token)
            .filter(|entry| {
                entry.intent.admits(consumer, project) && matches!(entry.phase, Phase::Prepared)
            })
            .ok_or(RuntimeError::AddressDenied)?;
        if entry.intent.size != length || entry.intent.cancelled() {
            return Err(RuntimeError::AddressDenied);
        }
        entry.phase = Phase::Receiving;
        Ok(Reservation {
            state: self,
            token: token.to_owned(),
            intent: entry.intent.clone(),
            retain: false,
        })
    }
    pub async fn receive(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
        index: &svode_core::index::state::IndexRuntimeState,
        mut bytes: ByteStream,
    ) -> Result<(), RuntimeError> {
        let length = bytes.length().ok_or(RuntimeError::AddressDenied)?;
        let mut reservation = self.start_receive(consumer, project, token, length)?;
        reservation.intent.confirm(index).await?;
        let lifetime = bytes.lifetime();
        let (dir, path, mut file) = stage_file().await?;
        let mut written = 0u64;
        loop {
            let next = tokio::select! {
                _=reservation.intent.cancellation()=>return Err(cancelled_error()),
                result=bytes.read_unconfirmed()=>result.map_err(|_|cancelled_error())?,
            };
            let Some((part, credit)) = next else { break };
            written = written
                .checked_add(part.len() as u64)
                .filter(|n| *n <= length)
                .ok_or(RuntimeError::AddressDenied)?;
            file.write_all(&part).await.map_err(stage_error)?;
            credit.confirm();
        }
        if written != length || lifetime.disconnected() || reservation.intent.cancelled() {
            return Err(cancelled_error());
        }
        file.sync_all().await.map_err(stage_error)?;
        drop(file);
        reservation.ready(Staged {
            _dir: dir,
            path,
            lifetime: Some(lifetime),
        })
    }

    pub async fn receive_native(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
        source: DeviceImportSource,
    ) -> Result<(), RuntimeError> {
        let length = source.info.size_bytes;
        let proof = source.proof.clone();
        let mut reservation = self.start_receive(consumer, project, token, length)?;
        reservation
            .intent
            .exact_owner_current()
            .map_err(import_error)?;
        let (dir, path, mut file) = stage_file().await?;
        let mut reader = source.reader();
        let copied = tokio::select! {
            _=reservation.intent.cancellation()=>return Err(cancelled_error()),
            result=tokio::io::copy(&mut reader,&mut file)=>result.map_err(stage_error)?,
        };
        if copied != length || !proof.valid() || reservation.intent.cancelled() {
            return Err(stale());
        }
        file.sync_all().await.map_err(stage_error)?;
        drop(file);
        reservation.ready(Staged {
            _dir: dir,
            path,
            lifetime: None,
        })
    }

    fn start_publish<'a>(
        &'a self,
        consumer: &str,
        project: &Path,
        space_id: Option<&str>,
        content: &str,
        token: &str,
    ) -> Result<(Reservation<'a>, Staged), RuntimeError> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries
            .get_mut(token)
            .filter(|entry| {
                entry.intent.admits(consumer, project)
                    && entry.intent.space_id.as_deref() == space_id
                    && entry.intent.requested_content == content
                    && !entry.intent.cancelled()
                    && matches!(entry.phase, Phase::Ready(_))
            })
            .ok_or(RuntimeError::AddressDenied)?;
        let Phase::Ready(staged) = std::mem::replace(&mut entry.phase, Phase::Publishing) else {
            unreachable!()
        };
        Ok((
            Reservation {
                state: self,
                token: token.to_owned(),
                intent: entry.intent.clone(),
                retain: false,
            },
            staged,
        ))
    }
    pub fn cancel(&self, consumer: &str, project: &Path, token: &str) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries
            .get(token)
            .filter(|entry| entry.intent.admits(consumer, project))
        {
            entry.intent.cancelled.send_replace(true);
            if matches!(entry.phase, Phase::Prepared | Phase::Ready(_)) {
                entries.remove(token);
            }
        }
    }
    pub fn release_consumer(&self, consumer: &str) {
        self.entries.lock().unwrap().retain(|_, entry| {
            if entry.intent.consumer != consumer {
                return true;
            }
            entry.intent.cancelled.send_replace(true);
            matches!(entry.phase, Phase::Receiving | Phase::Publishing)
        });
    }
}
struct Reservation<'a> {
    state: &'a AttachmentImports,
    token: String,
    intent: Arc<Intent>,
    retain: bool,
}
impl Reservation<'_> {
    fn ready(&mut self, staged: Staged) -> Result<(), RuntimeError> {
        let mut entries = self.state.entries.lock().unwrap();
        let entry = entries
            .get_mut(&self.token)
            .filter(|entry| !entry.intent.cancelled() && matches!(entry.phase, Phase::Receiving))
            .ok_or_else(cancelled_error)?;
        entry.phase = Phase::Ready(staged);
        self.retain = true;
        Ok(())
    }
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.retain {
            self.state.entries.lock().unwrap().remove(&self.token);
        }
    }
}
async fn stage_file() -> Result<(tempfile::TempDir, PathBuf, tokio::fs::File), RuntimeError> {
    let dir = tempfile::Builder::new()
        .prefix("svode-managed-import-")
        .tempdir()
        .map_err(stage_error)?;
    let path = dir.path().join("payload");
    let file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .await
        .map_err(stage_error)?;
    Ok((dir, path, file))
}
fn stage_error(error: io::Error) -> RuntimeError {
    tracing::warn!(%error,"managed import staging failed");
    AppError::Storage("Could not stage the attachment".into()).into()
}
pub fn cancelled_error() -> RuntimeError {
    RuntimeError::operation(
        "attachment_import_cancelled",
        serde_json::json!({"kind":"attachment_import_cancelled","message":"Attachment import cancelled before publication"}),
    )
}
fn stale() -> RuntimeError {
    RuntimeError::operation(
        "attachment_import_source_changed",
        serde_json::json!({"kind":"attachment_import_source_changed","message":"Attachment or destination changed before publication"}),
    )
}
fn import_error(error: PageError) -> RuntimeError {
    match error {
        PageError::ImportCancelled => cancelled_error(),
        error => AppError::from(error).into(),
    }
}

pub trait AttachmentImportHost: PageHost {
    fn attachment_imports(&self) -> &AttachmentImports;
    fn import_consumer(&self) -> &str;
    fn import_git(&self) -> &GitRuntime;
    fn admits_import_project(&self, project: &Path) -> bool;
    fn publish_attachment_signal(&self, signal: &Signal);
}
impl<T: AttachmentImportHost + Sync> AttachmentImportOperations for T {
    async fn attachments_import_prepare(
        &self,
        project_path: String,
        space_id: Option<String>,
        content_path: String,
        file_name: String,
        size_bytes: u64,
    ) -> Result<PreparedImport, RuntimeError> {
        let project = fs::canonicalize(&project_path).map_err(|_| RuntimeError::AddressDenied)?;
        if !self.admits_import_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        let name = validate_import_file_name(&file_name).map_err(import_error)?;
        let destination = resolve_managed_import_destination(
            self.page_index(),
            &project,
            space_id.as_deref(),
            &content_path,
        )
        .await
        .map_err(import_error)?;
        let requested_content = normalize_repo_relative(&content_path, RootMode::Reject)
            .map_err(|_| RuntimeError::AddressDenied)?;
        let identity =
            same_file::Handle::from_path(destination.space_path.join(&destination.content_path))
                .map_err(|_| stale())?;
        if !self.admits_import_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        self.attachment_imports().prepare(Intent {
            consumer: self.import_consumer().into(),
            project,
            space_id,
            space_path: destination.space_path,
            content_path: destination.content_path,
            requested_content,
            identity,
            name,
            size: size_bytes,
            cancelled: watch::channel(false).0,
        })
    }
    async fn attachments_import_file(
        &self,
        project_path: String,
        space_id: Option<String>,
        content_path: String,
        upload_token: String,
    ) -> Result<ManagedImportResult, RuntimeError> {
        let project = fs::canonicalize(project_path).map_err(|_| RuntimeError::AddressDenied)?;
        if !self.admits_import_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        let content = normalize_repo_relative(&content_path, RootMode::Reject)
            .map_err(|_| RuntimeError::AddressDenied)?;
        let (reservation, staged) = self.attachment_imports().start_publish(
            self.import_consumer(),
            &project,
            space_id.as_deref(),
            &content,
            &upload_token,
        )?;
        let intent = &reservation.intent;
        if staged.disconnected() {
            return Err(cancelled_error());
        }
        intent.confirm(self.page_index()).await?;
        let plan = plan_managed_import(
            self.page_index(),
            &intent.project,
            intent.space_id.as_deref(),
            &intent.content_path,
            &staged.path,
            Some(&intent.name),
        )
        .await
        .map_err(import_error)?;
        let paths = plan.affected_paths().to_vec();
        svode_core::git::version_context::admit_mutation_paths(&paths)
            .await
            .map_err(AppError::from)?;
        crate::git::access::require_each_repository(paths.clone(), |repository| async move {
            self.authorize_mutation(&repository).await
        })
        .await?;
        intent.confirm(self.page_index()).await?;
        let cli = self.page_git_cli();
        let sink = crate::pages::structural::sink(Some(self.page_autocommit()));
        let runtime = ImportRuntime {
            index: self.page_index(),
            updates: self.page_updates(),
            repository: self.import_git().repository(),
            cli: cli.as_ref(),
            commits: sink
                .as_ref()
                .map(|sink| sink as &dyn svode_core::structure::StructuralCommitSink),
            lfs: Some(self.import_git()),
        };
        // Keep the accepted operation alive, including the rollback, until
        // the core transaction completes. Connection loss affects only the
        // pre-publication cancellation checkpoint, not post-publication work.
        let space = intent.space_path.to_string_lossy();
        let project_path = intent.project.to_string_lossy();
        let mut change = plan
            .requires_conversion()
            .then(|| self.start_path_change(&space, Some(&project_path)));
        let result = svode_core::git::access::scope_authorized_mutation_paths(
            paths,
            async {
                execute_managed_import_cancellable(
                    runtime,
                    MutationOrigin::Desktop,
                    plan,
                    &|| intent.cancelled() || staged.disconnected(),
                    &|| intent.exact_owner_current(),
                )
                .await
                .map_err(import_error)
            },
            |error| RuntimeError::from(AppError::from(error)),
        )
        .await?;
        if result.delivery.converted_page
            && let Some(change) = &mut change
        {
            change.moved(&result.source_path, &result.content_path, true);
        }
        drop(change);
        for signal in managed_import_signals(&result.delivery) {
            self.publish_attachment_signal(&signal);
        }
        Ok(result)
    }
    async fn attachments_import_cancel(
        &self,
        project_path: String,
        upload_token: String,
    ) -> Result<(), RuntimeError> {
        if let Ok(project) = fs::canonicalize(project_path) {
            self.attachment_imports()
                .cancel(self.import_consumer(), &project, &upload_token);
        }
        Ok(())
    }
}

pub fn managed_import_signals(delivery: &ManagedImportDelivery) -> Vec<Signal> {
    static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let generation = GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    delivery
        .owner_paths
        .iter()
        .map(|owner_path| {
            let mut changes = vec![AttachmentChange {
                path: delivery.attachment_path.clone(),
                kind: AttachmentInvalidationKind::Binary,
            }];
            if delivery.converted_page {
                changes.push(AttachmentChange {
                    path: delivery.canonical_content_path.clone(),
                    kind: AttachmentInvalidationKind::Page,
                });
            }
            Signal::attachments(AttachmentsInvalidation {
                project_path: svode_core::system_path::user_facing_path(&delivery.project_path),
                evidence: AttachmentsInvalidationPayload {
                    space_path: svode_core::system_path::user_facing_path(&delivery.space_path),
                    owner_path: owner_path.clone(),
                    generation,
                    changes,
                },
            })
        })
        .collect()
}

/// The device half owns a regular native file, never a host path. Confirm
/// the same open file and generation through the final byte.
pub struct DeviceImportSource {
    pub info: ManagedImportSourceInfo,
    proof: Arc<DeviceProof>,
    file: fs::File,
}
struct DeviceProof {
    path: PathBuf,
    identity: same_file::Handle,
    size: u64,
    modified: SystemTime,
}
impl DeviceProof {
    fn valid(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|m| {
            m.is_file()
                && !m.file_type().is_symlink()
                && m.len() == self.size
                && m.modified().is_ok_and(|time| time == self.modified)
        }) && same_file::Handle::from_path(&self.path)
            .is_ok_and(|identity| identity == self.identity)
    }
}
impl DeviceImportSource {
    pub fn open(path: &str) -> Result<Self, RuntimeError> {
        let info = inspect_import_source(path).map_err(import_error)?;
        let path = PathBuf::from(path);
        let file = fs::File::open(&path).map_err(stage_error)?;
        let metadata = file.metadata().map_err(stage_error)?;
        let proof = Arc::new(DeviceProof {
            path,
            identity: same_file::Handle::from_file(file.try_clone().map_err(stage_error)?)
                .map_err(stage_error)?,
            size: metadata.len(),
            modified: metadata.modified().map_err(stage_error)?,
        });
        if metadata.len() != info.size_bytes || !proof.valid() {
            return Err(stale());
        }
        Ok(Self { info, proof, file })
    }
    pub fn reader(self) -> DeviceImportReader {
        DeviceImportReader {
            file: tokio::fs::File::from_std(self.file).take(self.proof.size),
            remaining: self.proof.size,
            proof: self.proof,
        }
    }
}
pub struct DeviceImportReader {
    file: tokio::io::Take<tokio::fs::File>,
    remaining: u64,
    proof: Arc<DeviceProof>,
}
impl DeviceImportReader {
    pub fn source_current(&self) -> bool {
        self.proof.valid()
    }
    pub fn source_valid(&self) -> bool {
        self.remaining == 0 && self.source_current()
    }
}
impl AsyncRead for DeviceImportReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if !self.proof.valid() {
            return Poll::Ready(Err(io::Error::other("import source changed")));
        }
        let before = out.filled().len();
        match Pin::new(&mut self.file).poll_read(cx, out) {
            Poll::Ready(Ok(())) => {
                let read = (out.filled().len() - before) as u64;
                self.remaining -= read;
                if (self.remaining == 0 || read == 0)
                    && (!self.proof.valid() || self.remaining != 0)
                {
                    // AsyncRead may not expose newly filled bytes alongside
                    // an error; discard this final read before reporting it.
                    out.set_filled(before);
                    return Poll::Ready(Err(io::Error::other("import source changed")));
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(root: &Path, consumer: &str, size: u64) -> Intent {
        let project = root.canonicalize().unwrap();
        svode_core::space_config::write(
            &project,
            &svode_core::space_config::SpaceConfig::named("Project"),
        )
        .unwrap();
        let path = project.join("Plan.md");
        fs::write(&path, "---\ntitle: Plan\n---\n").unwrap();
        Intent {
            consumer: consumer.into(),
            project: project.clone(),
            space_id: None,
            space_path: project,
            content_path: "Plan.md".into(),
            requested_content: "Plan.md".into(),
            identity: same_file::Handle::from_path(path).unwrap(),
            name: "guide.pdf".into(),
            size,
            cancelled: watch::channel(false).0,
        }
    }

    #[tokio::test]
    async fn embedded_native_source_is_staged_for_exact_consumer_until_publication() {
        let project = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let file = source.path().join("guide.pdf");
        let bytes = b"%PDF native fixture";
        fs::write(&file, bytes).unwrap();
        let state = AttachmentImports::default();
        let intent = fixture(project.path(), "window-a", bytes.len() as u64);
        let project_path = intent.project.clone();
        let prepared = state.prepare(intent).unwrap();
        let token = &prepared.upload_token;
        assert!(
            state
                .receive_native(
                    "window-b",
                    &project_path,
                    token,
                    DeviceImportSource::open(file.to_str().unwrap()).unwrap()
                )
                .await
                .is_err()
        );
        assert!(
            state
                .start_publish("window-a", &project_path, None, "Plan.md", token)
                .is_err()
        );
        state
            .receive_native(
                "window-a",
                &project_path,
                token,
                DeviceImportSource::open(file.to_str().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        assert!(
            state
                .start_publish("window-a", &project_path, None, "Other.md", token)
                .is_err()
        );
        assert!(project_path.join("Plan.md").exists());
        let (reservation, staged) = state
            .start_publish("window-a", &project_path, None, "Plan.md", token)
            .unwrap();
        let stage = staged.path.clone();
        assert_eq!(fs::read(&stage).unwrap(), bytes);
        assert!(!stage.starts_with(&project_path));
        state.release_consumer("window-a");
        assert!(reservation.intent.cancelled());
        drop(staged);
        drop(reservation);
        assert!(!stage.exists());
        assert!(state.entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn replacement_of_the_same_path_and_bytes_does_not_retarget_prepared_owner() {
        let project = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("guide.pdf");
        fs::write(&path, b"%PDF").unwrap();
        let state = AttachmentImports::default();
        let intent = fixture(project.path(), "window-a", 4);
        let project_path = intent.project.clone();
        let token = state.prepare(intent).unwrap().upload_token;
        let original = project_path.join("Plan.md");
        fs::rename(&original, project_path.join("old.md")).unwrap();
        fs::copy(project_path.join("old.md"), &original).unwrap();
        assert!(
            state
                .receive_native(
                    "window-a",
                    &project_path,
                    &token,
                    DeviceImportSource::open(path.to_str().unwrap()).unwrap()
                )
                .await
                .is_err()
        );
        assert!(state.entries.lock().unwrap().is_empty());
        assert!(!project_path.join("Plan").exists());
    }

    #[tokio::test]
    async fn embedded_outcome_survives_waiter_and_cannot_retarget() {
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("installation");
        fs::create_dir(&config).unwrap();
        let host = Arc::new(crate::identity::RuntimeHost::open(&config).unwrap());
        for id in ["a", "b"] {
            let path = temp.path().join(id);
            fs::create_dir(&path).unwrap();
            svode_core::project::registry::add(&config, id, path.to_str().unwrap()).unwrap();
        }
        let a = host.local_project_address("a".into());
        let b = host.local_project_address("b".into());
        let key = host.embedded_import_key(uuid::Uuid::new_v4());
        let started = Arc::new(tokio::sync::Notify::new());
        let published = Arc::new(tokio::sync::Notify::new());
        let effects = Arc::new(AtomicUsize::new(0));
        let params = json!({"contentPath":"Plan.md","uploadToken":"original"})
            .as_object()
            .unwrap()
            .clone();
        let value = json!({"contentPath":"Plan/README.md","attachmentPath":"Plan/guide.pdf"});
        let waiter = {
            let (host, a, started, published, effects, params, value) = (
                host.clone(),
                a.clone(),
                started.clone(),
                published.clone(),
                effects.clone(),
                params.clone(),
                value.clone(),
            );
            tokio::spawn(async move {
                host.retain_embedded_import(a, "window-a", key, params, async move {
                    effects.fetch_add(1, Ordering::Relaxed);
                    started.notify_one();
                    published.notified().await;
                    Ok(value)
                })
                .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        waiter.abort();
        published.notify_one();
        assert_eq!(
            host.check_embedded_import(a.clone(), "window-a", key)
                .await
                .unwrap(),
            value
        );
        assert!(matches!(
            host.check_embedded_import(b, "window-a", key).await,
            Err(RuntimeError::OperationOutcomeUnknown)
        ));
        assert!(matches!(
            host.check_embedded_import(a.clone(), "window-b", key).await,
            Err(RuntimeError::OperationOutcomeUnknown)
        ));
        assert_eq!(
            host.retain_embedded_import(a.clone(), "window-a", key, params, async {
                panic!("must not repeat an accepted import")
            })
            .await
            .unwrap(),
            value
        );
        assert!(matches!(
            host.retain_embedded_import(
                a,
                "window-a",
                key,
                json!({"contentPath":"Other.md"})
                    .as_object()
                    .unwrap()
                    .clone(),
                async { panic!("must not retarget accepted import") }
            )
            .await,
            Err(RuntimeError::OperationKeyMismatch)
        ));
        assert_eq!(effects.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn device_path_replacement_rejects_even_identical_payload() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("source.pdf");
        fs::write(&path, b"%PDF").unwrap();
        let source = DeviceImportSource::open(path.to_str().unwrap()).unwrap();
        let old = temp.path().join("old.pdf");
        fs::rename(&path, &old).unwrap();
        fs::copy(old, &path).unwrap();
        let mut reader = source.reader();
        assert!(reader.read_to_end(&mut Vec::new()).await.is_err());
        assert!(!reader.source_valid());
    }
}

impl crate::identity::RuntimeHost {
    /// The embedded adapter uses the same operation-outcome owner as R2,
    /// specialized to managed import (other embedded Create calls unchanged).
    pub fn embedded_import_key(&self, operation_id: uuid::Uuid) -> crate::channel::OperationKey {
        crate::channel::OperationKey {
            instance_id: self.identity().instance_id,
            key: operation_id,
        }
    }

    pub async fn retain_embedded_import(
        &self,
        project: crate::identity::ProjectAddress,
        consumer: &str,
        key: crate::channel::OperationKey,
        params: serde_json::Map<String, serde_json::Value>,
        job: impl std::future::Future<Output = Result<serde_json::Value, RuntimeError>> + Send + 'static,
    ) -> Result<serde_json::Value, RuntimeError> {
        use crate::channel::RequestAddress;
        if key.instance_id != self.identity().instance_id {
            return Err(RuntimeError::OperationInstanceChanged);
        }
        let project_root = PathBuf::from(
            self.resolve_project(&project)
                .map_err(|_| RuntimeError::AddressDenied)?
                .path,
        );
        let connection = self.embedded_connection();
        let (_, digest) = crate::outcomes::fingerprint(params).await?;
        let result = self.outcomes.accept(
            &connection,
            key,
            RequestAddress::Project { project },
            format!("attachments_import_file:{consumer}"),
            digest,
            || {
                Ok(Box::pin(async move {
                    let result = svode_core::git::version_context::scope_project(
                        project_root,
                        Box::pin(job),
                    )
                    .await?;
                    crate::registry::encode_result(result, false).await
                }))
            },
        )?;
        match crate::outcomes::wait(result).await {
            Ok(encoded) => {
                serde_json::from_str(&encoded).map_err(|error| RuntimeError::ResponseEncoding {
                    message: error.to_string(),
                })
            }
            Err(RuntimeError::OperationOutcomeUnknown) => {
                Err(RuntimeError::CreationOutcomeUnknown { key })
            }
            Err(error) => Err(error),
        }
    }

    pub async fn check_embedded_import(
        &self,
        project: crate::identity::ProjectAddress,
        consumer: &str,
        key: crate::channel::OperationKey,
    ) -> Result<serde_json::Value, RuntimeError> {
        use crate::channel::RequestAddress;
        if key.instance_id != self.identity().instance_id {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        self.resolve_project(&project)
            .map_err(|_| RuntimeError::AddressDenied)?;
        let result = self
            .outcomes
            .find(
                &self.embedded_connection(),
                key,
                &RequestAddress::Project { project },
                &format!("attachments_import_file:{consumer}"),
            )
            .ok_or(RuntimeError::OperationOutcomeUnknown)?;
        let encoded = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            crate::outcomes::wait(result),
        )
        .await
        .map_err(|_| RuntimeError::OperationOutcomeUnknown)??;
        serde_json::from_str(&encoded).map_err(|error| RuntimeError::ResponseEncoding {
            message: error.to_string(),
        })
    }
}
