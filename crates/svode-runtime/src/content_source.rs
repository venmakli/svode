//! One exact-source owner for ordinary document and image delivery. The host
//! issues opaque, consumer-scoped capabilities; transports only deliver bytes.
pub mod document;
pub mod html_encoding;
pub mod media;
pub mod native;
pub mod range;
pub mod session;
pub mod web;
pub mod web_html;

use crate::agent_context::{
    host::ContextHost,
    state::{AgentContextState, SkillReadAdmission},
};
use crate::attachments::source::resolve_registered_owner;
use crate::channel::StreamEnd;
use crate::index::IndexHost;
use crate::{Address, RuntimeError, registry::operations};
use document::{
    DocumentSourceDescriptor, DocumentSourceError, inspect_document_source,
    inspect_local_document_source,
};
use media::{
    MediaFamily, MediaSourceDescriptor, MediaSourceError, inspect_local_media_source,
    inspect_media_source, resolve_capability_source,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use svode_core::agent_context::scanner::skill_files::{self, SkillFileKind};
use svode_core::git::path::{RootMode, normalize_repo_relative};
use svode_core::index::IndexKey;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::sync::watch;

operations! {
    capability ContentSource;
    trait ContentSourceOperations {
        NativePath => content_source_native_path(project_path: String, source: native::NativeSource)
            -> native::NativePathProof, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Issue => content_source_issue(project_path: String, space_id: Option<String>, target_path: String, kind: SourceKind, item_id: Option<String>, document_path: Option<String>)
            -> SourceDescriptor, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        SessionIssue => content_source_session_issue(project_path: String, session: svode_agents::identity::SessionKey, reference: session::SessionSourceReference, expected_participant: uuid::Uuid)
            -> SourceDescriptor, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        SessionHtmlPreview => content_source_session_html_preview(project_path: String, session: svode_agents::identity::SessionKey, reference: session::SessionSourceReference, expected_participant: uuid::Uuid)
            -> bool, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        SessionWebIssue => content_source_session_web_issue(project_path: String, session: svode_agents::identity::SessionKey, reference: session::SessionSourceReference, expected_participant: uuid::Uuid)
            -> web::WebSourceDescriptor, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        SessionWebRaw => content_source_session_web_raw(project_path: String, capability_token: String)
            -> SourceDescriptor, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        WebIssue => content_source_web_issue(project_path: String, space_id: Option<String>, target_path: String, kind: web::WebSourceKind, item_id: Option<String>)
            -> web::WebSourceDescriptor, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        WebResource => content_source_web_resource(project_path: String, capability_token: String, relative: String, theme: web::Theme, head: bool)
            -> web::WebResourceDescriptor, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        HtmlAppDirectory => content_source_html_app_directory(project_path: String, space_id: Option<String>, target_path: String)
            -> Option<String>, RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Validate => content_source_validate(project_path: String, capability_token: String)
            -> (), RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
        Revoke => content_source_revoke(project_path: String, capability_token: String)
            -> (), RuntimeError; Project, Read;
            |p| Address::Project(&p.project_path);
            @channel ["projectPath" => project_path];
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Document,
    Image,
    Asset,
    SkillDocument,
    SkillImage,
    Playback,
    PlaybackAsset,
    SkillPlayback,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum SourceFacts {
    Document(DocumentSourceDescriptor),
    Media(MediaSourceDescriptor),
}

impl SourceFacts {
    pub fn size(&self) -> u64 {
        match self {
            Self::Document(d) => d.size_bytes,
            Self::Media(d) => d.size_bytes,
        }
    }
    pub fn playback(&self) -> bool {
        matches!(self, Self::Media(d) if d.family != MediaFamily::Image)
    }
    pub fn mime(&self) -> &'static str {
        match self {
            Self::Media(d) => d.mime_type,
            // Documents are handled by the existing typed renderer, not navigated.
            Self::Document(_) => "application/octet-stream",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceDescriptor {
    #[serde(flatten)]
    pub facts: SourceFacts,
    pub capability_token: String,
    pub source_space_relative: Option<String>,
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Clone)]
enum Target {
    Project {
        space_id: Option<String>,
        space_path: PathBuf,
        path: String,
    },
    Skill {
        space_id: Option<String>,
        space_path: PathBuf,
        proof: SkillReadAdmission,
        relative: String,
        kind: SkillFileKind,
    },
    Session {
        proof: Box<session::SessionSourceProof>,
        web: Option<web::WebRawAdmission>,
    },
}

struct Source {
    project: PathBuf,
    consumer: String,
    target: Target,
    facts: SourceFacts,
    file_identity: same_file::Handle,
    terminal: watch::Sender<Option<StreamEnd>>,
}

/// The shared source holder of a runtime placement, including its web roots.
/// Admission and retirement bind each token to its issuing authenticated
/// channel or embedded webview label; nothing survives that consumer's lifetime.
#[derive(Default)]
pub struct ContentSourceState {
    sources: Mutex<HashMap<String, Arc<Source>>>,
    web: web::WebSources,
    epochs: Mutex<HashMap<String, u64>>,
    issued_skills: Mutex<IssuedSkillHandles>,
    // Leave the remaining shared stream slots available for live operations.
    playback_reads: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
    web_reads: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
    web_prepares: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
}
type SkillScope = (String, PathBuf, PathBuf);
type IssuedSkillHandles = HashMap<SkillScope, HashMap<String, SkillReadAdmission>>;
impl ContentSourceState {
    /// Embedded consumers have a window-specific catalogue admission,
    /// just as the standalone client holds its issued Context handles.
    pub fn publish_skill_handles(
        &self,
        consumer: &str,
        context: &AgentContextState,
        snapshot: &svode_core::agent_context::model::AgentContextSnapshot,
        epoch: u64,
    ) {
        let Ok(project) = fs::canonicalize(&snapshot.content.project_root) else {
            return;
        };
        let Ok(target) = fs::canonicalize(&snapshot.content.target_root) else {
            return;
        };
        let items = context.skill_read_admissions_for_snapshot(snapshot);
        let epochs = self.epochs.lock().unwrap();
        if epochs.get(consumer).copied().unwrap_or_default() != epoch {
            return;
        }
        self.issued_skills
            .lock()
            .unwrap()
            .entry((consumer.into(), project, target))
            .or_default()
            .extend(items);
    }
    pub fn skill_handle(
        &self,
        consumer: &str,
        project: &Path,
        target: &Path,
        item_id: &str,
    ) -> Option<SkillReadAdmission> {
        self.issued_skills
            .lock()
            .unwrap()
            .get(&(consumer.into(), project.to_owned(), target.to_owned()))?
            .get(item_id)
            .filter(|proof| proof.valid())
            .cloned()
    }

    pub fn epoch(&self, consumer: &str) -> u64 {
        self.epochs
            .lock()
            .unwrap()
            .get(consumer)
            .copied()
            .unwrap_or_default()
    }
    fn issue(&self, source: Source, epoch: u64) -> Result<SourceDescriptor, RuntimeError> {
        let epochs = self.epochs.lock().unwrap();
        if epochs.get(&source.consumer).copied().unwrap_or_default() != epoch {
            return Err(RuntimeError::AddressDenied);
        }
        if !source.scope_valid() {
            return Err(source_changed_error());
        }
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let (source_space_relative, source_path) = match &source.target {
            Target::Project {
                space_path, path, ..
            } => {
                let relative = space_path
                    .strip_prefix(&source.project)
                    .map_err(|_| RuntimeError::AddressDenied)?;
                let relative = svode_core::git::path::path_to_repo_path(relative, RootMode::Allow)
                    .map_err(|_| RuntimeError::AddressDenied)?;
                (Some(relative), Some(path.clone()))
            }
            Target::Skill { .. } | Target::Session { .. } => (None, None),
        };
        let descriptor = SourceDescriptor {
            facts: source.facts.clone(),
            capability_token: token.clone(),
            source_space_relative,
            source_path,
            display_name: match &source.target {
                Target::Session { proof, .. } => proof.display_name().map(str::to_owned),
                _ => None,
            },
        };
        self.sources.lock().unwrap().insert(token, Arc::new(source));
        Ok(descriptor)
    }
    /// Raw HTML is admitted only from an already issued session web root.
    /// Its generation is independently checked by the same guarded file
    /// owner; the root revision/retirement also fences its lifetime.
    pub fn issue_session_web_raw(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
        epoch: u64,
    ) -> Result<SourceDescriptor, RuntimeError> {
        let (proof, web) = self.web.session_raw(consumer, project, token)?;
        let path = proof.resolve()?;
        let inspected = inspect_local_document_source(&path).map_err(document_error)?;
        if inspected.descriptor.format != document::DocumentFormat::Html
            || !web.generation_matches(&inspected.descriptor.generation, &path)
        {
            return Err(source_changed_error());
        }
        let source = Source {
            project: project.to_path_buf(),
            consumer: consumer.into(),
            target: Target::Session {
                proof: Box::new(proof),
                web: Some(web),
            },
            facts: SourceFacts::Document(inspected.descriptor),
            file_identity: same_file::Handle::from_path(&path).map_err(|_| unavailable())?,
            terminal: watch::channel(None).0,
        };
        source.resolve_target()?;
        self.issue(source, epoch)
    }

    fn get(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
    ) -> Result<Arc<Source>, RuntimeError> {
        let project = fs::canonicalize(project).map_err(|_| RuntimeError::AddressDenied)?;
        let source = self
            .sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|source| source.consumer == consumer && source.project == project)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        source.require_live()?;
        Ok(source)
    }
    pub fn revoke(&self, consumer: &str, project: &Path, token: &str) {
        self.web.revoke(consumer, Some(project), token);
        let Ok(project) = fs::canonicalize(project) else {
            return;
        };
        let mut sources = self.sources.lock().unwrap();
        if sources
            .get(token)
            .is_some_and(|source| source.consumer == consumer && source.project == project)
        {
            if let Some(source) = sources.remove(token) {
                source.terminate(StreamEnd::Cancelled)
            }
        }
    }
    pub fn revoke_consumer(&self, consumer: &str) {
        let mut epochs = self.epochs.lock().unwrap();
        *epochs.entry(consumer.into()).or_default() += 1;
        self.web.revoke_consumer(consumer);
        self.issued_skills
            .lock()
            .unwrap()
            .retain(|(owner, _, _), _| owner != consumer);
        self.sources.lock().unwrap().retain(|_, source| {
            if source.consumer == consumer {
                source.terminate(StreamEnd::Cancelled);
                false
            } else {
                true
            }
        });
    }
    /// The connection's consumer id will never be reused. Its final
    /// owner has dropped, so no late admission can still run.
    pub fn retire_channel(&self, consumer: &str) {
        self.revoke_consumer(consumer);
        self.epochs.lock().unwrap().remove(consumer);
        self.playback_reads.lock().unwrap().remove(consumer);
        self.web_reads.lock().unwrap().remove(consumer);
        self.web_prepares.lock().unwrap().remove(consumer);
    }
    pub fn validate(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
    ) -> Result<(), RuntimeError> {
        if let Some(result) = self.web.validate(consumer, Some(project), token) {
            return result;
        }
        let source = self.get(consumer, project, token)?;
        source
            .resolve_target()
            .map(|_| ())
            .inspect_err(|_| source.terminate(StreamEnd::SourceFailed))
    }
    #[cfg(test)]
    pub fn open_for_consumer(
        &self,
        consumer: &str,
        token: &str,
    ) -> Result<GuardedFile, RuntimeError> {
        let project = self
            .sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|source| source.consumer == consumer)
            .map(|source| source.project.clone())
            .ok_or(RuntimeError::AddressDenied)?;
        self.open(consumer, &project, token)
    }
    pub fn metadata(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
    ) -> Result<SourceFacts, RuntimeError> {
        let source = self.get(consumer, project, token)?;
        source.require_readable()?;
        source
            .resolve_target()
            .inspect_err(|_| source.terminate(StreamEnd::SourceFailed))?;
        Ok(source.facts.clone())
    }

    /// A synchronous device action must still belong to the same consumer
    /// opening. Page reload/retarget takes this lock before retiring sources.
    pub fn with_current_epoch<T>(
        &self,
        consumer: &str,
        epoch: u64,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let epochs = self.epochs.lock().unwrap();
        if epochs.get(consumer).copied().unwrap_or_default() != epoch {
            return Err(RuntimeError::AddressDenied);
        }
        action()
    }

    /// Final device-side publication from an already verified, complete file.
    /// Hold the existing consumer epoch and issued-file map against revoke
    /// during the synchronous action; lock order matches issue/revoke_consumer.
    /// This admits no new path or source and performs no transport/host effect.
    pub fn with_current_file<T>(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
        epoch: u64,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        self.with_current_file_at((consumer, epoch), project, token, None, action)
    }

    /// Session sources may be issued on a distinct private/linked consumer.
    /// Keep both its epoch and the actual renderer epoch under one owner lock.
    pub fn with_current_file_at<T>(
        &self,
        issued: (&str, u64),
        project: &Path,
        token: &str,
        renderer: Option<(&str, u64)>,
        action: impl FnOnce() -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let project = fs::canonicalize(project).map_err(|_| RuntimeError::AddressDenied)?;
        let epochs = self.epochs.lock().unwrap();
        let current = |(consumer, epoch): (&str, u64)| {
            epochs.get(consumer).copied().unwrap_or_default() == epoch
        };
        if !current(issued) || renderer.is_some_and(|expected| !current(expected)) {
            return Err(RuntimeError::AddressDenied);
        }
        let sources = self.sources.lock().unwrap();
        let source = sources
            .get(token)
            .filter(|source| source.consumer == issued.0 && source.project == project)
            .ok_or(RuntimeError::AddressDenied)?;
        source.require_readable()?;
        source
            .resolve_target()
            .inspect_err(|_| source.terminate(StreamEnd::SourceFailed))?;
        source.require_live()?;
        action()
    }

    pub fn open(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
    ) -> Result<GuardedFile, RuntimeError> {
        self.open_window(consumer, project, token, None)
    }

    pub fn open_range(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
        offset: u64,
        length: u64,
    ) -> Result<GuardedFile, RuntimeError> {
        self.open_window(consumer, project, token, Some((offset, length)))
    }

    fn open_window(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
        requested: Option<(u64, u64)>,
    ) -> Result<GuardedFile, RuntimeError> {
        let source = self.get(consumer, project, token)?;
        source.require_readable()?;
        let path = source
            .resolve_target()
            .inspect_err(|_| source.terminate(StreamEnd::SourceFailed))?;
        let total = source.facts.size();
        let window = match requested {
            Some((offset, length)) if source.facts.playback() => {
                range::admit_range(total, offset, length)
            }
            Some(_) => Err(range::RangeFailure::Unsatisfiable(total)),
            None => range::response_window(total, false, None, source.facts.playback()),
        }
        .map_err(range::RangeFailure::runtime_error)?;
        let permit = if source.facts.playback() {
            let budget = self
                .playback_reads
                .lock()
                .unwrap()
                .entry(consumer.into())
                .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
                .clone();
            Some(
                budget
                    .try_acquire_owned()
                    .map_err(|_| RuntimeError::TransportBusy)?,
            )
        } else {
            None
        };
        let mut file = File::open(&path)
            .map_err(|_| unavailable())
            .inspect_err(|_| source.terminate(StreamEnd::SourceFailed))?;
        if file
            .try_clone()
            .and_then(same_file::Handle::from_file)
            .map_err(|_| unavailable())
            .inspect_err(|_| source.terminate(StreamEnd::SourceFailed))?
            != source.file_identity
        {
            source.terminate(StreamEnd::SourceFailed);
            return Err(source_changed_error());
        }
        file.seek(SeekFrom::Start(window.offset))
            .map_err(|_| unavailable())
            .inspect_err(|_| source.terminate(StreamEnd::SourceFailed))?;
        source.require_live()?;
        let len = window.length;
        Ok(GuardedFile {
            file: tokio::fs::File::from_std(file).take(len),
            source,
            path,
            length: len,
            _permit: permit,
            remaining: len,
            checked_end: false,
        })
    }
}

impl Source {
    fn require_readable(&self) -> Result<(), RuntimeError> {
        if matches!(&self.facts,SourceFacts::Document(d) if d.format.source_limit().is_none()) {
            return Err(document_error(DocumentSourceError::UnsupportedFormat));
        }
        Ok(())
    }
    fn is_alive(&self) -> bool {
        self.terminal.borrow().is_none()
    }
    fn require_live(&self) -> Result<(), RuntimeError> {
        match *self.terminal.borrow() {
            None => Ok(()),
            Some(StreamEnd::SourceFailed) => Err(source_changed_error()),
            Some(_) => Err(RuntimeError::AddressDenied),
        }
    }
    fn terminate(&self, reason: StreamEnd) {
        self.terminal.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(reason);
                true
            } else {
                false
            }
        });
    }

    fn scope_valid(&self) -> bool {
        let (space_id, space_path) = match &self.target {
            Target::Skill {
                space_id,
                space_path,
                proof,
                ..
            } => {
                if !proof.valid() {
                    return false;
                }
                (space_id, space_path)
            }
            Target::Project {
                space_id,
                space_path,
                ..
            } => (space_id, space_path),
            Target::Session { proof, web } => {
                return proof.scope_valid() && web.as_ref().is_none_or(|web| web.valid());
            }
        };
        resolve_registered_owner(&self.project, space_id.as_deref())
            .is_ok_and(|owner| owner.space_path == *space_path)
    }
    fn resolve_target(&self) -> Result<PathBuf, RuntimeError> {
        self.require_live()?;
        if !self.scope_valid() {
            return Err(source_changed_error());
        }
        let path = match (&self.target, &self.facts) {
            (Target::Project { space_id, path, .. }, SourceFacts::Document(d)) => {
                let source = inspect_document_source(&self.project, space_id.as_deref(), path)
                    .map_err(document_error)?;
                if source.descriptor.generation != d.generation {
                    return Err(source_changed_error());
                }
                source.path
            }
            (Target::Project { space_id, path, .. }, SourceFacts::Media(d)) => {
                let target = media::MediaSourceTarget::Project {
                    project_path: self.project.clone(),
                    space_id: space_id.clone(),
                    target_path: path.clone(),
                };
                resolve_capability_source(&target, d).map_err(media_error)?
            }
            (
                Target::Skill {
                    proof,
                    relative,
                    kind,
                    ..
                },
                facts,
            ) => {
                let path = skill_files::resolve_skill_file(proof.directory(), relative, *kind)
                    .map_err(|_| unavailable())?;
                match facts {
                    SourceFacts::Document(d) => {
                        let current =
                            inspect_local_document_source(&path).map_err(document_error)?;
                        if current.descriptor.generation != d.generation {
                            return Err(source_changed_error());
                        }
                    }
                    SourceFacts::Media(d) => {
                        resolve_capability_source(
                            &media::MediaSourceTarget::Local { path: path.clone() },
                            d,
                        )
                        .map_err(media_error)?;
                    }
                }
                path
            }
            (Target::Session { proof, web }, facts) => {
                let path = proof.resolve()?;
                match facts {
                    SourceFacts::Document(d) => {
                        let current =
                            inspect_local_document_source(&path).map_err(document_error)?;
                        if current.descriptor.generation != d.generation
                            || web
                                .as_ref()
                                .is_some_and(|web| !web.generation_matches(&d.generation, &path))
                        {
                            return Err(source_changed_error());
                        }
                    }
                    SourceFacts::Media(d) => {
                        resolve_capability_source(
                            &media::MediaSourceTarget::Local { path: path.clone() },
                            d,
                        )
                        .map_err(media_error)?;
                    }
                }
                path
            }
        };
        if same_file::Handle::from_path(&path).map_err(|_| unavailable())? != self.file_identity {
            return Err(source_changed_error());
        }
        self.require_live()?;
        if !self.scope_valid() {
            return Err(source_changed_error());
        }
        Ok(path)
    }
}

/// The byte channel observes completion only after the exact open file has
/// been checked again. Revocation is checked for each read. No whole-file
/// payload is created on the source machine.
pub struct GuardedFile {
    file: tokio::io::Take<tokio::fs::File>,
    source: Arc<Source>,
    path: PathBuf,
    length: u64,
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
    remaining: u64,
    checked_end: bool,
}
impl GuardedFile {
    pub fn length(&self) -> u64 {
        self.length
    }
    pub fn mime(&self) -> &'static str {
        self.source.facts.mime()
    }
    pub fn cancelled(
        &self,
    ) -> Pin<Box<dyn std::future::Future<Output = StreamEnd> + Send + 'static>> {
        let mut terminal = self.source.terminal.subscribe();
        let skill = match &self.source.target {
            Target::Skill { proof, .. } => Some(proof.clone()),
            Target::Project { .. } | Target::Session { .. } => None,
        };
        let session =
            matches!(&self.source.target, Target::Session { .. }).then(|| self.source.clone());
        Box::pin(async move {
            tokio::select! {
                reason=async {terminal.wait_for(Option::is_some).await.ok().and_then(|reason|*reason).unwrap_or(StreamEnd::Cancelled)}=>reason,
                ()=async{if let Some(proof)=skill{proof.invalidated().await}else{std::future::pending::<()>().await}}=>StreamEnd::SourceFailed,
                ()=async {
                    if let Some(source)=session {
                        // Session files may be outside watched project roots.
                        // A changed generation or retired observation must
                        // also end a zero-credit transfer, not revive later.
                        loop {
                            if source.resolve_target().is_err() {
                                source.terminate(StreamEnd::SourceFailed);
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        }
                    } else { std::future::pending::<()>().await }
                }=>StreamEnd::SourceFailed,
            }
        })
    }
    fn confirm(&self) -> bool {
        let valid = self
            .source
            .resolve_target()
            .is_ok_and(|path| path == self.path);
        if !valid {
            self.source.terminate(StreamEnd::SourceFailed)
        }
        valid
    }
}
impl AsyncRead for GuardedFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.source.is_alive() || !self.source.scope_valid() {
            self.source.terminate(StreamEnd::SourceFailed);
            return Poll::Ready(Err(io::Error::other("source revoked")));
        }
        if self.remaining == 0 {
            if !self.checked_end {
                if !self.confirm() {
                    return Poll::Ready(Err(io::Error::other("source changed")));
                }
                self.checked_end = true;
            }
            return Poll::Ready(Ok(()));
        }
        let before = buffer.filled().len();
        match Pin::new(&mut self.file).poll_read(cx, buffer) {
            Poll::Ready(Ok(())) => {
                let read = (buffer.filled().len() - before) as u64;
                if read == 0 {
                    self.source.terminate(StreamEnd::SourceFailed);
                    return Poll::Ready(Err(io::Error::other("source shortened")));
                }
                self.remaining -= read;
                if !self.source.is_alive()
                    || !self.source.scope_valid()
                    || (self.remaining == 0 && !self.confirm())
                {
                    self.source.terminate(StreamEnd::SourceFailed);
                    return Poll::Ready(Err(io::Error::other("source changed")));
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => {
                self.source.terminate(StreamEnd::SourceFailed);
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub trait ContentSourceHost: ContextHost + IndexHost {
    fn sources(&self) -> &ContentSourceState;
    fn source_consumer(&self) -> &str;
    fn source_epoch(&self) -> u64 {
        self.sources().epoch(self.source_consumer())
    }
    fn admits_source_project(&self, project: &Path) -> bool;
    fn allows_native_paths(&self) -> bool {
        false
    }
    /// Default denial: only an explicitly authenticated personal placement
    /// may grant session references outside its artifact tree.
    fn session_source_owner(&self) -> Option<crate::agent_sessions::CatalogOwner> {
        None
    }
    fn admits_session_source_project(&self, project: &Path) -> bool {
        self.admits_source_project(project)
    }
    fn web_source_watch(
        &self,
        _project: &Path,
        _space: &Path,
    ) -> impl std::future::Future<Output = Result<Option<crate::watcher::WatchLease>, RuntimeError>> + Send
    {
        async { Ok(None) }
    }
    fn web_source_notifier(
        &self,
        _project: &Path,
        _space_id: Option<&str>,
    ) -> Result<web::Notify, RuntimeError> {
        Ok(Arc::new(|_, _| {}))
    }
}

impl<T: ContentSourceHost + Sync> ContentSourceOperations for T {
    async fn content_source_native_path(
        &self,
        project_path: String,
        source: native::NativeSource,
    ) -> Result<native::NativePathProof, RuntimeError> {
        native::resolve(self, Path::new(&project_path), source).await
    }

    async fn content_source_session_issue(
        &self,
        project_path: String,
        session: svode_agents::identity::SessionKey,
        reference: session::SessionSourceReference,
        expected_participant: uuid::Uuid,
    ) -> Result<SourceDescriptor, RuntimeError> {
        if self
            .session_source_owner()
            .map(|owner| owner.participant_id)
            != Some(expected_participant)
        {
            return Err(RuntimeError::AddressDenied);
        }
        let epoch = self.source_epoch();
        let proof =
            session::SessionSourceProof::admit(self, Path::new(&project_path), session, reference)
                .await?;
        let path = proof.resolve()?;
        if path.is_dir() {
            return Err(document_error(DocumentSourceError::UnsupportedFormat));
        }
        // HTML has a separate isolated-origin source profile; ordinary
        // bytes cannot bypass it. Legacy external-only documents stay
        // unsupported on a session file viewer.
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "html" | "htm"))
        {
            return Err(session::html_required(proof.display_name()));
        }
        let facts = if media::MediaFormat::from_path(&path).is_some() {
            let source = inspect_local_media_source(&path).map_err(media_error)?;
            let playback = source.descriptor.family != MediaFamily::Image;
            media_facts(source.descriptor, playback)?
        } else {
            let source = inspect_local_document_source(&path).map_err(document_error)?;
            if source.descriptor.format.source_limit().is_none() {
                return Err(document_error(DocumentSourceError::UnsupportedFormat));
            }
            SourceFacts::Document(source.descriptor)
        };
        let file_identity = same_file::Handle::from_path(&path).map_err(|_| unavailable())?;
        let project = proof.project().to_owned();
        if !self.admits_session_source_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        let source = Source {
            project,
            consumer: self.source_consumer().into(),
            target: Target::Session {
                proof: Box::new(proof),
                web: None,
            },
            facts,
            file_identity,
            terminal: watch::channel(None).0,
        };
        // Fence the inspection and issue with the same generation/identity.
        source.resolve_target()?;
        self.sources().issue(source, epoch)
    }

    async fn content_source_session_html_preview(
        &self,
        project_path: String,
        session: svode_agents::identity::SessionKey,
        reference: session::SessionSourceReference,
        expected_participant: uuid::Uuid,
    ) -> Result<bool, RuntimeError> {
        if self
            .session_source_owner()
            .map(|owner| owner.participant_id)
            != Some(expected_participant)
        {
            return Err(RuntimeError::AddressDenied);
        }
        let proof =
            session::SessionSourceProof::admit(self, Path::new(&project_path), session, reference)
                .await?;
        web::session_preview_eligible(&proof)
    }

    async fn content_source_session_web_issue(
        &self,
        project_path: String,
        session: svode_agents::identity::SessionKey,
        reference: session::SessionSourceReference,
        expected_participant: uuid::Uuid,
    ) -> Result<web::WebSourceDescriptor, RuntimeError> {
        web::issue_session_web(self, project_path, session, reference, expected_participant).await
    }

    async fn content_source_session_web_raw(
        &self,
        project_path: String,
        capability_token: String,
    ) -> Result<SourceDescriptor, RuntimeError> {
        let project = fs::canonicalize(project_path).map_err(|_| RuntimeError::AddressDenied)?;
        if !self.admits_session_source_project(&project) || self.session_source_owner().is_none() {
            return Err(RuntimeError::AddressDenied);
        }
        self.sources().issue_session_web_raw(
            self.source_consumer(),
            &project,
            &capability_token,
            self.source_epoch(),
        )
    }

    async fn content_source_web_issue(
        &self,
        project_path: String,
        space_id: Option<String>,
        target_path: String,
        kind: web::WebSourceKind,
        item_id: Option<String>,
    ) -> Result<web::WebSourceDescriptor, RuntimeError> {
        web::issue_project_web(self, project_path, space_id, target_path, kind, item_id).await
    }
    async fn content_source_web_resource(
        &self,
        project_path: String,
        capability_token: String,
        relative: String,
        theme: web::Theme,
        head: bool,
    ) -> Result<web::WebResourceDescriptor, RuntimeError> {
        let project = fs::canonicalize(project_path).map_err(|_| RuntimeError::AddressDenied)?;
        if !self.admits_source_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        self.sources()
            .prepare_web_resource(
                self.source_consumer(),
                Some(&project),
                &capability_token,
                &relative,
                theme,
                head,
            )
            .await
    }
    async fn content_source_html_app_directory(
        &self,
        project_path: String,
        space_id: Option<String>,
        target_path: String,
    ) -> Result<Option<String>, RuntimeError> {
        let project = fs::canonicalize(project_path).map_err(|_| RuntimeError::AddressDenied)?;
        if !self.admits_source_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        web::html_app_directory(&project, space_id.as_deref(), &target_path)
    }

    async fn content_source_issue(
        &self,
        project_path: String,
        space_id: Option<String>,
        target_path: String,
        kind: SourceKind,
        item_id: Option<String>,
        document_path: Option<String>,
    ) -> Result<SourceDescriptor, RuntimeError> {
        let epoch = self.source_epoch();
        let project = fs::canonicalize(&project_path).map_err(|_| unavailable())?;
        if self.sources().epoch(self.source_consumer()) != epoch
            || !self.admits_source_project(&project)
        {
            return Err(RuntimeError::AddressDenied);
        }
        let (target, facts, path) = match kind {
            SourceKind::SkillDocument | SourceKind::SkillImage | SourceKind::SkillPlayback => {
                let item_id = item_id.ok_or(RuntimeError::AddressDenied)?;
                let scope = resolve_registered_owner(&project, space_id.as_deref())
                    .map_err(|_| RuntimeError::AddressDenied)?;
                let proof = self
                    .context_source_admission(&project, &scope.space_path, &item_id)
                    .ok_or(RuntimeError::AddressDenied)?;
                let skill_kind = if kind == SourceKind::SkillDocument {
                    SkillFileKind::Document
                } else {
                    SkillFileKind::Media
                };
                let path =
                    skill_files::resolve_skill_file(proof.directory(), &target_path, skill_kind)
                        .map_err(|_| unavailable())?;
                let facts = if kind == SourceKind::SkillDocument {
                    SourceFacts::Document(
                        inspect_local_document_source(&path)
                            .map_err(document_error)?
                            .descriptor,
                    )
                } else {
                    let descriptor = inspect_local_media_source(&path)
                        .map_err(media_error)?
                        .descriptor;
                    media_facts(descriptor, kind == SourceKind::SkillPlayback)?
                };
                (
                    Target::Skill {
                        space_id: scope.space_id,
                        space_path: scope.space_path,
                        proof,
                        relative: target_path,
                        kind: skill_kind,
                    },
                    facts,
                    path,
                )
            }
            SourceKind::Asset
            | SourceKind::Image
            | SourceKind::Document
            | SourceKind::Playback
            | SourceKind::PlaybackAsset => {
                let (space_id, path) =
                    if matches!(kind, SourceKind::Asset | SourceKind::PlaybackAsset) {
                        resolve_asset(
                            self.index_project_runtime().index(),
                            &project_path,
                            space_id,
                            document_path.as_deref(),
                            &target_path,
                        )
                        .await?
                    } else {
                        (
                            space_id,
                            normalize_repo_relative(&target_path, RootMode::Reject)
                                .map_err(|_| unavailable())?,
                        )
                    };
                let scope = resolve_registered_owner(&project, space_id.as_deref())
                    .map_err(|_| unavailable())?;
                let target = Target::Project {
                    space_id: space_id.clone(),
                    space_path: scope.space_path,
                    path: path.clone(),
                };
                if kind == SourceKind::Document {
                    let s = inspect_document_source(&project, space_id.as_deref(), &path)
                        .map_err(document_error)?;
                    (target, SourceFacts::Document(s.descriptor), s.path)
                } else {
                    let s = inspect_media_source(&project, space_id.as_deref(), &path)
                        .map_err(media_error)?;
                    let resolved =
                        resolve_capability_source(&s.target, &s.descriptor).map_err(media_error)?;
                    (
                        target,
                        media_facts(
                            s.descriptor,
                            matches!(kind, SourceKind::Playback | SourceKind::PlaybackAsset),
                        )?,
                        resolved,
                    )
                }
            }
        };
        let file_identity = same_file::Handle::from_path(path).map_err(|_| unavailable())?;
        if !self.admits_source_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        self.sources().issue(
            Source {
                project,
                consumer: self.source_consumer().into(),
                target,
                facts,
                file_identity,
                terminal: watch::channel(None).0,
            },
            epoch,
        )
    }
    async fn content_source_validate(
        &self,
        project_path: String,
        capability_token: String,
    ) -> Result<(), RuntimeError> {
        let project = fs::canonicalize(&project_path).map_err(|_| RuntimeError::AddressDenied)?;
        if !self.admits_source_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        self.sources().validate(
            self.source_consumer(),
            Path::new(&project_path),
            &capability_token,
        )?;
        if !self.admits_source_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }
    async fn content_source_revoke(
        &self,
        project_path: String,
        capability_token: String,
    ) -> Result<(), RuntimeError> {
        self.sources().revoke(
            self.source_consumer(),
            Path::new(&project_path),
            &capability_token,
        );
        Ok(())
    }
}

pub async fn resolve_asset(
    index: &svode_core::index::state::IndexRuntimeState,
    project: &str,
    space_id: Option<String>,
    document: Option<&str>,
    asset: &str,
) -> Result<(Option<String>, String), RuntimeError> {
    let owner = resolve_registered_owner(Path::new(project), space_id.as_deref())
        .map_err(|_| unavailable())?;
    let base = if let Some(doc) = document {
        let rel = normalize_repo_relative(doc, RootMode::Reject).map_err(|_| unavailable())?;
        owner
            .space_path
            .join(rel)
            .parent()
            .ok_or_else(unavailable)?
            .to_path_buf()
    } else {
        owner.space_path
    };
    let asset = Path::new(asset);
    if asset.is_absolute() {
        return Err(RuntimeError::AddressDenied);
    }
    let mut abs = PathBuf::new();
    for component in base.join(asset).components() {
        match component {
            Component::Prefix(p) => abs.push(p.as_os_str()),
            Component::RootDir => abs.push(std::path::MAIN_SEPARATOR.to_string()),
            Component::CurDir => {}
            Component::Normal(p) => abs.push(p),
            Component::ParentDir => {
                if !abs.pop() {
                    return Err(RuntimeError::AddressDenied);
                }
            }
        }
    }
    if !abs.starts_with(&owner.project_path) {
        return Err(RuntimeError::AddressDenied);
    }
    let (key, relative) = index
        .resolve(&owner.project_path, &abs)
        .await
        .map_err(|_| unavailable())?;
    index.dir_for_key(&key).await.map_err(|_| unavailable())?;
    let id = match key {
        IndexKey::Root(_) => None,
        IndexKey::Space { space_id, .. } => Some(space_id),
    };
    Ok((id, relative))
}

fn media_facts(d: MediaSourceDescriptor, playback: bool) -> Result<SourceFacts, RuntimeError> {
    if playback != (d.family != MediaFamily::Image) {
        Err(media_error(MediaSourceError::UnsupportedFormat))
    } else if !playback && d.size_bytes > media::FULL_RESPONSE_LIMIT {
        Err(media_error(MediaSourceError::ResourceLimit {
            limit_bytes: Some(media::FULL_RESPONSE_LIMIT),
            actual_bytes: Some(d.size_bytes),
        }))
    } else {
        Ok(SourceFacts::Media(d))
    }
}
fn document_error(error: DocumentSourceError) -> RuntimeError {
    let value = serde_json::to_value(error).unwrap_or_default();
    RuntimeError::operation("content_source", value)
}
fn media_error(error: MediaSourceError) -> RuntimeError {
    let value = serde_json::to_value(error).unwrap_or_default();
    RuntimeError::operation("content_source", value)
}
fn unavailable() -> RuntimeError {
    media_error(MediaSourceError::SourceUnavailable)
}
pub fn source_changed_error() -> RuntimeError {
    media_error(MediaSourceError::SourceChanged)
}

impl Drop for ContentSourceState {
    fn drop(&mut self) {
        for source in self.sources.get_mut().unwrap().values() {
            source.terminate(StreamEnd::Cancelled)
        }
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    #[tokio::test]
    async fn playback_seek_is_bounded_with_exact_generation_and_retarget() {
        use std::io::Write;
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().canonicalize().unwrap();
        svode_core::space_config::write(
            &project,
            &svode_core::space_config::SpaceConfig {
                name: "Project".into(),
                description: String::new(),
                icon: "folder".into(),
                spaces: None,
                agent: None,
                defaults: None,
                git: None,
                assets: None,
                tree: None,
                extensions: Default::default(),
            },
        )
        .unwrap();
        let path = project.join("track.wav");
        let total = media::FULL_RESPONSE_LIMIT + 5;
        let mut raw = File::create(&path).unwrap();
        raw.write_all(b"RIFF\x24\x00\x00\x00WAVEfmt ").unwrap();
        raw.set_len(total).unwrap();
        raw.seek(SeekFrom::Start(total - 5)).unwrap();
        raw.write_all(b"exact").unwrap();
        drop(raw);
        let make = || Source {
            project: project.clone(),
            consumer: "w".into(),
            target: Target::Project {
                space_id: None,
                space_path: project.clone(),
                path: "track.wav".into(),
            },
            facts: media_facts(
                inspect_media_source(&project, None, "track.wav")
                    .unwrap()
                    .descriptor,
                true,
            )
            .unwrap(),
            file_identity: same_file::Handle::from_path(&path).unwrap(),
            terminal: watch::channel(None).0,
        };
        let state = ContentSourceState::default();
        let epoch = state.epoch("w");
        let descriptor = state.issue(make(), epoch).unwrap();
        let token = &descriptor.capability_token;
        assert_eq!(state.metadata("w", &project, token).unwrap().size(), total);
        assert!(state.open("w", &project, token).is_err());
        assert!(
            state
                .open_range("other", &project, token, total - 5, 5)
                .is_err()
        );
        assert!(state.open_range("w", &project, token, total, 1).is_err());
        let mut reader = state
            .open_range("w", &project, token, total - 5, 5)
            .unwrap();
        let distinct = state.issue(make(), epoch).unwrap();
        for other in [token, &distinct.capability_token] {
            assert!(matches!(
                state.open_range("w", &project, other, 0, 1),
                Err(RuntimeError::TransportBusy)
            ));
        }
        let mut bytes = vec![];
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"exact");
        drop(reader);
        let mut second = state
            .open_range("w", &project, &distinct.capability_token, 0, 8)
            .unwrap();
        let cancelled = second.cancelled();
        state.revoke_consumer("w");
        assert_eq!(cancelled.await, StreamEnd::Cancelled);
        assert!(second.read_to_end(&mut vec![]).await.is_err());
        assert!(state.issue(make(), epoch).is_err());
        assert!(state.open_range("w", &project, token, 0, 1).is_err());
    }

    #[tokio::test]
    async fn embedded_consumer_retarget_revokes_open_bytes_and_late_issue() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().canonicalize().unwrap();
        svode_core::space_config::write(
            &project,
            &svode_core::space_config::SpaceConfig {
                name: "Project".into(),
                description: String::new(),
                icon: "folder".into(),
                spaces: None,
                agent: None,
                defaults: None,
                git: None,
                assets: None,
                tree: None,
                extensions: Default::default(),
            },
        )
        .unwrap();
        let path = project.join("file.pdf");
        fs::write(&path, b"%PDF sample").unwrap();
        let make = || Source {
            project: project.clone(),
            consumer: "window-a".into(),
            target: Target::Project {
                space_id: None,
                space_path: project.clone(),
                path: "file.pdf".into(),
            },
            facts: SourceFacts::Document(
                inspect_document_source(&project, None, "file.pdf")
                    .unwrap()
                    .descriptor,
            ),
            file_identity: same_file::Handle::from_path(&path).unwrap(),
            terminal: watch::channel(None).0,
        };
        let state = ContentSourceState::default();
        let epoch = state.epoch("window-a");
        let descriptor = state.issue(make(), epoch).unwrap();
        let token = &descriptor.capability_token;
        let renderer_epoch = state.epoch("actual-renderer");
        state
            .with_current_file_at(
                ("window-a", epoch),
                &project,
                token,
                Some(("actual-renderer", renderer_epoch)),
                || Ok(()),
            )
            .unwrap();
        state.revoke_consumer("actual-renderer");
        assert!(
            state
                .with_current_file_at(
                    ("window-a", epoch),
                    &project,
                    token,
                    Some(("actual-renderer", renderer_epoch)),
                    || -> Result<(), RuntimeError> {
                        panic!("old renderer cannot publish a private source")
                    }
                )
                .is_err()
        );
        // The private source epoch alone has not changed: the second fence
        // must reject publication rather than relying on a token revocation.
        assert!(state.validate("window-a", &project, token).is_ok());
        assert!(state.open_for_consumer("window-b", token).is_err());
        assert!(
            state
                .with_current_file(
                    "window-b",
                    &project,
                    token,
                    epoch,
                    || -> Result<(), RuntimeError> { panic!("foreign file publication") }
                )
                .is_err()
        );
        std::thread::scope(|scope| {
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            state
                .with_current_file("window-a", &project, token, epoch, || {
                    let state = &state;
                    scope.spawn(move || {
                        started_tx.send(()).unwrap();
                        state.revoke_consumer("window-a");
                        done_tx.send(()).unwrap();
                    });
                    started_rx.recv().unwrap();
                    assert!(
                        done_rx.try_recv().is_err(),
                        "revoke waits for publication fence"
                    );
                    Ok(())
                })
                .unwrap();
            done_rx.recv().unwrap();
        });
        assert!(
            state
                .with_current_file(
                    "window-a",
                    &project,
                    token,
                    epoch,
                    || -> Result<(), RuntimeError> { panic!("retired file publication") }
                )
                .is_err()
        );
        // New exact source in new epoch is independent of the retired token.
        let epoch = state.epoch("window-a");
        let descriptor = state.issue(make(), epoch).unwrap();
        let token = &descriptor.capability_token;
        let mut file = state.open_for_consumer("window-a", token).unwrap();
        let mut bytes = vec![];
        file.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"%PDF sample");
        let mut file = state.open_for_consumer("window-a", token).unwrap();
        state.revoke_consumer("window-a");
        assert!(file.read_to_end(&mut vec![]).await.is_err());
        assert!(state.open_for_consumer("window-a", token).is_err());
        assert!(state.issue(make(), epoch).is_err());
    }
    #[tokio::test]
    async fn ordinary_project_source_does_not_follow_relocated_space_with_same_inode() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().canonicalize().unwrap();
        let child = project.join("child");
        let moved = project.join("moved");
        fs::create_dir_all(&child).unwrap();
        let mut config = svode_core::space_config::SpaceConfig::named("Project");
        config.spaces = Some(vec![svode_core::space_config::SpaceRef {
            id: "child".into(),
            path: "child".into(),
            repo: None,
            extensions: Default::default(),
        }]);
        svode_core::space_config::write(&project, &config).unwrap();
        svode_core::space_config::write(
            &child,
            &svode_core::space_config::SpaceConfig::named("Child"),
        )
        .unwrap();
        let path = child.join("file.pdf");
        fs::write(&path, b"%PDF same inode").unwrap();
        let identity = same_file::Handle::from_path(&path).unwrap();
        let state = ContentSourceState::default();
        let descriptor = state
            .issue(
                Source {
                    project: project.clone(),
                    consumer: "w".into(),
                    target: Target::Project {
                        space_id: Some("child".into()),
                        space_path: child.clone(),
                        path: "file.pdf".into(),
                    },
                    facts: SourceFacts::Document(
                        inspect_document_source(&project, Some("child"), "file.pdf")
                            .unwrap()
                            .descriptor,
                    ),
                    file_identity: same_file::Handle::from_path(&path).unwrap(),
                    terminal: watch::channel(None).0,
                },
                state.epoch("w"),
            )
            .unwrap();
        let token = &descriptor.capability_token;
        let mut stream = state.open("w", &project, token).unwrap();
        stream.read_exact(&mut [0u8; 2]).await.unwrap();
        fs::rename(&child, &moved).unwrap();
        let mut relocated = config.clone();
        relocated.spaces.as_mut().unwrap()[0].path = "moved".into();
        svode_core::space_config::write(&project, &relocated).unwrap();
        assert_eq!(
            same_file::Handle::from_path(moved.join("file.pdf")).unwrap(),
            identity
        );
        assert!(stream.read_to_end(&mut vec![]).await.is_err());
        assert!(state.validate("w", &project, token).is_err());
        fs::rename(&moved, &child).unwrap();
        svode_core::space_config::write(&project, &config).unwrap();
        assert!(state.open("w", &project, token).is_err());
    }

    #[tokio::test]
    async fn skill_source_proof_is_exact_scope_and_revoke_interrupts_same_bytes() {
        use svode_core::agent_context::model::{
            AgentContextSnapshotContent, ContextItem, ContextItemKind, ContextLocation,
            ContextLocationKind, ContextSkillFacts, MarkdownPreview, SourceHealth,
        };
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().canonicalize().unwrap();
        let child = project.join("child");
        let folder = project.join("skill");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&folder).unwrap();
        let mut config = svode_core::space_config::SpaceConfig::named("Project");
        config.spaces = Some(vec![svode_core::space_config::SpaceRef {
            id: "child".into(),
            path: "child".into(),
            repo: None,
            extensions: Default::default(),
        }]);
        svode_core::space_config::write(&project, &config).unwrap();
        let path = folder.join("guide.pdf");
        fs::write(&path, b"%PDF synthetic").unwrap();
        fs::write(
            folder.join("SKILL.md"),
            "---\nname: review\ndescription: Review\n---\n",
        )
        .unwrap();
        let item = ContextItem {
            id: "skill:review".into(),
            kind: ContextItemKind::Skill,
            name: "review".into(),
            description: None,
            path: folder.join("SKILL.md").to_string_lossy().into_owned(),
            owner_root: project.to_string_lossy().into_owned(),
            location: ContextLocation {
                kind: ContextLocationKind::Absolute,
                path: folder.to_string_lossy().into_owned(),
            },
            modified_at: None,
            health: SourceHealth::Normal,
            health_reasons: Vec::new(),
            providers: Vec::new(),
            unapplied: None,
            idle_readers: Vec::new(),
            rejections: Vec::new(),
            sources: Vec::new(),
            preview: MarkdownPreview {
                markdown: String::new(),
                truncated: false,
                bytes_read: 0,
                total_bytes: 0,
            },
            references: Vec::new(),
            skill: Some(ContextSkillFacts {
                directory: folder.to_string_lossy().into_owned(),
                has_files: true,
                license: None,
                compatibility: None,
                metadata: None,
                allowed_tools: None,
            }),
            plugin: None,
            mcp: None,
            components: Vec::new(),
            icon: None,
            managed_by_svode: false,
        };
        let content = |target: &Path, include: bool| AgentContextSnapshotContent {
            project_root: project.to_string_lossy().into_owned(),
            target_root: target.to_string_lossy().into_owned(),
            repository_root: project.to_string_lossy().into_owned(),
            enabled_agents: Vec::new(),
            items: if include { vec![item.clone()] } else { vec![] },
            diagnostics: Vec::new(),
            observed_project_paths: Vec::new(),
            observed_personal_paths: Vec::new(),
        };
        let catalogue = crate::agent_context::state::AgentContextState::default();
        let state = ContentSourceState::default();
        let epoch = state.epoch("w");
        let root_snapshot = catalogue
            .publish("root".into(), content(&project, true))
            .unwrap();
        catalogue
            .publish("child".into(), content(&child, true))
            .unwrap();
        state.publish_skill_handles("w", &catalogue, &root_snapshot, epoch);
        assert!(
            state
                .skill_handle("w", &project, &project, &item.id)
                .is_some()
        );
        assert!(
            state
                .skill_handle("w", &project, &child, &item.id)
                .is_none()
        );
        let proof = catalogue
            .skill_read_admission(&project, &project, &item.id)
            .unwrap();
        let other = catalogue
            .skill_read_admission(&project, &child, &item.id)
            .unwrap();
        let child_descriptor = state
            .issue(
                Source {
                    project: project.clone(),
                    consumer: "w".into(),
                    target: Target::Skill {
                        space_id: Some("child".into()),
                        space_path: child.clone(),
                        proof: other.clone(),
                        relative: "guide.pdf".into(),
                        kind: SkillFileKind::Document,
                    },
                    facts: SourceFacts::Document(
                        inspect_local_document_source(&path).unwrap().descriptor,
                    ),
                    file_identity: same_file::Handle::from_path(&path).unwrap(),
                    terminal: watch::channel(None).0,
                },
                epoch,
            )
            .unwrap();
        let child_token = &child_descriptor.capability_token;
        let mut child_reader = state.open("w", &project, child_token).unwrap();
        let mut prefix = [0u8; 2];
        child_reader.read_exact(&mut prefix).await.unwrap();
        let mut removed = config.clone();
        removed.spaces = Some(vec![]);
        svode_core::space_config::write(&project, &removed).unwrap();
        assert!(other.valid(), "catalogue did not republish");
        assert!(child.exists());
        assert_eq!(fs::read(&path).unwrap(), b"%PDF synthetic");
        assert!(child_reader.read_to_end(&mut vec![]).await.is_err());
        assert!(state.validate("w", &project, child_token).is_err());
        svode_core::space_config::write(&project, &config).unwrap();
        assert!(state.open("w", &project, child_token).is_err());

        let descriptor = state
            .issue(
                Source {
                    project: project.clone(),
                    consumer: "w".into(),
                    target: Target::Skill {
                        space_id: None,
                        space_path: project.clone(),
                        proof: proof.clone(),
                        relative: "guide.pdf".into(),
                        kind: SkillFileKind::Document,
                    },
                    facts: SourceFacts::Document(
                        inspect_local_document_source(&path).unwrap().descriptor,
                    ),
                    file_identity: same_file::Handle::from_path(&path).unwrap(),
                    terminal: watch::channel(None).0,
                },
                epoch,
            )
            .unwrap();
        let token = &descriptor.capability_token;
        let mut file = state.open("w", &project, token).unwrap();
        let mut prefix = [0u8; 2];
        file.read_exact(&mut prefix).await.unwrap();
        catalogue
            .publish("root".into(), content(&project, true))
            .unwrap();
        catalogue
            .publish("child".into(), content(&child, false))
            .unwrap();
        assert!(proof.valid());
        assert!(!other.valid());
        let cancelled = file.cancelled();
        catalogue
            .publish("root".into(), content(&project, false))
            .unwrap();
        assert_eq!(cancelled.await, StreamEnd::SourceFailed);
        assert!(file.read_to_end(&mut vec![]).await.is_err());
        let fresh_snapshot = catalogue
            .publish("root".into(), content(&project, true))
            .unwrap();
        assert!(!proof.valid());
        assert!(
            state
                .skill_handle("w", &project, &project, &item.id)
                .is_none()
        );
        assert!(
            catalogue
                .skill_read_admission(&project, &project, &item.id)
                .unwrap()
                .valid()
        );
        assert!(state.validate("w", &project, token).is_err());
        state.revoke_consumer("w");
        state.publish_skill_handles("w", &catalogue, &fresh_snapshot, epoch);
        assert!(
            state
                .skill_handle("w", &project, &project, &item.id)
                .is_none()
        );
    }
}
