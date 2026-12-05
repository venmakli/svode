//! Live, capability-scoped web roots. HTTP is a client presentation concern;
//! every resource is selected, prepared and guarded on the source machine.
use super::web_html::{
    self, HtmlDocumentInput, device_wide_roots, has_hidden_component, is_document_change,
    observe_outside, render_entry, resolve_html_document,
};
use super::{ContentSourceHost, ContentSourceState, document_error, source_changed_error};
use crate::RuntimeError;
use crate::agent_context::state::SkillReadAdmission;
use crate::attachments::source::resolve_registered_owner;
use crate::channel::StreamEnd;
use crate::watcher::{ByteSourceChanges, ByteSourceObservation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Cursor, Read as _},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll},
    time::{Instant, SystemTime},
};
use svode_core::agent_context::scanner::skill_files::{self, SkillFileKind};
use svode_core::apps::manifest::{
    APP_MANIFEST_NAME, ValidatedRuntime, read_and_validate_manifest, resolve_app_owner,
};
use svode_core::git::path::{RootMode, normalize_repo_relative, path_to_repo_path};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::sync::watch;

pub use super::web_html::HtmlTheme as Theme;

const MAX_PREPARED: usize = 4;
const PREPARE_LIFETIME: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WebSourceKind {
    Html,
    SkillHtml,
    StaticApp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSourceDescriptor {
    pub capability_token: String,
    /// URL path relative to the issued root, never a machine path.
    pub entry: String,
    pub size_bytes: Option<u64>,
    pub modified_at: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebResourceDescriptor {
    pub length: u64,
    pub mime: String,
    pub ticket: Option<String>,
}

enum Admission {
    Space {
        project: PathBuf,
        space_id: Option<String>,
        space: PathBuf,
        path: String,
    },
    Skill {
        project: PathBuf,
        space_id: Option<String>,
        space: PathBuf,
        proof: SkillReadAdmission,
        path: String,
    },
    App {
        project: PathBuf,
        space_id: Option<String>,
        space: PathBuf,
        owner: String,
        manifest: PathBuf,
        manifest_generation: [u8; 32],
        manifest_identity: same_file::Handle,
        entry_path: String,
    },
    Local {
        path: PathBuf,
    },
    Session {
        proof: Box<super::session::SessionSourceProof>,
        scope: SessionWebScope,
    },
}

#[derive(Clone, Copy)]
enum Profile {
    Document { single_file: bool },
    App,
}

struct Resolved {
    outside: bool,
    size_bytes: Option<u64>,
    modified_at: Option<String>,
    root: PathBuf,
    entry: PathBuf,
    profile: Profile,
    admission: Admission,
}

pub type Notify = Arc<dyn Fn(&str, bool) + Send + Sync>;

struct WebSource {
    consumer: String,
    // Local absolute HTML has no project authority, only its device consumer.
    project: Option<PathBuf>,
    root: PathBuf,
    root_identity: same_file::Handle,
    entry: PathBuf,
    entry_relative: String,
    session_version: Mutex<Option<SessionEntryVersion>>,
    profile: Profile,
    admission: Admission,
    admitted_at: OnceLock<Instant>,
    terminal: watch::Sender<Option<StreamEnd>>,
    revision: watch::Sender<u64>,
    observer: Mutex<Option<notify::RecommendedWatcher>>,
    watch_leases: Mutex<Vec<crate::watcher::WatchLease>>,
    registry: std::sync::Weak<Mutex<HashMap<String, Arc<WebSource>>>>,
    notify: Notify,
    prepared: Mutex<HashMap<String, Prepared>>,
}

#[derive(Default)]
pub(super) struct WebSources {
    sources: Arc<Mutex<HashMap<String, Arc<WebSource>>>>,
}

fn token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}
fn failure(kind: &'static str) -> RuntimeError {
    RuntimeError::operation(
        "content_source",
        serde_json::json!({"kind":kind,"message":"Web source is unavailable"}),
    )
}
fn missing() -> RuntimeError {
    failure("source_missing")
}
fn denied() -> RuntimeError {
    failure("path_unresolved")
}
fn file_generation(path: &Path) -> Result<[u8; 32], RuntimeError> {
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
        return Err(denied());
    }
    let file = File::open(path).map_err(|_| missing())?;
    let identity = same_file::Handle::from_file(file.try_clone().map_err(|_| denied())?)
        .map_err(|_| denied())?;
    let mut bytes = Vec::new();
    std::io::Read::take(file, 64 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| missing())?;
    if bytes.len() > 64 * 1024
        || same_file::Handle::from_path(path).ok().as_ref() != Some(&identity)
    {
        return Err(denied());
    }
    Ok(Sha256::digest(bytes).into())
}

fn resolve_static(
    project: &Path,
    space_id: Option<&str>,
    owner: &str,
) -> Result<Resolved, RuntimeError> {
    let registered = resolve_registered_owner(project, space_id).map_err(|_| denied())?;
    let owner_path = resolve_app_owner(project, space_id, owner)
        .map_err(|_| denied())?
        .owner_path;
    let manifest = owner_path.join(APP_MANIFEST_NAME);
    let manifest_generation = file_generation(&manifest)?;
    let manifest_identity = same_file::Handle::from_path(&manifest).map_err(|_| denied())?;
    let Some(Ok(ValidatedRuntime::Static { public_root, entry })) =
        read_and_validate_manifest(&owner_path).map_err(|_| denied())?
    else {
        return Err(failure("static_manifest_unavailable"));
    };
    let declared_root = owner_path.join(public_root);
    if !fs::symlink_metadata(&declared_root)
        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
    {
        return Err(failure("static_public_root_unavailable"));
    }
    let root = fs::canonicalize(declared_root).map_err(|_| denied())?;
    if !root.starts_with(&owner_path) {
        return Err(denied());
    }
    let entry_path = entry;
    let declared_entry = root.join(&entry_path);
    if !fs::symlink_metadata(&declared_entry)
        .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
    {
        return Err(failure("static_entry_unavailable"));
    }
    let entry = fs::canonicalize(declared_entry).map_err(|_| denied())?;
    if !entry.starts_with(&root) || file_generation(&manifest)? != manifest_generation {
        return Err(denied());
    }
    Ok(Resolved {
        outside: false,
        size_bytes: None,
        modified_at: None,
        root,
        entry,
        profile: Profile::App,
        admission: Admission::App {
            project: project.to_path_buf(),
            space_id: space_id.map(str::to_owned),
            space: registered.space_path,
            owner: owner.to_owned(),
            manifest,
            manifest_generation,
            manifest_identity,
            entry_path,
        },
    })
}

fn resolve_document(
    project: &Path,
    space_id: Option<&str>,
    path: &str,
    proof: Option<SkillReadAdmission>,
) -> Result<Resolved, RuntimeError> {
    let registered = resolve_registered_owner(project, space_id).map_err(|_| denied())?;
    let (input, admission) = if let Some(proof) = proof {
        web_html::reject_symlink_components(proof.directory(), Path::new(path))
            .map_err(document_error)?;
        let entry =
            skill_files::resolve_skill_file(proof.directory(), path, SkillFileKind::Document)
                .map_err(|_| denied())?;
        (
            HtmlDocumentInput::Local {
                path: entry.to_string_lossy().into_owned(),
            },
            Admission::Skill {
                project: project.to_path_buf(),
                space_id: space_id.map(str::to_owned),
                space: registered.space_path,
                proof,
                path: path.to_owned(),
            },
        )
    } else {
        (
            HtmlDocumentInput::Space {
                project_path: project.to_string_lossy().into_owned(),
                space_id: space_id.map(str::to_owned),
                target_path: path.to_owned(),
            },
            Admission::Space {
                project: project.to_path_buf(),
                space_id: space_id.map(str::to_owned),
                space: registered.space_path,
                path: path.to_owned(),
            },
        )
    };
    let doc = resolve_html_document(&input, &device_wide_roots()).map_err(document_error)?;
    Ok(Resolved {
        outside: doc.outside_project,
        size_bytes: Some(doc.size_bytes),
        modified_at: Some(doc.modified_at),
        root: doc.root,
        entry: doc.entry,
        profile: Profile::Document {
            single_file: doc.single_file,
        },
        admission,
    })
}

/// The actual registered boundary of an admitted session file. Custody
/// and a file in another registered copy are deliberately single-file.
#[derive(Clone, PartialEq, Eq)]
struct SessionWebScope {
    registered: Option<PathBuf>,
    space: Option<PathBuf>,
    space_id: Option<String>,
    single_file: bool,
}

fn resolve_session_document(
    proof: &super::session::SessionSourceProof,
) -> Result<(super::web_html::ResolvedHtmlDocument, SessionWebScope), RuntimeError> {
    let candidate = proof.original_candidate()?;
    let entry = proof.resolve()?;
    let registered = proof.registered_project(&entry)?;
    let mut wide = device_wide_roots();
    wide.push(proof.project().to_owned());
    // Check the literal candidate's final component before canonicalization.
    let local = resolve_html_document(
        &HtmlDocumentInput::Local {
            path: candidate.to_string_lossy().into_owned(),
        },
        &wide,
    )
    .map_err(document_error)?;
    if local.entry != entry {
        return Err(source_changed_error());
    }
    let mut space = None;
    let mut space_id = None;
    let doc = if registered.as_deref() == Some(proof.project()) && !proof.is_custody() {
        let relative = entry.strip_prefix(proof.project()).map_err(|_| denied())?;
        let config = svode_core::space_config::read(proof.project()).map_err(|_| denied())?;
        let first = relative.components().next().ok_or_else(denied)?.as_os_str();
        let child = config
            .spaces
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|child| first == std::ffi::OsStr::new(&child.path));
        let owner = resolve_registered_owner(proof.project(), child.map(|child| child.id.as_str()))
            .map_err(|_| denied())?;
        let relative = path_to_repo_path(
            entry
                .strip_prefix(&owner.space_path)
                .map_err(|_| denied())?,
            RootMode::Reject,
        )
        .map_err(|_| denied())?;
        let doc = resolve_html_document(
            &HtmlDocumentInput::Space {
                project_path: proof.project().to_string_lossy().into_owned(),
                space_id: owner.space_id.clone(),
                target_path: relative,
            },
            &wide,
        )
        .map_err(document_error)?;
        if doc.entry != entry {
            return Err(source_changed_error());
        }
        space = Some(owner.space_path);
        space_id = owner.space_id;
        doc
    } else {
        local
    };
    // The same raw Document policy rejects unavailable LFS content.
    super::inspect_local_document_source(&entry).map_err(document_error)?;
    let single_file = doc.single_file
        || proof.is_custody()
        || (registered.is_some() && registered.as_deref() != Some(proof.project()));
    Ok((
        doc,
        SessionWebScope {
            registered,
            space,
            space_id,
            single_file,
        },
    ))
}

/// A turn's preview row is metadata only, not a resource capability. Its
/// candidate must be a real supported, observable non-App HTML entry.
pub(super) fn session_preview_eligible(
    proof: &super::session::SessionSourceProof,
) -> Result<bool, RuntimeError> {
    let (document, scope) = resolve_session_document(proof)?;
    if scope
        .registered
        .as_deref()
        .is_some_and(|project| project != proof.project())
    {
        return Ok(false);
    }
    if let Some(space) = &scope.space {
        let relative = document.entry.strip_prefix(space).map_err(|_| denied())?;
        if relative.parent().is_some_and(has_hidden_component) {
            return Ok(false);
        }
        let relative = path_to_repo_path(relative, RootMode::Reject).map_err(|_| denied())?;
        return Ok(
            html_app_directory(proof.project(), scope.space_id.as_deref(), &relative)?.is_none(),
        );
    }
    Ok(!document.entry.parent().is_some_and(has_hidden_component))
}

#[derive(Clone, PartialEq, Eq)]
struct SessionEntryVersion {
    identity: Arc<same_file::Handle>,
    generation: String,
}
fn session_entry_version(path: &Path) -> Result<SessionEntryVersion, RuntimeError> {
    let identity = same_file::Handle::from_path(path).map_err(|_| missing())?;
    let inspected = super::inspect_local_document_source(path).map_err(document_error)?;
    if same_file::Handle::from_path(path).ok().as_ref() != Some(&identity) {
        return Err(source_changed_error());
    }
    Ok(SessionEntryVersion {
        identity: Arc::new(identity),
        generation: inspected.descriptor.generation,
    })
}

/// Raw source view/export borrows an already admitted web root and its exact
/// revision. A revoked or revised viewport cannot renew an independent grant.
#[derive(Clone)]
pub(super) struct WebRawAdmission {
    source: Arc<WebSource>,
    revision: u64,
    version: SessionEntryVersion,
}
impl WebRawAdmission {
    pub(super) fn generation_matches(&self, generation: &str, path: &Path) -> bool {
        self.version.generation == generation
            && same_file::Handle::from_path(path).ok().as_ref()
                == Some(self.version.identity.as_ref())
            && self.source.validate_scope().is_ok()
            && self.valid()
    }
    pub(super) fn valid(&self) -> bool {
        self.source.live().is_ok()
            && same_file::Handle::from_path(&self.source.root)
                .ok()
                .as_ref()
                == Some(&self.source.root_identity)
            && *self.source.revision.borrow() == self.revision
            && self.source.session_version.lock().unwrap().as_ref() == Some(&self.version)
            && *self.source.revision.borrow() == self.revision
    }
}

impl WebSources {
    fn issue(
        &self,
        consumer: &str,
        project: Option<PathBuf>,
        resolved: Resolved,
        notify: Notify,
        leases: Vec<crate::watcher::WatchLease>,
    ) -> Result<WebSourceDescriptor, RuntimeError> {
        let entry_relative = match &resolved.admission {
            Admission::App { entry_path, .. } => entry_path.clone(),
            _ => path_to_repo_path(
                resolved
                    .entry
                    .strip_prefix(&resolved.root)
                    .map_err(|_| denied())?,
                RootMode::Reject,
            )
            .map_err(|_| denied())?,
        };
        let id = token();
        let outside = resolved.outside;
        let session_version = if matches!(&resolved.admission, Admission::Session { .. }) {
            Some(session_entry_version(&resolved.entry)?)
        } else {
            None
        };
        let source = Arc::new(WebSource {
            consumer: consumer.into(),
            project,
            root_identity: same_file::Handle::from_path(&resolved.root).map_err(|_| denied())?,
            root: resolved.root,
            entry: resolved.entry,
            entry_relative: entry_relative.clone(),
            session_version: Mutex::new(session_version),
            profile: resolved.profile,
            admission: resolved.admission,
            admitted_at: OnceLock::new(),
            terminal: watch::channel(None).0,
            revision: watch::channel(0).0,
            observer: Mutex::new(None),
            watch_leases: Mutex::new(leases),
            registry: Arc::downgrade(&self.sources),
            notify,
            prepared: Mutex::default(),
        });
        source.validate_scope()?;
        if outside {
            let weak = Arc::downgrade(&source);
            let filter = weak.clone();
            let notify_id = id.clone();
            let Profile::Document { single_file } = source.profile else {
                unreachable!()
            };
            let observer = observe_outside(
                source.root.clone(),
                source.entry.clone(),
                single_file,
                move |path| {
                    filter.upgrade().is_some_and(|source| {
                        source.session_resource_allowed(
                            &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
                        )
                    })
                },
                move |resource_received_at| {
                    if let Some(source) = weak.upgrade() {
                        let invalid = source.validate_scope().is_err();
                        if invalid
                            || resource_received_at.is_some_and(|at| source.owns_event_at(at))
                        {
                            source.changed(&notify_id, invalid);
                        }
                    }
                },
            )
            .map_err(|_| failure("source_inaccessible"))?;
            *source.observer.lock().unwrap() = Some(observer);
        }
        let mut sources = self.sources.lock().unwrap();
        if sources
            .values()
            .filter(|item| item.consumer == consumer)
            .count()
            >= 32
        {
            return Err(RuntimeError::TransportBusy);
        }
        source
            .admitted_at
            .set(Instant::now())
            .expect("new web source admission");
        sources.insert(id.clone(), source.clone());
        drop(sources);
        if let Admission::Skill { proof, .. } = &source.admission {
            let proof = proof.clone();
            let weak = Arc::downgrade(&source);
            let mut terminal = source.terminal.subscribe();
            let observed = id.clone();
            tokio::spawn(async move {
                tokio::select! {
                    ()=proof.invalidated()=>{if let Some(source)=weak.upgrade(){source.changed(&observed, true);}},
                    _=terminal.wait_for(Option::is_some)=>{},
                }
            });
        }
        if matches!(&source.admission, Admission::Session { .. }) {
            let weak = Arc::downgrade(&source);
            let mut terminal = source.terminal.subscribe();
            let observed = id.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _=terminal.wait_for(Option::is_some)=>break,
                        ()=tokio::time::sleep(std::time::Duration::from_millis(250))=>{},
                    }
                    let Some(source) = weak.upgrade() else {
                        break;
                    };
                    if source.validate_scope().is_err() {
                        source.changed(&observed, true);
                        break;
                    }
                }
            });
        }
        if source.validate_scope().is_err() {
            // A watcher may have retired this source before insertion. Its
            // callback cannot remove a token which was not yet published.
            self.sources.lock().unwrap().remove(&id);
            source.terminate(StreamEnd::SourceFailed);
            return Err(source_changed_error());
        }
        Ok(WebSourceDescriptor {
            capability_token: id,
            entry: entry_relative,
            size_bytes: resolved.size_bytes,
            modified_at: resolved.modified_at,
        })
    }
    fn get(
        &self,
        consumer: &str,
        project: Option<&Path>,
        token: &str,
    ) -> Result<Arc<WebSource>, RuntimeError> {
        let project = project
            .map(fs::canonicalize)
            .transpose()
            .map_err(|_| denied())?;
        self.sources
            .lock()
            .unwrap()
            .get(token)
            .filter(|source| source.consumer == consumer && source.project == project)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)
    }
    pub(super) fn session_raw(
        &self,
        consumer: &str,
        project: &Path,
        token: &str,
    ) -> Result<(super::session::SessionSourceProof, WebRawAdmission), RuntimeError> {
        let source = self.get(consumer, Some(project), token)?;
        source.validate_scope()?;
        let Admission::Session { proof, .. } = &source.admission else {
            return Err(RuntimeError::AddressDenied);
        };
        let proof = proof.as_ref().clone();
        let revision = *source.revision.borrow();
        let version = source
            .session_version
            .lock()
            .unwrap()
            .clone()
            .ok_or(RuntimeError::AddressDenied)?;
        let raw = WebRawAdmission {
            source,
            revision,
            version,
        };
        if session_entry_version(&raw.source.entry)? != raw.version || !raw.valid() {
            return Err(source_changed_error());
        }
        Ok((proof, raw))
    }

    pub(super) fn validate(
        &self,
        consumer: &str,
        project: Option<&Path>,
        token: &str,
    ) -> Option<Result<(), RuntimeError>> {
        let source = self.get(consumer, project, token).ok()?;
        Some(
            source
                .validate_scope()
                .inspect_err(|_| source.changed(token, true)),
        )
    }
    pub(super) fn revoke(&self, consumer: &str, project: Option<&Path>, token: &str) {
        let project = project.map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
        let mut sources = self.sources.lock().unwrap();
        if sources
            .get(token)
            .is_some_and(|s| s.consumer == consumer && s.project == project)
        {
            if let Some(source) = sources.remove(token) {
                source.terminate(StreamEnd::Cancelled);
            }
        }
    }
    pub(super) fn revoke_consumer(&self, consumer: &str) {
        self.sources.lock().unwrap().retain(|_, source| {
            if source.consumer == consumer {
                source.terminate(StreamEnd::Cancelled);
                false
            } else {
                true
            }
        });
    }
    fn retire_project(&self, project: &Path) {
        let changed = {
            let mut sources = self.sources.lock().unwrap();
            let ids = sources
                .iter()
                .filter(|(_, source)| source.project.as_deref() == Some(project))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|id| sources.remove(&id).map(|source| (id, source)))
                .collect::<Vec<_>>()
        };
        for (id, source) in changed {
            source.terminate(StreamEnd::Cancelled);
            (source.notify)(&id, true);
        }
    }
    pub(super) fn has_sources(&self) -> bool {
        !self.sources.lock().unwrap().is_empty()
    }
    pub(super) fn collect_changes(
        &self,
        observation: ByteSourceObservation<'_>,
        changes: &mut ByteSourceChanges,
    ) {
        let path = observation.path;
        for (token, source) in self.sources.lock().unwrap().iter() {
            // Ancestor watches are needed for root relocation/deletion and
            // registered membership loss, not another resource revision.
            let boundary = source.root.starts_with(path)
                || source.project.as_ref().is_some_and(|project| {
                    path.starts_with(project) && path.ends_with(".svode/config.json")
                })
                || matches!(&source.admission, Admission::App { manifest, .. } if manifest == path);
            let invalid = boundary && source.validate_scope().is_err();
            // Each issue selects an exact Space observation. A recursive
            // project (or ancestor) watch sees the same child events, but is
            // not this source's ordinary resource owner. Skill and outside
            // absolute HTML have their own direct observation.
            let owns_resource = matches!(
                &source.admission,
                Admission::Space { space, .. } | Admission::App { space, .. }
                    if space == observation.root
            );
            if invalid
                || (owns_resource
                    && source.owns_event_at(observation.received_at)
                    && source.matches_change(path, observation.removed_directory))
            {
                changes
                    .tokens
                    .entry(token.clone())
                    .and_modify(|retire| *retire |= invalid)
                    .or_insert(invalid);
            }
        }
    }
    pub(super) fn publish_changes(&self, changes: ByteSourceChanges) {
        let changed = {
            let sources = self.sources.lock().unwrap();
            changes
                .tokens
                .into_iter()
                .filter_map(|(token, invalid)| {
                    sources
                        .get(&token)
                        .map(|source| (token, source.clone(), invalid))
                })
                .collect::<Vec<_>>()
        };
        for (token, source, invalid) in changed {
            source.changed(&token, invalid);
        }
    }
}

impl Drop for WebSources {
    fn drop(&mut self) {
        for source in self.sources.lock().unwrap().values() {
            source.terminate(StreamEnd::Cancelled);
        }
    }
}

impl ContentSourceState {
    pub fn issue_session_web(
        &self,
        consumer: &str,
        epoch: u64,
        proof: super::session::SessionSourceProof,
        notify: Notify,
    ) -> Result<WebSourceDescriptor, RuntimeError> {
        let (doc, scope) = resolve_session_document(&proof)?;
        let project = proof.project().to_owned();
        let resolved = Resolved {
            outside: true, // exact direct observer, even for a file in a linked Space
            size_bytes: Some(doc.size_bytes),
            modified_at: Some(doc.modified_at),
            root: doc.root,
            entry: doc.entry,
            profile: Profile::Document {
                single_file: scope.single_file,
            },
            admission: Admission::Session {
                proof: Box::new(proof),
                scope,
            },
        };
        let epochs = self.epochs.lock().unwrap();
        if epochs.get(consumer).copied().unwrap_or_default() != epoch {
            return Err(RuntimeError::AddressDenied);
        }
        self.web
            .issue(consumer, Some(project), resolved, notify, vec![])
    }

    pub fn issue_local_web(
        &self,
        consumer: &str,
        epoch: u64,
        path: &Path,
        notify: Notify,
    ) -> Result<WebSourceDescriptor, RuntimeError> {
        let doc = resolve_html_document(
            &HtmlDocumentInput::Local {
                path: path.to_string_lossy().into_owned(),
            },
            &device_wide_roots(),
        )
        .map_err(document_error)?;
        let resolved = Resolved {
            outside: doc.outside_project,
            size_bytes: Some(doc.size_bytes),
            modified_at: Some(doc.modified_at),
            root: doc.root,
            entry: doc.entry,
            profile: Profile::Document {
                single_file: doc.single_file,
            },
            admission: Admission::Local {
                path: path.to_path_buf(),
            },
        };
        let epochs = self.epochs.lock().unwrap();
        if epochs.get(consumer).copied().unwrap_or_default() != epoch {
            return Err(RuntimeError::AddressDenied);
        }
        self.web.issue(consumer, None, resolved, notify, vec![])
    }

    pub fn validate_web(
        &self,
        consumer: &str,
        project: Option<&Path>,
        token: &str,
    ) -> Result<(), RuntimeError> {
        self.web
            .validate(consumer, project, token)
            .ok_or(RuntimeError::AddressDenied)?
    }
    pub fn web_lifetime(
        &self,
        consumer: &str,
        project: Option<&Path>,
        token: &str,
    ) -> Result<watch::Receiver<Option<StreamEnd>>, RuntimeError> {
        Ok(self.web.get(consumer, project, token)?.terminal.subscribe())
    }
    pub fn web_revoke_local(&self, consumer: &str, token: &str) {
        self.web.revoke(consumer, None, token);
    }
    pub fn retire_web_project(&self, project: &Path) {
        let canonical = project
            .canonicalize()
            .unwrap_or_else(|_| project.to_path_buf());
        self.web.retire_project(&canonical);
    }
    pub fn has_web_sources(&self) -> bool {
        self.web.has_sources()
    }
    pub fn collect_web_changes(
        &self,
        observation: ByteSourceObservation<'_>,
        changes: &mut ByteSourceChanges,
    ) {
        self.web.collect_changes(observation, changes);
    }
    pub fn publish_web_changes(&self, changes: ByteSourceChanges) {
        self.web.publish_changes(changes);
    }

    pub async fn prepare_web_resource(
        &self,
        consumer: &str,
        project: Option<&Path>,
        token: &str,
        relative: &str,
        theme: Theme,
        head: bool,
    ) -> Result<WebResourceDescriptor, RuntimeError> {
        let source = self.web.get(consumer, project, token)?;
        // Reserve before opening/reading/rendering, across all issued roots
        // of this consumer. A prepared ticket holds the reservation through
        // its one use, expiry, invalidation or explicit revoke.
        let budget = self
            .web_prepares
            .lock()
            .unwrap()
            .entry(consumer.into())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(MAX_PREPARED)))
            .clone();
        let permit = budget
            .try_acquire_owned()
            .map_err(|_| RuntimeError::TransportBusy)?;
        source.prepare(relative, theme, head, permit)
    }

    pub fn open_web_resource(
        &self,
        consumer: &str,
        project: Option<&Path>,
        token: &str,
        ticket: &str,
    ) -> Result<WebResource, RuntimeError> {
        let source = self.web.get(consumer, project, token)?;
        source.validate_scope()?;
        let budget = self
            .web_reads
            .lock()
            .unwrap()
            .entry(consumer.into())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
            .clone();
        let permit = budget
            .try_acquire_owned()
            .map_err(|_| RuntimeError::TransportBusy)?;
        let prepared = source
            .prepared
            .lock()
            .unwrap()
            .remove(ticket)
            .ok_or(RuntimeError::AddressDenied)?;
        prepared.verify(&source)?;
        Ok(WebResource {
            remaining: prepared.length,
            _permit: permit,
            prepared,
            source,
        })
    }
}

pub(super) async fn issue_session_web(
    host: &(impl ContentSourceHost + Sync),
    project_path: String,
    session: svode_agents::identity::SessionKey,
    reference: super::session::SessionSourceReference,
    expected_participant: uuid::Uuid,
) -> Result<WebSourceDescriptor, RuntimeError> {
    if host
        .session_source_owner()
        .map(|owner| owner.participant_id)
        != Some(expected_participant)
    {
        return Err(RuntimeError::AddressDenied);
    }
    let epoch = host.source_epoch();
    let proof = super::session::SessionSourceProof::admit(
        host,
        Path::new(&project_path),
        session,
        reference,
    )
    .await?;
    let notify = host.web_source_notifier(proof.project(), None)?;
    if !host.admits_session_source_project(proof.project()) {
        return Err(RuntimeError::AddressDenied);
    }
    host.sources()
        .issue_session_web(host.source_consumer(), epoch, proof, notify)
}

pub async fn issue_project_web(
    host: &(impl ContentSourceHost + Sync),
    project_path: String,
    space_id: Option<String>,
    path: String,
    kind: WebSourceKind,
    item_id: Option<String>,
) -> Result<WebSourceDescriptor, RuntimeError> {
    let epoch = host.source_epoch();
    let project = fs::canonicalize(project_path).map_err(|_| denied())?;
    if !host.admits_source_project(&project)
        || host.sources().epoch(host.source_consumer()) != epoch
    {
        return Err(RuntimeError::AddressDenied);
    }
    let resolved = match kind {
        WebSourceKind::StaticApp => resolve_static(&project, space_id.as_deref(), &path)?,
        WebSourceKind::Html => resolve_document(&project, space_id.as_deref(), &path, None)?,
        WebSourceKind::SkillHtml => {
            let owner =
                resolve_registered_owner(&project, space_id.as_deref()).map_err(|_| denied())?;
            let proof = host
                .context_source_admission(
                    &project,
                    &owner.space_path,
                    item_id.as_deref().ok_or(RuntimeError::AddressDenied)?,
                )
                .ok_or(RuntimeError::AddressDenied)?;
            resolve_document(&project, space_id.as_deref(), &path, Some(proof))?
        }
    };
    let notify = host.web_source_notifier(&project, space_id.as_deref())?;
    let mut leases = Vec::new();
    // Watcher diagnostics may contain native paths. This source operation
    // exposes only its own typed refusal, never a machine filesystem path.
    if let Some(lease) = host
        .web_source_watch(&project, &project)
        .await
        .map_err(|error| {
            tracing::debug!(?error, "could not observe web project root");
            failure("source_inaccessible")
        })?
    {
        leases.push(lease);
    }
    if !resolved.outside {
        let space = resolve_registered_owner(&project, space_id.as_deref())
            .map_err(|_| denied())?
            .space_path;
        if space != project
            && let Some(lease) = host
                .web_source_watch(&project, &space)
                .await
                .map_err(|error| {
                    tracing::debug!(?error, "could not observe web Space root");
                    failure("source_inaccessible")
                })?
        {
            leases.push(lease);
        }
    }
    let epochs = host.sources().epochs.lock().unwrap();
    if epochs
        .get(host.source_consumer())
        .copied()
        .unwrap_or_default()
        != epoch
        || !host.admits_source_project(&project)
    {
        return Err(RuntimeError::AddressDenied);
    }
    host.sources().web.issue(
        host.source_consumer(),
        Some(project),
        resolved,
        notify,
        leases,
    )
}

pub fn html_app_directory(
    project: &Path,
    space_id: Option<&str>,
    path: &str,
) -> Result<Option<String>, RuntimeError> {
    web_html::html_app_directory(project, space_id, path).map_err(document_error)
}

impl WebSource {
    fn owns_event_at(&self, received_at: Instant) -> bool {
        // Only callback receipt is ordered here. Equal file metadata never
        // deduplicates any event actually received after token publication.
        self.admitted_at
            .get()
            .is_some_and(|admitted| received_at >= *admitted)
    }

    fn live(&self) -> Result<(), RuntimeError> {
        if self.terminal.borrow().is_some() {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }
    fn terminate(&self, reason: StreamEnd) {
        self.terminal.send_replace(Some(reason));
        self.prepared.lock().unwrap().clear();
        self.observer.lock().unwrap().take();
        self.watch_leases.lock().unwrap().clear();
    }
    fn validate_scope(&self) -> Result<(), RuntimeError> {
        self.live()?;
        if same_file::Handle::from_path(&self.root).ok().as_ref() != Some(&self.root_identity) {
            return Err(source_changed_error());
        }
        let valid = match &self.admission {
            Admission::Space {
                project,
                space_id,
                space,
                path,
            } => {
                let registered = resolve_registered_owner(project, space_id.as_deref())
                    .is_ok_and(|o| o.space_path == *space);
                let requested = space.join(path);
                let parent = requested.parent().unwrap_or(space);
                let relative = parent.strip_prefix(space).ok();
                let no_symlink = relative.is_some_and(|relative| {
                    web_html::reject_symlink_components(space, relative).is_ok()
                });
                let mut wide = device_wide_roots();
                wide.push(project.clone());
                wide.push(space.clone());
                registered
                    && no_symlink
                    && fs::canonicalize(parent).ok().as_ref() == Some(&self.root)
                    && matches!(self.profile,Profile::Document{single_file} if single_file==web_html::is_wide_root(&self.root,&wide))
            }
            Admission::Skill {
                project,
                space_id,
                space,
                proof,
                path,
            } => {
                let requested = proof.directory().join(path);
                let parent = requested.parent().unwrap_or(proof.directory());
                proof.valid()
                    && resolve_registered_owner(project, space_id.as_deref())
                        .is_ok_and(|o| o.space_path == *space)
                    && parent.strip_prefix(proof.directory()).is_ok_and(|rel| {
                        web_html::reject_symlink_components(proof.directory(), rel).is_ok()
                    })
                    && fs::canonicalize(parent).ok().as_ref() == Some(&self.root)
            }
            Admission::App {
                project,
                space_id,
                space,
                owner,
                manifest,
                manifest_generation,
                manifest_identity,
                entry_path,
            } => {
                resolve_registered_owner(project,space_id.as_deref()).is_ok_and(|o|o.space_path==*space) &&
                    same_file::Handle::from_path(manifest).ok().as_ref()==Some(manifest_identity) &&
                    file_generation(manifest).ok().as_ref()==Some(manifest_generation) &&
                    resolve_app_owner(project,space_id.as_deref(),owner).ok().is_some_and(|app|{
                        if app.owner_path.join(APP_MANIFEST_NAME)!=*manifest{return false;}
                        let Some(Ok(ValidatedRuntime::Static{public_root,entry}))=read_and_validate_manifest(&app.owner_path).ok().flatten() else{return false;};
                        let declared=app.owner_path.join(public_root);
                        fs::symlink_metadata(&declared).is_ok_and(|m|m.is_dir()&&!m.file_type().is_symlink()) &&
                            fs::canonicalize(declared).ok().as_ref()==Some(&self.root) &&
                            // A missing entry remains missing; restoring the
                            // same declared path can reload this live root.
                            entry==*entry_path
                    })
            }
            Admission::Session { proof, scope } => {
                resolve_session_document(proof).is_ok_and(|(document, current)| {
                    document.entry == self.entry && document.root == self.root && &current == scope
                })
            }
            Admission::Local { path } => {
                // The absolute carve-out retains the exact directory; no
                // fresh absolute path can be introduced by resource requests.
                path.parent()
                    .and_then(|p| fs::canonicalize(p).ok())
                    .as_ref()
                    == Some(&self.root)
            }
        };
        if !valid {
            return Err(source_changed_error());
        }
        self.live()
    }
    fn changed(&self, token: &str, force_invalid: bool) {
        if self.live().is_err() {
            return;
        }
        // Permissible changes invalidate in-flight reads, not the visible
        // App/root selection. A lost scope permanently retires the token.
        let mut invalid = force_invalid || self.validate_scope().is_err();
        self.revision.send_modify(|rev| *rev += 1);
        if !invalid && matches!(&self.admission, Admission::Session { .. }) {
            match session_entry_version(&self.entry) {
                Ok(version) => {
                    *self.session_version.lock().unwrap() = Some(version);
                }
                Err(_) => {
                    invalid = true;
                }
            }
        }
        self.prepared.lock().unwrap().clear();
        if invalid {
            self.terminate(StreamEnd::SourceFailed);
            if let Some(registry) = self.registry.upgrade() {
                registry.lock().unwrap().remove(token);
            }
        }
        (self.notify)(token, invalid);
    }
    fn matches_change(&self, path: &Path, directory: bool) -> bool {
        // A root App's publicRoot can contain registered child Spaces;
        // their files are not resources of the root owner.
        if let Admission::Space { space, .. } | Admission::App { space, .. } = &self.admission {
            let Some(relative) = path
                .strip_prefix(space)
                .ok()
                .and_then(|path| path_to_repo_path(path, RootMode::Reject).ok())
            else {
                return false;
            };
            if super::document::reject_registered_space_boundary(space, &relative).is_err() {
                return false;
            }
        }
        match self.profile {
            Profile::Document { single_file } => {
                is_document_change(&self.root, &self.entry, single_file, path, directory)
            }
            Profile::App => {
                let Ok(relative) = path.strip_prefix(&self.root) else {
                    return false;
                };
                if relative.as_os_str().is_empty()
                    || relative.components().any(|part| part.as_os_str() == ".git")
                {
                    return false;
                }
                if matches!(&self.admission, Admission::App { manifest, .. } if manifest == path) {
                    return false;
                }
                fs::symlink_metadata(path)
                    .map(|m| m.is_file())
                    .unwrap_or(!directory)
            }
        }
    }
    fn session_resource_allowed(&self, path: &Path) -> bool {
        let Admission::Session { proof, scope } = &self.admission else {
            return true;
        };
        if !proof.permits_web_resource(path)
            || proof.registered_project(path).ok().as_ref() != Some(&scope.registered)
        {
            return false;
        }
        scope.space.as_ref().is_none_or(|space| {
            path.strip_prefix(space)
                .ok()
                .and_then(|relative| path_to_repo_path(relative, RootMode::Reject).ok())
                .is_some_and(|relative| {
                    super::document::reject_registered_space_boundary(space, &relative).is_ok()
                })
        })
    }
    fn resolve_resource(&self, relative: &str) -> Result<PathBuf, RuntimeError> {
        self.validate_scope()?;
        let relative = if relative.is_empty() {
            self.entry_relative.clone()
        } else {
            normalize_repo_relative(relative, RootMode::Reject).map_err(|_| denied())?
        };
        let requested = self.root.join(&relative);
        if let Profile::Document { single_file } = self.profile {
            if requested != self.entry
                && (single_file || has_hidden_component(Path::new(&relative)))
            {
                return Err(missing());
            }
            web_html::reject_symlink_components(&self.root, Path::new(&relative))
                .map_err(document_error)?;
        }
        if !fs::symlink_metadata(&requested)
            .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
        {
            return Err(missing());
        }
        let canonical = fs::canonicalize(requested).map_err(|_| missing())?;
        let served = canonical.strip_prefix(&self.root).map_err(|_| denied())?;
        if matches!(self.profile, Profile::App)
            && relative == self.entry_relative
            && canonical != self.entry
        {
            return Err(source_changed_error());
        }
        if let Admission::Space { space, .. } | Admission::App { space, .. } = &self.admission {
            let rel = path_to_repo_path(
                canonical.strip_prefix(space).map_err(|_| denied())?,
                RootMode::Reject,
            )
            .map_err(|_| denied())?;
            super::document::reject_registered_space_boundary(space, &rel)
                .map_err(document_error)?;
        }
        if !self.session_resource_allowed(&canonical) {
            return Err(denied());
        }
        if let Profile::Document { single_file } = self.profile {
            if canonical != self.entry && (single_file || has_hidden_component(served)) {
                return Err(missing());
            }
        }
        if matches!(&self.admission, Admission::Session { .. })
            && canonical == self.entry
            && self.session_version.lock().unwrap().as_ref()
                != Some(&session_entry_version(&canonical)?)
        {
            return Err(source_changed_error());
        }
        Ok(canonical)
    }
    fn prepare(
        self: &Arc<Self>,
        relative: &str,
        theme: Theme,
        head: bool,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<WebResourceDescriptor, RuntimeError> {
        let revision = *self.revision.borrow();
        let path = self.resolve_resource(relative)?;
        let mut file = File::open(&path).map_err(|_| missing())?;
        let identity = same_file::Handle::from_file(file.try_clone().map_err(|_| missing())?)
            .map_err(|_| missing())?;
        let metadata = file.metadata().map_err(|_| missing())?;
        let raw_length = metadata.len();
        let modified = metadata.modified().map_err(|_| missing())?;
        let (length, mime, reader) =
            if matches!(self.profile, Profile::Document { .. }) && path == self.entry {
                let mut bytes = Vec::new();
                std::io::Read::take(&mut file, super::html_encoding::HTML_DOCUMENT_LIMIT + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| missing())?;
                if bytes.len() as u64 > super::html_encoding::HTML_DOCUMENT_LIMIT {
                    return Err(failure("resource_limit"));
                }
                let rendered = render_entry(&bytes, theme);
                (
                    rendered.body.len() as u64,
                    format!("text/html; charset={}", rendered.charset),
                    Reader::Memory(Cursor::new(rendered.body)),
                )
            } else {
                (
                    raw_length,
                    mime_type(&path).to_owned(),
                    Reader::File(tokio::fs::File::from_std(file).take(raw_length)),
                )
            };
        let prepared = Prepared {
            _permit: permit,
            path,
            relative: relative.to_owned(),
            identity,
            modified,
            raw_length,
            length,
            revision,
            reader,
        };
        prepared.verify(self)?;
        let ticket = if head {
            None
        } else {
            let mut pending = self.prepared.lock().unwrap();
            prepared.verify(self)?;
            if pending.len() >= MAX_PREPARED {
                return Err(RuntimeError::TransportBusy);
            }
            let id = token();
            pending.insert(id.clone(), prepared);
            // A lost prepare reply never leaves a file or memory reservation indefinitely.
            let weak = Arc::downgrade(self);
            let expired = id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(PREPARE_LIFETIME).await;
                if let Some(source) = weak.upgrade() {
                    source.prepared.lock().unwrap().remove(&expired);
                }
            });
            Some(id)
        };
        Ok(WebResourceDescriptor {
            length,
            mime,
            ticket,
        })
    }
}

struct Prepared {
    _permit: tokio::sync::OwnedSemaphorePermit,
    path: PathBuf,
    relative: String,
    identity: same_file::Handle,
    modified: SystemTime,
    raw_length: u64,
    length: u64,
    revision: u64,
    reader: Reader,
}
enum Reader {
    File(tokio::io::Take<tokio::fs::File>),
    Memory(Cursor<Vec<u8>>),
}
impl Prepared {
    fn verify(&self, source: &WebSource) -> Result<(), RuntimeError> {
        if *source.revision.borrow() != self.revision
            || source.resolve_resource(&self.relative)? != self.path
            || same_file::Handle::from_path(&self.path).ok().as_ref() != Some(&self.identity)
            || !fs::metadata(&self.path).is_ok_and(|m| {
                m.len() == self.raw_length && m.modified().ok() == Some(self.modified)
            })
        {
            return Err(source_changed_error());
        }
        Ok(())
    }
}
pub struct WebResource {
    _permit: tokio::sync::OwnedSemaphorePermit,
    source: Arc<WebSource>,
    prepared: Prepared,
    remaining: u64,
}
impl WebResource {
    pub fn length(&self) -> u64 {
        self.prepared.length
    }
    pub fn cancelled(
        &self,
    ) -> Pin<Box<dyn std::future::Future<Output = StreamEnd> + Send + 'static>> {
        let mut terminal = self.source.terminal.subscribe();
        let mut revision = self.source.revision.subscribe();
        let original = self.prepared.revision;
        let skill = match &self.source.admission {
            Admission::Skill { proof, .. } => Some(proof.clone()),
            _ => None,
        };
        Box::pin(async move {
            tokio::select! {
                reason = async { terminal.wait_for(Option::is_some).await.ok().and_then(|r| *r).unwrap_or(StreamEnd::Cancelled) } => reason,
                _ = revision.wait_for(|r| *r != original) => StreamEnd::SourceFailed,
                () = async { if let Some(proof) = skill { proof.invalidated().await } else { std::future::pending::<()>().await } } => StreamEnd::SourceFailed,
            }
        })
    }
}
impl AsyncRead for WebResource {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.prepared.verify(&self.source).is_err() {
            return Poll::Ready(Err(io::Error::other("source changed")));
        }
        if self.remaining == 0 {
            return Poll::Ready(Ok(()));
        }
        let before = buffer.filled().len();
        let result = match &mut self.prepared.reader {
            Reader::File(file) => Pin::new(file).poll_read(cx, buffer),
            Reader::Memory(bytes) => Pin::new(bytes).poll_read(cx, buffer),
        };
        if matches!(result, Poll::Ready(Ok(()))) {
            let size = (buffer.filled().len() - before) as u64;
            if size == 0 || size > self.remaining || self.prepared.verify(&self.source).is_err() {
                return Poll::Ready(Err(io::Error::other("source changed")));
            }
            self.remaining -= size;
        }
        result
    }
}

/// A wire resource cannot install arbitrary response headers.
pub fn allowed_web_mime(mime: &str) -> bool {
    if let Some(charset) = mime.strip_prefix("text/html; charset=") {
        return !charset.is_empty()
            && charset.len() <= 64
            && charset
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    }
    [
        "css", "js", "json", "svg", "png", "jpg", "gif", "webp", "ico", "woff", "woff2", "ttf",
        "wasm", "xml", "txt", "mp3", "mp4", "unknown",
    ]
    .iter()
    .any(|ext| mime_type(&PathBuf::from(format!("a.{ext}"))) == mime)
}

fn mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("xml") => "application/xml",
        Some("txt") => "text/plain; charset=utf-8",
        Some("mp3") => "audio/mpeg",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

#[cfg(any(test, feature = "test-support"))]
impl ContentSourceState {
    /// Test the real resource owner without a Desktop window or a channel.
    pub fn issue_test_web(
        &self,
        consumer: &str,
        project: &Path,
        space_id: Option<&str>,
        path: &str,
        kind: WebSourceKind,
        notify: Notify,
    ) -> Result<WebSourceDescriptor, RuntimeError> {
        let project = project.canonicalize().map_err(|_| denied())?;
        let resolved = match kind {
            WebSourceKind::StaticApp => resolve_static(&project, space_id, path)?,
            WebSourceKind::Html => resolve_document(&project, space_id, path, None)?,
            WebSourceKind::SkillHtml => return Err(RuntimeError::AddressDenied),
        };
        self.web
            .issue(consumer, Some(project), resolved, notify, vec![])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    fn project(root: &Path) {
        svode_core::space_config::write(
            root,
            &svode_core::space_config::SpaceConfig {
                name: "Web fixture".into(),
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
    }
    #[tokio::test]
    async fn web_tickets_bind_exact_consumer_owner_and_current_file_generation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let report = root.join("reports");
        fs::create_dir_all(&report).unwrap();
        fs::write(report.join("view.html"), "<p>fragment").unwrap();
        fs::write(report.join("data.csv"), "first").unwrap();
        fs::write(report.join(".hidden"), "private").unwrap();
        let state = ContentSourceState::default();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let notifier = {
            let observed = observed.clone();
            Arc::new(move |token: &str, invalid| {
                observed.lock().unwrap().push((token.to_owned(), invalid))
            }) as Notify
        };
        let issued = state
            .issue_test_web(
                "w",
                &root,
                None,
                "reports/view.html",
                WebSourceKind::Html,
                notifier,
            )
            .unwrap();
        let id = &issued.capability_token;
        for path in [".hidden", "../outside", "/etc/hosts", "missing"] {
            assert!(
                state
                    .prepare_web_resource("w", Some(&root), id, path, Theme::Light, false)
                    .await
                    .is_err()
            );
        }
        assert!(
            state
                .prepare_web_resource("other", Some(&root), id, "data.csv", Theme::Light, false)
                .await
                .is_err()
        );
        let head = state
            .prepare_web_resource("w", Some(&root), id, "", Theme::Dark, true)
            .await
            .unwrap();
        assert!(head.ticket.is_none());
        assert_eq!(head.mime, "text/html; charset=utf-8");
        let prepared = state
            .prepare_web_resource("w", Some(&root), id, "", Theme::Dark, false)
            .await
            .unwrap();
        let ticket = prepared.ticket.unwrap();
        let mut read = state
            .open_web_resource("w", Some(&root), id, &ticket)
            .unwrap();
        let mut data = vec![];
        read.read_to_end(&mut data).await.unwrap();
        assert_eq!(data.len() as u64, head.length);
        assert!(
            String::from_utf8(data)
                .unwrap()
                .contains("data-theme=\"dark\"")
        );
        drop(read);
        assert!(
            state
                .open_web_resource("w", Some(&root), id, &ticket)
                .is_err()
        );
        let old = state
            .prepare_web_resource("w", Some(&root), id, "data.csv", Theme::Light, false)
            .await
            .unwrap()
            .ticket
            .unwrap();
        let mut stalled = state.open_web_resource("w", Some(&root), id, &old).unwrap();
        let aborted = stalled.cancelled();
        fs::write(report.join("data.csv"), "second").unwrap();
        let mut changes = ByteSourceChanges::default();
        state.collect_web_changes(
            ByteSourceObservation {
                root: &root,
                path: &report.join("data.csv"),
                removed_directory: false,
                received_at: Instant::now(),
            },
            &mut changes,
        );
        state.publish_web_changes(changes);
        assert_eq!(aborted.await, StreamEnd::SourceFailed);
        assert!(stalled.read_to_end(&mut vec![]).await.is_err());
        drop(stalled);
        assert_eq!(*observed.lock().unwrap(), vec![(id.clone(), false)]);
        let fresh = state
            .prepare_web_resource("w", Some(&root), id, "data.csv", Theme::Light, false)
            .await
            .unwrap()
            .ticket
            .unwrap();
        let mut reader = state
            .open_web_resource("w", Some(&root), id, &fresh)
            .unwrap();
        let mut bytes = vec![];
        reader.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"second");
        drop(reader);
        let pending = state
            .prepare_web_resource("w", Some(&root), id, "data.csv", Theme::Light, false)
            .await
            .unwrap()
            .ticket
            .unwrap();
        fs::remove_file(report.join("view.html")).unwrap();
        let mut changes = ByteSourceChanges::default();
        state.collect_web_changes(
            ByteSourceObservation {
                root: &root,
                path: &report.join("view.html"),
                removed_directory: false,
                received_at: Instant::now(),
            },
            &mut changes,
        );
        state.publish_web_changes(changes);
        assert!(
            state
                .open_web_resource("w", Some(&root), id, &pending)
                .is_err()
        );
        assert!(
            state
                .prepare_web_resource("w", Some(&root), id, "", Theme::Light, true)
                .await
                .is_err()
        );
        fs::write(report.join("view.html"), "<p>restored").unwrap();
        assert!(
            state
                .prepare_web_resource("w", Some(&root), id, "", Theme::Light, true)
                .await
                .is_ok()
        );
        state.revoke_consumer("w");
        assert!(
            state
                .prepare_web_resource("w", Some(&root), id, "", Theme::Light, true)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn recursive_observers_route_only_current_owner_events_and_preserve_lost_scope() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let child = root.join("notes");
        let report = child.join("report");
        let unrelated = root.join("unrelated");
        fs::create_dir_all(&report).unwrap();
        fs::create_dir_all(&unrelated).unwrap();
        let mut config = svode_core::space_config::read(&root).unwrap();
        config.spaces = Some(vec![svode_core::space_config::SpaceRef {
            id: "notes".into(),
            path: "notes".into(),
            repo: None,
            extensions: Default::default(),
        }]);
        svode_core::space_config::write(&root, &config).unwrap();
        let data = report.join("data.json");
        fs::write(&data, "first").unwrap();
        fs::write(report.join("entry.html"), "<p>child</p>").unwrap();
        fs::write(unrelated.join("entry.html"), "<p>root</p>").unwrap();
        fs::write(
            root.join(APP_MANIFEST_NAME),
            "runtime:\n  type: static\n  publicRoot: .\n  entry: unrelated/entry.html\n",
        )
        .unwrap();
        let state = ContentSourceState::default();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let notifier = {
            let observed = observed.clone();
            Arc::new(move |token: &str, invalid| {
                observed.lock().unwrap().push((token.to_owned(), invalid))
            }) as Notify
        };
        let child_token = state
            .issue_test_web(
                "w",
                &root,
                Some("notes"),
                "report/entry.html",
                WebSourceKind::Html,
                notifier.clone(),
            )
            .unwrap()
            .capability_token;
        let root_token = state
            .issue_test_web(
                "w",
                &root,
                None,
                "unrelated/entry.html",
                WebSourceKind::Html,
                notifier.clone(),
            )
            .unwrap()
            .capability_token;
        let app_token = state
            .issue_test_web("w", &root, None, ".", WebSourceKind::StaticApp, notifier)
            .unwrap()
            .capability_token;
        let source = state.web.get("w", Some(&root), &child_token).unwrap();
        let queued_before_issue =
            *source.admitted_at.get().unwrap() - std::time::Duration::from_millis(1);
        let report_event = |watch_root: &Path, path: &Path, received_at: Instant| {
            let mut changes = ByteSourceChanges::default();
            state.collect_web_changes(
                ByteSourceObservation {
                    root: watch_root,
                    path,
                    removed_directory: false,
                    received_at,
                },
                &mut changes,
            );
            state.publish_web_changes(changes);
        };
        // A queued-before-admission event may be processed after the first
        // request. It names bytes this source already admitted/read.
        let prepared = state
            .prepare_web_resource(
                "w",
                Some(&root),
                &child_token,
                "data.json",
                Theme::Light,
                false,
            )
            .await
            .unwrap()
            .ticket
            .unwrap();
        report_event(&child, &data, queued_before_issue);
        assert_eq!(*source.revision.borrow(), 0);
        let mut body = state
            .open_web_resource("w", Some(&root), &child_token, &prepared)
            .unwrap();
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"first");
        drop(body);
        // Both watches report one physical change; their separate debounce
        // windows must not cancel a fresh reply between those reports.
        fs::write(&data, "second generation").unwrap();
        let received = Instant::now();
        report_event(&child, &data, received);
        assert_eq!(*source.revision.borrow(), 1);
        let prepared = state
            .prepare_web_resource(
                "w",
                Some(&root),
                &child_token,
                "data.json",
                Theme::Light,
                false,
            )
            .await
            .unwrap()
            .ticket
            .unwrap();
        report_event(&root, &data, received);
        report_event(&root, &child, Instant::now()); // still-live ancestor metadata
        assert_eq!(*source.revision.borrow(), 1);
        let mut body = state
            .open_web_resource("w", Some(&root), &child_token, &prepared)
            .unwrap();
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"second generation");
        drop(body);
        // A genuinely later owner event is not time/path-deduplicated.
        let prepared = state
            .prepare_web_resource(
                "w",
                Some(&root),
                &child_token,
                "data.json",
                Theme::Light,
                false,
            )
            .await
            .unwrap()
            .ticket
            .unwrap();
        fs::write(&data, "third").unwrap();
        report_event(&root, &data, Instant::now());
        report_event(&child, &data, Instant::now());
        assert_eq!(*source.revision.borrow(), 2);
        assert!(
            state
                .open_web_resource("w", Some(&root), &child_token, &prepared)
                .is_err()
        );
        assert_eq!(
            *observed.lock().unwrap(),
            vec![(child_token.clone(), false), (child_token.clone(), false)]
        );
        // Removal can be seen only by the ancestor watch. Once observed,
        // this token must not revive even if its folder is moved back before
        // the debounced publications finish.
        let moved = root.join("moved");
        fs::rename(&child, &moved).unwrap();
        let mut changes = ByteSourceChanges::default();
        state.collect_web_changes(
            ByteSourceObservation {
                root: &root,
                path: &child,
                removed_directory: true,
                received_at: queued_before_issue,
            },
            &mut changes,
        );
        fs::rename(&moved, &child).unwrap();
        state.publish_web_changes(changes);
        assert!(state.web.get("w", Some(&root), &child_token).is_err());
        assert_eq!(
            *observed.lock().unwrap(),
            vec![
                (child_token.clone(), false),
                (child_token.clone(), false),
                (child_token, true)
            ]
        );
        assert_eq!(
            *state
                .web
                .get("w", Some(&root), &root_token)
                .unwrap()
                .revision
                .borrow(),
            0
        );
        assert_eq!(
            *state
                .web
                .get("w", Some(&root), &app_token)
                .unwrap()
                .revision
                .borrow(),
            0
        );
        assert!(
            state
                .prepare_web_resource(
                    "w",
                    Some(&root),
                    &app_token,
                    "notes/report/data.json",
                    Theme::Light,
                    true
                )
                .await
                .is_err()
        );
        assert!(
            state
                .prepare_web_resource("w", Some(&root), &root_token, "", Theme::Light, true)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn preparation_budget_is_shared_across_roots_and_released_on_revoke() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        fs::create_dir_all(root.join("views")).unwrap();
        fs::write(root.join("views/entry.html"), "<p>bounded").unwrap();
        let state = ContentSourceState::default();
        let sources = (0..MAX_PREPARED + 1)
            .map(|_| {
                state
                    .issue_test_web(
                        "w",
                        &root,
                        None,
                        "views/entry.html",
                        WebSourceKind::Html,
                        Arc::new(|_, _| {}),
                    )
                    .unwrap()
            })
            .collect::<Vec<_>>();
        for source in sources.iter().take(MAX_PREPARED) {
            assert!(
                state
                    .prepare_web_resource(
                        "w",
                        Some(&root),
                        &source.capability_token,
                        "",
                        Theme::Light,
                        false
                    )
                    .await
                    .unwrap()
                    .ticket
                    .is_some()
            );
        }
        let last = &sources.last().unwrap().capability_token;
        assert!(matches!(
            state
                .prepare_web_resource("w", Some(&root), last, "", Theme::Dark, false)
                .await,
            Err(RuntimeError::TransportBusy)
        ));
        assert!(matches!(
            state
                .prepare_web_resource("w", Some(&root), last, "", Theme::Dark, true)
                .await,
            Err(RuntimeError::TransportBusy)
        ));
        state.revoke("w", &root, &sources[0].capability_token);
        assert!(
            state
                .prepare_web_resource("w", Some(&root), last, "", Theme::Light, true)
                .await
                .is_ok()
        );
        assert!(
            state
                .prepare_web_resource("w", Some(&root), last, "", Theme::Light, false)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn static_manifest_and_root_are_exact_and_ignored_resources_are_observed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let app = root.join("dash");
        let public = app.join("public");
        fs::create_dir_all(public.join("assets")).unwrap();
        let manifest = app.join(APP_MANIFEST_NAME);
        fs::write(
            &manifest,
            "runtime:\n  type: static\n  publicRoot: public\n  entry: assets/index.html\n",
        )
        .unwrap();
        fs::write(public.join("assets/index.html"), "<html>static</html>").unwrap();
        fs::write(public.join("style.css"), "body{}").unwrap();
        fs::write(app.join("outside.txt"), "owner private").unwrap();
        fs::write(root.join(".gitignore"), "dash/public/style.css").unwrap();
        let state = ContentSourceState::default();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let notifier = {
            let observed = observed.clone();
            Arc::new(move |t: &str, i| observed.lock().unwrap().push((t.to_owned(), i))) as Notify
        };
        let source = state
            .issue_test_web("w", &root, None, "dash", WebSourceKind::StaticApp, notifier)
            .unwrap();
        assert_eq!(source.entry, "assets/index.html");
        let id = &source.capability_token;
        let prepare = state
            .prepare_web_resource("w", Some(&root), id, "", Theme::Dark, false)
            .await
            .unwrap();
        let mut body = state
            .open_web_resource("w", Some(&root), id, prepare.ticket.as_deref().unwrap())
            .unwrap();
        let mut bytes = vec![];
        body.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"<html>static</html>");
        drop(body);
        assert!(
            state
                .prepare_web_resource("w", Some(&root), id, "../outside.txt", Theme::Light, false)
                .await
                .is_err()
        );
        let mut changes = ByteSourceChanges::default();
        state.collect_web_changes(
            ByteSourceObservation {
                root: &root,
                path: &public.join("style.css"),
                removed_directory: false,
                received_at: Instant::now(),
            },
            &mut changes,
        );
        state.collect_web_changes(
            ByteSourceObservation {
                root: &root,
                path: &app.join("outside.txt"),
                removed_directory: false,
                received_at: Instant::now(),
            },
            &mut changes,
        );
        state.publish_web_changes(changes);
        assert_eq!(*observed.lock().unwrap(), vec![(id.clone(), false)]);
        let before = state.web_lifetime("w", Some(&root), id).unwrap();
        fs::write(
            &manifest,
            "runtime:\n  type: static\n  publicRoot: .\n  entry: outside.txt\n",
        )
        .unwrap();
        let mut changes = ByteSourceChanges::default();
        state.collect_web_changes(
            ByteSourceObservation {
                root: &root,
                path: &manifest,
                removed_directory: false,
                received_at: Instant::now(),
            },
            &mut changes,
        );
        state.publish_web_changes(changes);
        assert_eq!(observed.lock().unwrap().last(), Some(&(id.clone(), true)));
        assert!(before.borrow().is_some());
        assert!(
            state
                .prepare_web_resource("w", Some(&root), id, "outside.txt", Theme::Light, false)
                .await
                .is_err()
        );
    }
}
