//! One exact-source owner for ordinary document and image delivery. The host
//! issues opaque, consumer-scoped capabilities; transports only deliver bytes.
pub mod document;
pub mod html_encoding;
pub mod media;

use crate::agent_context::host::ContextHost;
use crate::attachments::source::resolve_registered_owner;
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
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll};
use svode_core::agent_context::scanner::skill_files::{self, SkillFileKind};
use svode_core::git::path::{RootMode, normalize_repo_relative};
use svode_core::index::IndexKey;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

operations! {
    capability ContentSource;
    trait ContentSourceOperations {
        Issue => content_source_issue(project_path: String, space_id: Option<String>, target_path: String, kind: SourceKind, item_id: Option<String>, document_path: Option<String>)
            -> SourceDescriptor, RuntimeError; Project, Read;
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
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum SourceFacts {
    Document(DocumentSourceDescriptor),
    Image(MediaSourceDescriptor),
}

impl SourceFacts {
    pub fn size(&self) -> u64 {
        match self {
            Self::Document(d) => d.size_bytes,
            Self::Image(d) => d.size_bytes,
        }
    }
    pub fn mime(&self) -> &'static str {
        match self {
            Self::Image(d) => d.mime_type,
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
}

#[derive(Clone)]
enum Target {
    Project {
        space_id: Option<String>,
        path: String,
    },
    Skill {
        item_id: String,
        relative: String,
        folder: PathBuf,
        kind: SkillFileKind,
    },
}

struct Source {
    project: PathBuf,
    consumer: String,
    target: Target,
    facts: SourceFacts,
    file_identity: same_file::Handle,
    alive: AtomicBool,
}

/// The shared source holder: one instance per authenticated channel on the
/// host or one window-labelled instance on the embedded runtime. Nothing is
/// retained across a connection's lifetime.
#[derive(Default)]
pub struct ContentSourceState {
    sources: Mutex<HashMap<String, Arc<Source>>>,
    epochs: Mutex<HashMap<String, u64>>,
    issued_skills: Mutex<HashMap<(String, PathBuf), HashSet<String>>>,
}
impl ContentSourceState {
    /// Embedded consumers have a window-specific catalogue admission,
    /// just as the standalone client holds its issued Context handles.
    pub fn publish_skill_handles(
        &self,
        consumer: &str,
        snapshot: &svode_core::agent_context::model::AgentContextSnapshot,
    ) {
        use svode_core::agent_context::model::ContextItemKind;
        let Ok(project) = fs::canonicalize(&snapshot.content.project_root) else {
            return;
        };
        let items = snapshot
            .content
            .items
            .iter()
            .flat_map(|item| std::iter::once(item).chain(&item.components))
            .filter(|item| item.kind == ContextItemKind::Skill)
            .map(|item| item.id.clone());
        self.issued_skills
            .lock()
            .unwrap()
            .entry((consumer.into(), project))
            .or_default()
            .extend(items);
    }
    pub fn admits_skill_handle(&self, consumer: &str, project: &Path, item_id: &str) -> bool {
        self.issued_skills
            .lock()
            .unwrap()
            .get(&(consumer.into(), project.to_owned()))
            .is_some_and(|ids| ids.contains(item_id))
    }

    fn epoch(&self, consumer: &str) -> u64 {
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
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let (source_space_relative, source_path) = match &source.target {
            Target::Project { space_id, path } => {
                let scope = resolve_registered_owner(&source.project, space_id.as_deref())
                    .map_err(|_| unavailable())?;
                let relative = scope
                    .space_path
                    .strip_prefix(&source.project)
                    .map_err(|_| RuntimeError::AddressDenied)?;
                let relative = svode_core::git::path::path_to_repo_path(relative, RootMode::Allow)
                    .map_err(|_| RuntimeError::AddressDenied)?;
                (Some(relative), Some(path.clone()))
            }
            Target::Skill { .. } => (None, None),
        };
        let descriptor = SourceDescriptor {
            facts: source.facts.clone(),
            capability_token: token.clone(),
            source_space_relative,
            source_path,
        };
        self.sources.lock().unwrap().insert(token, Arc::new(source));
        Ok(descriptor)
    }
    fn get(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
    ) -> Result<Arc<Source>, RuntimeError> {
        let project = fs::canonicalize(project).map_err(|_| RuntimeError::AddressDenied)?;
        self.sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|source| {
                source.consumer == consumer
                    && source.project == project
                    && source.alive.load(Ordering::Acquire)
            })
            .cloned()
            .ok_or(RuntimeError::AddressDenied)
    }
    pub fn revoke(&self, consumer: &str, project: &Path, token: &str) {
        let Ok(project) = fs::canonicalize(project) else {
            return;
        };
        let mut sources = self.sources.lock().unwrap();
        if sources
            .get(token)
            .is_some_and(|source| source.consumer == consumer && source.project == project)
        {
            if let Some(source) = sources.remove(token) {
                source.alive.store(false, Ordering::Release)
            }
        }
    }
    pub fn revoke_consumer(&self, consumer: &str) {
        let mut epochs = self.epochs.lock().unwrap();
        *epochs.entry(consumer.into()).or_default() += 1;
        self.issued_skills
            .lock()
            .unwrap()
            .retain(|(owner, _), _| owner != consumer);
        self.sources.lock().unwrap().retain(|_, source| {
            if source.consumer == consumer {
                source.alive.store(false, Ordering::Release);
                false
            } else {
                true
            }
        });
    }
    pub fn validate(
        &self,
        context: &crate::agent_context::state::AgentContextState,
        consumer: &str,
        project: &Path,
        token: &str,
    ) -> Result<(), RuntimeError> {
        let source = self.get(consumer, project, token)?;
        source
            .resolve(context)
            .map(|_| ())
            .inspect_err(|_| source.alive.store(false, Ordering::Release))
    }
    pub fn open_for_consumer(
        &self,
        context: &crate::agent_context::state::AgentContextState,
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
        self.open(context, consumer, &project, token)
    }
    pub fn open(
        &self,
        context: &crate::agent_context::state::AgentContextState,
        consumer: &str,
        project: &Path,
        token: &str,
    ) -> Result<GuardedFile, RuntimeError> {
        let source = self.get(consumer, project, token)?;
        if matches!(&source.facts,SourceFacts::Document(d) if d.format.source_limit().is_none()) {
            return Err(document_error(DocumentSourceError::UnsupportedFormat));
        }
        let path = source
            .resolve(context)
            .inspect_err(|_| source.alive.store(false, Ordering::Release))?;
        let file = File::open(&path).map_err(|_| unavailable())?;
        if same_file::Handle::from_file(file.try_clone().map_err(|_| unavailable())?)
            .map_err(|_| unavailable())?
            != source.file_identity
        {
            return Err(changed());
        }
        let len = source.facts.size();
        Ok(GuardedFile {
            file: tokio::fs::File::from_std(file).take(len),
            source,
            path,
            remaining: len,
            checked_end: false,
        })
    }
}

impl Source {
    fn resolve(
        &self,
        context: &crate::agent_context::state::AgentContextState,
    ) -> Result<PathBuf, RuntimeError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(RuntimeError::AddressDenied);
        }
        if let Target::Skill {
            item_id, folder, ..
        } = &self.target
            && context
                .skill_directory_in_project(&self.project, item_id)
                .as_deref()
                != Some(folder)
        {
            return Err(RuntimeError::AddressDenied);
        }
        self.resolve_target()
    }
    fn resolve_target(&self) -> Result<PathBuf, RuntimeError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(RuntimeError::AddressDenied);
        }
        let path = match (&self.target, &self.facts) {
            (Target::Project { space_id, path }, SourceFacts::Document(d)) => {
                let source = inspect_document_source(&self.project, space_id.as_deref(), path)
                    .map_err(document_error)?;
                if source.descriptor.generation != d.generation {
                    return Err(changed());
                }
                source.path
            }
            (Target::Project { space_id, path }, SourceFacts::Image(d)) => {
                let target = media::MediaSourceTarget::Project {
                    project_path: self.project.clone(),
                    space_id: space_id.clone(),
                    target_path: path.clone(),
                };
                resolve_capability_source(&target, d).map_err(media_error)?
            }
            (
                Target::Skill {
                    item_id: _,
                    relative,
                    folder,
                    kind,
                },
                facts,
            ) => {
                let path = skill_files::resolve_skill_file(folder, relative, *kind)
                    .map_err(|_| unavailable())?;
                match facts {
                    SourceFacts::Document(d) => {
                        let current =
                            inspect_local_document_source(&path).map_err(document_error)?;
                        if current.descriptor.generation != d.generation {
                            return Err(changed());
                        }
                    }
                    SourceFacts::Image(d) => {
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
            return Err(changed());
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
    remaining: u64,
    checked_end: bool,
}
impl GuardedFile {
    pub fn length(&self) -> u64 {
        self.source.facts.size()
    }
    pub fn mime(&self) -> &'static str {
        self.source.facts.mime()
    }
    fn confirm(&self) -> bool {
        let valid = self
            .source
            .resolve_target()
            .is_ok_and(|path| path == self.path);
        if !valid {
            self.source.alive.store(false, Ordering::Release)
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
        if !self.source.alive.load(Ordering::Acquire) {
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
                    return Poll::Ready(Err(io::Error::other("source shortened")));
                }
                self.remaining -= read;
                if self.remaining == 0 && !self.confirm() {
                    return Poll::Ready(Err(io::Error::other("source changed")));
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

pub trait ContentSourceHost: ContextHost + IndexHost {
    fn sources(&self) -> &ContentSourceState;
    fn source_consumer(&self) -> &str;
}

impl<T: ContentSourceHost + Sync> ContentSourceOperations for T {
    async fn content_source_issue(
        &self,
        project_path: String,
        space_id: Option<String>,
        target_path: String,
        kind: SourceKind,
        item_id: Option<String>,
        document_path: Option<String>,
    ) -> Result<SourceDescriptor, RuntimeError> {
        let epoch = self.sources().epoch(self.source_consumer());
        let project = fs::canonicalize(&project_path).map_err(|_| unavailable())?;
        let (target, facts, path) = match kind {
            SourceKind::SkillDocument | SourceKind::SkillImage => {
                let item_id = item_id.ok_or(RuntimeError::AddressDenied)?;
                if !self.admits_context_handle_for_project(&project, &item_id) {
                    return Err(RuntimeError::AddressDenied);
                }
                let folder = self
                    .context()
                    .skill_directory_in_project(&project, &item_id)
                    .ok_or(RuntimeError::AddressDenied)?;
                let skill_kind = if kind == SourceKind::SkillDocument {
                    SkillFileKind::Document
                } else {
                    SkillFileKind::Media
                };
                let path = skill_files::resolve_skill_file(&folder, &target_path, skill_kind)
                    .map_err(|_| unavailable())?;
                let facts = if kind == SourceKind::SkillDocument {
                    SourceFacts::Document(
                        inspect_local_document_source(&path)
                            .map_err(document_error)?
                            .descriptor,
                    )
                } else {
                    image_facts(
                        inspect_local_media_source(&path)
                            .map_err(media_error)?
                            .descriptor,
                    )?
                };
                (
                    Target::Skill {
                        item_id,
                        relative: target_path,
                        folder,
                        kind: skill_kind,
                    },
                    facts,
                    path,
                )
            }
            SourceKind::Asset | SourceKind::Image | SourceKind::Document => {
                let (space_id, path) = if kind == SourceKind::Asset {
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
                let target = Target::Project {
                    space_id: space_id.clone(),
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
                    (target, image_facts(s.descriptor)?, resolved)
                }
            }
        };
        let file_identity = same_file::Handle::from_path(path).map_err(|_| unavailable())?;
        self.sources().issue(
            Source {
                project,
                consumer: self.source_consumer().into(),
                target,
                facts,
                file_identity,
                alive: AtomicBool::new(true),
            },
            epoch,
        )
    }
    async fn content_source_validate(
        &self,
        project_path: String,
        capability_token: String,
    ) -> Result<(), RuntimeError> {
        self.sources().validate(
            self.context(),
            self.source_consumer(),
            Path::new(&project_path),
            &capability_token,
        )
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

fn image_facts(d: MediaSourceDescriptor) -> Result<SourceFacts, RuntimeError> {
    if d.family != MediaFamily::Image {
        Err(media_error(MediaSourceError::UnsupportedFormat))
    } else if d.size_bytes > media::FULL_RESPONSE_LIMIT {
        Err(media_error(MediaSourceError::ResourceLimit {
            limit_bytes: Some(media::FULL_RESPONSE_LIMIT),
            actual_bytes: Some(d.size_bytes),
        }))
    } else {
        Ok(SourceFacts::Image(d))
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
fn changed() -> RuntimeError {
    media_error(MediaSourceError::SourceChanged)
}

impl Drop for ContentSourceState {
    fn drop(&mut self) {
        for source in self.sources.get_mut().unwrap().values() {
            source.alive.store(false, Ordering::Release)
        }
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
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
                path: "file.pdf".into(),
            },
            facts: SourceFacts::Document(
                inspect_document_source(&project, None, "file.pdf")
                    .unwrap()
                    .descriptor,
            ),
            file_identity: same_file::Handle::from_path(&path).unwrap(),
            alive: AtomicBool::new(true),
        };
        let state = ContentSourceState::default();
        let context = crate::agent_context::state::AgentContextState::new();
        let epoch = state.epoch("window-a");
        let descriptor = state.issue(make(), epoch).unwrap();
        let token = &descriptor.capability_token;
        assert!(
            state
                .open_for_consumer(&context, "window-b", token)
                .is_err()
        );
        let mut file = state
            .open_for_consumer(&context, "window-a", token)
            .unwrap();
        let mut bytes = vec![];
        file.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"%PDF sample");
        let mut file = state
            .open_for_consumer(&context, "window-a", token)
            .unwrap();
        state.revoke_consumer("window-a");
        assert!(file.read_to_end(&mut vec![]).await.is_err());
        assert!(
            state
                .open_for_consumer(&context, "window-a", token)
                .is_err()
        );
        assert!(state.issue(make(), epoch).is_err());
    }
}
