//! One registry per admitted project route. A token identifies an exact
//! issuance, not a way to find the same path or reopen it on a new channel.

use RuntimeError::AddressDenied as Denied;
use serde_json::{Map, Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use svode_protocol::{
    RuntimeError,
    range::{FULL_RESPONSE_LIMIT, RangeFailure, ReadWindow, response_window},
};

pub mod export;
use export::ExportExtent;

/// The adapter wakes pending I/O. It does not choose which reads survive.
pub trait Wake: Default {
    fn retire(&self);
    fn changed(&self, revision: u64);
}

pub struct Binding<C, W> {
    pub client: Arc<C>,
    pub wake: W,
    pub mime: String,
    pub playback: bool,
    length: u64,
    web: bool,
    session: bool,
    parent: Option<String>,
}

impl<C, W> Binding<C, W> {
    pub fn extent(&self) -> ExportExtent {
        ExportExtent {
            length: self.length,
            playback: self.playback,
        }
    }

    pub fn window(&self, head: bool, range: Option<&str>) -> Result<ReadWindow, RangeFailure> {
        response_window(self.length, head, range, self.playback)
    }

    pub fn image_admission(&self) -> Option<ImageAdmission> {
        (self.session && self.mime.starts_with("image/"))
            .then_some(ImageAdmission(Duration::from_millis(50)))
    }
}

/// Only admission of a session image may wait for a busy stream slot.
/// The adapter supplies the clock. Once a stream opens it is never retried.
pub struct ImageAdmission(Duration);
impl ImageAdmission {
    pub const LIMIT: Duration = Duration::from_secs(8);
    pub fn retry(&mut self, error: &RuntimeError) -> Option<Duration> {
        if !matches!(error, RuntimeError::TransportBusy) {
            return None;
        }
        let delay = self.0;
        self.0 = (delay * 2).min(Duration::from_millis(500));
        Some(delay)
    }
}

struct Entry<C, W> {
    binding: Arc<Binding<C, W>>,
    revision: u64,
}

pub type Released<C, W> = Vec<(String, Arc<Binding<C, W>>)>;
pub struct Sources<C, W> {
    entries: HashMap<String, Entry<C, W>>,
    files: Arc<()>,
    pages: Arc<()>,
}

impl<C, W> Default for Sources<C, W> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            files: Arc::default(),
            pages: Arc::default(),
        }
    }
}

pub struct Issue {
    generation: Arc<()>,
    web: bool,
    session: bool,
    playback: bool,
}

impl Issue {
    pub fn needs_validation(&self) -> bool {
        self.web
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Validate,
    Revoke,
}

impl Action {
    pub fn for_call(operation: &str) -> Option<Self> {
        match operation {
            "content_source_validate" => Some(Self::Validate),
            "content_source_revoke" => Some(Self::Revoke),
            _ => None,
        }
    }
}

pub fn token(value: &Value) -> Result<&str, RuntimeError> {
    value["capabilityToken"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(Denied)
}
pub fn session_token(value: &Value) -> Result<&str, RuntimeError> {
    token(value)
        .ok()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(Denied)
}

fn session_descriptor(value: &Value) -> bool {
    value["sourceSpaceRelative"].is_null()
        && value["sourcePath"].is_null()
        && value["displayName"]
            .as_str()
            .is_some_and(|name| !name.is_empty() && !name.contains(['/', '\\']))
}

pub fn params(token: &str) -> Map<String, Value> {
    Map::from_iter([("capabilityToken".into(), json!(token))])
}

impl<C, W: Wake> Sources<C, W> {
    pub fn begin(&self, operation: &str, request: &Map<String, Value>) -> Option<Issue> {
        let (web, session) = match operation {
            "content_source_issue" => (false, false),
            "content_source_session_issue" => (false, true),
            "content_source_web_issue" => (true, false),
            "content_source_session_web_issue" => (true, true),
            _ => return None,
        };
        let playback = matches!(
            request.get("kind").and_then(Value::as_str),
            Some("playback" | "playback_asset" | "skill_playback")
        );
        Some(Issue {
            web,
            session,
            playback,
            generation: if web {
                self.pages.clone()
            } else {
                self.files.clone()
            },
        })
    }

    /// The caller can revoke the refused grant on this channel only.
    pub fn install(
        &mut self,
        issue: &Issue,
        client: Arc<C>,
        value: &mut Value,
        space_key: impl FnOnce(&str) -> Result<String, RuntimeError>,
        valid_entry: impl FnOnce(&str) -> bool,
        supports: impl FnOnce(&str, bool) -> bool,
    ) -> Result<(), RuntimeError> {
        let token = token(value)?.to_owned();
        if self.entries.contains_key(&token) {
            return Err(Denied);
        }
        let (length, mime, playback) = if issue.web {
            if !Arc::ptr_eq(&self.pages, &issue.generation)
                || !value["entry"].as_str().is_some_and(valid_entry)
            {
                return Err(Denied);
            }
            (0, String::new(), false)
        } else {
            if !Arc::ptr_eq(&self.files, &issue.generation)
                || (issue.session && !session_descriptor(value))
            {
                return Err(Denied);
            }
            if let Some(relative) = value["sourceSpaceRelative"].as_str() {
                value["sourceSpacePath"] = json!(space_key(relative)?);
            }
            let length = value["sizeBytes"].as_u64().ok_or(Denied)?;
            let mime = value["mimeType"]
                .as_str()
                .unwrap_or("application/octet-stream");
            let media = matches!(value["family"].as_str(), Some("audio" | "video"));
            let playback = if issue.session { media } else { issue.playback };
            if (playback && !media)
                || ((playback || mime != "application/octet-stream") && !supports(mime, playback))
            {
                return Err(Denied);
            }
            (length, mime.to_owned(), playback)
        };
        self.entries.insert(
            token,
            Entry {
                binding: Arc::new(Binding {
                    client,
                    wake: W::default(),
                    length,
                    mime,
                    playback,
                    web: issue.web,
                    session: issue.session,
                    parent: None,
                }),
                revision: 0,
            },
        );
        Ok(())
    }

    pub fn current(&self, id: &str, binding: &Arc<Binding<C, W>>) -> Result<(), RuntimeError> {
        self.entries
            .get(id)
            .filter(|e| Arc::ptr_eq(&e.binding, binding))
            .map(|_| ())
            .ok_or(Denied)
    }
    pub fn file(&self, id: &str, session: bool) -> Result<Arc<Binding<C, W>>, RuntimeError> {
        let entry = self.entries.get(id).ok_or(Denied)?;
        if entry.binding.web || entry.binding.session != session {
            return Err(Denied);
        }
        Ok(entry.binding.clone())
    }
    pub fn export(&self, id: &str, session: bool) -> Result<Arc<Binding<C, W>>, RuntimeError> {
        let file = self.file(id, session)?;
        if !file.playback && file.length > FULL_RESPONSE_LIMIT {
            return Err(Denied);
        }
        Ok(file)
    }
    pub fn web(&self, id: &str, require_session: bool) -> Result<Arc<Binding<C, W>>, RuntimeError> {
        let entry = self.entries.get(id).ok_or(Denied)?;
        if !entry.binding.web || (require_session && !entry.binding.session) {
            return Err(Denied);
        }
        Ok(entry.binding.clone())
    }
    pub fn revision(&self, id: &str, binding: &Arc<Binding<C, W>>) -> Result<u64, RuntimeError> {
        self.current(id, binding)?;
        Ok(self.entries[id].revision)
    }
    pub fn check_revision(
        &self,
        id: &str,
        binding: &Arc<Binding<C, W>>,
        revision: u64,
    ) -> Result<(), RuntimeError> {
        if self.revision(id, binding)? != revision {
            return Err(Denied);
        }
        Ok(())
    }
    pub fn attach_raw(
        &mut self,
        id: &str,
        parent: &Arc<Binding<C, W>>,
        revision: u64,
        value: &Value,
    ) -> Result<(), RuntimeError> {
        self.check_revision(id, parent, revision)?;
        let raw = session_token(value)?;
        if !parent.session
            || !parent.web
            || value["format"] != "html"
            || !session_descriptor(value)
            || self.entries.contains_key(raw)
        {
            return Err(Denied);
        }
        let length = value["sizeBytes"].as_u64().ok_or(Denied)?;
        self.entries.insert(
            raw.into(),
            Entry {
                binding: Arc::new(Binding {
                    client: parent.client.clone(),
                    wake: W::default(),
                    length,
                    mime: "application/octet-stream".into(),
                    playback: false,
                    web: false,
                    session: true,
                    parent: Some(id.into()),
                }),
                revision: 0,
            },
        );
        Ok(())
    }

    pub fn project_action(
        &mut self,
        id: &str,
        action: Action,
    ) -> Result<Option<Arc<Binding<C, W>>>, RuntimeError> {
        let Some(entry) = self.entries.get(id) else {
            return if action == Action::Revoke {
                Ok(None)
            } else {
                Err(Denied)
            };
        };
        if entry.binding.session {
            return Err(Denied);
        }
        let binding = entry.binding.clone();
        if action == Action::Revoke {
            self.release(id);
        }
        Ok(Some(binding))
    }

    fn remove(&mut self, select: impl Fn(&str, &Binding<C, W>) -> bool) -> Released<C, W> {
        let mut removed = Vec::new();
        self.entries.retain(|id, entry| {
            if !select(id, &entry.binding) {
                return true;
            }
            entry.binding.wake.retire();
            removed.push((id.clone(), entry.binding.clone()));
            false
        });
        removed
    }
    pub fn release(&mut self, id: &str) -> Released<C, W> {
        self.remove(|key, b| key == id || b.parent.as_deref() == Some(id))
    }
    pub fn reject(&mut self, id: &str, binding: &Arc<Binding<C, W>>) -> Released<C, W> {
        if self.current(id, binding).is_ok() {
            self.release(id)
        } else {
            Vec::new()
        }
    }

    pub fn clear(&mut self, web_only: bool) -> Released<C, W> {
        self.pages = Arc::default();
        if !web_only {
            self.files = Arc::default();
        }
        self.remove(|_, b| !web_only || b.web || b.parent.is_some())
    }
    pub fn signal(&mut self, id: &str, client: &C, invalid: bool) -> Option<Released<C, W>> {
        let entry = self.entries.get_mut(id)?;
        if !entry.binding.web || !std::ptr::eq(entry.binding.client.as_ref(), client) {
            return None;
        }
        if invalid || entry.revision == u64::MAX {
            return Some(self.release(id));
        }
        entry.revision += 1;
        entry.binding.wake.changed(entry.revision);
        Some(self.remove(|_, b| b.parent.as_deref() == Some(id)))
    }
}

/// Only the explicitly selected session's participant can request an item.
/// Even a linked project with the same project root needs its own proof.
#[derive(Clone, Copy)]
pub struct SessionSource(uuid::Uuid);
impl SessionSource {
    pub fn admit(
        linked: bool,
        expected: Option<uuid::Uuid>,
        participant: uuid::Uuid,
    ) -> Result<Self, RuntimeError> {
        if linked && expected.is_none() || expected.is_some_and(|id| id != participant) {
            return Err(Denied);
        }
        Ok(Self(participant))
    }
    pub fn request(
        &self,
        project: &str,
        session: impl serde::Serialize,
        reference: impl serde::Serialize,
    ) -> Value {
        json!({"projectPath":project,"session":session,"reference":reference,"expectedParticipant":self.0})
    }
}

pub fn web_change(evidence: &Value) -> Option<(&str, bool)> {
    Some((token(evidence).ok()?, evidence["invalid"].as_bool()?))
}

pub fn web_params(
    token: &str,
    relative: &str,
    theme: impl serde::Serialize,
    head: bool,
) -> Map<String, Value> {
    let mut request = params(token);
    request.insert("relative".into(), json!(relative));
    request.insert("theme".into(), json!(theme));
    request.insert("head".into(), json!(head));
    request
}

pub fn web_ticket(
    head: bool,
    ticket: Option<&str>,
    allowed_mime: bool,
) -> Result<Option<&str>, RuntimeError> {
    if !allowed_mime || head == ticket.is_some() {
        return Err(Denied);
    }
    Ok(ticket)
}

/// Count the validated, announced byte extent independently of how the
/// platform buffers the response, writes a file or forwards a socket.
pub struct ExactBytes(u64);
impl ExactBytes {
    pub fn buffer(window: &ReadWindow, announced: Option<u64>) -> Result<Self, RuntimeError> {
        if window.length > FULL_RESPONSE_LIMIT {
            return Err(Denied);
        }
        Self::open(window.length, announced)
    }
    pub fn open(expected: u64, announced: Option<u64>) -> Result<Self, RuntimeError> {
        if announced != Some(expected) {
            return Err(Denied);
        }
        Ok(Self(expected))
    }
    pub fn accept(&mut self, chunk: &[u8]) -> Result<(), RuntimeError> {
        self.0 = self.0.checked_sub(chunk.len() as u64).ok_or(Denied)?;
        Ok(())
    }
    pub fn finish(self) -> Result<(), RuntimeError> {
        if self.0 != 0 {
            return Err(Denied);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Default)]
    struct TestWake(AtomicBool);
    impl Wake for TestWake {
        fn retire(&self) {
            self.0.store(true, Ordering::Relaxed)
        }
        fn changed(&self, _: u64) {}
    }

    #[test]
    fn release_precedes_late_install_and_the_same_token_cannot_revive_a_reader() {
        let mut sources = Sources::<(), TestWake>::default();
        let client = Arc::new(());
        let reply = json!({"capabilityToken":"same","sizeBytes":5});
        let install = |sources: &mut Sources<(), TestWake>, issue: &Issue| {
            sources.install(
                issue,
                client.clone(),
                &mut reply.clone(),
                |_| Err(Denied),
                |_| false,
                |_, _| false,
            )
        };
        let begin = |sources: &Sources<(), TestWake>| {
            sources.begin("content_source_issue", &Map::new()).unwrap()
        };
        let pending = begin(&sources);
        sources.clear(false);
        assert!(install(&mut sources, &pending).is_err());
        let new = begin(&sources);
        install(&mut sources, &new).unwrap();
        let first = sources.file("same", false).unwrap();
        assert!(sources.file("same", true).is_err());
        assert!(sources.project_action("same", Action::Revoke).is_ok());
        assert!(first.wake.0.load(Ordering::Relaxed));
        let next = begin(&sources);
        install(&mut sources, &next).unwrap();
        assert!(sources.current("same", &first).is_err());
        assert!(sources.reject("same", &first).is_empty());
        assert!(sources.file("same", false).is_ok());
    }

    #[test]
    fn a_changed_page_rejects_late_downloads_and_cancels_its_children() {
        let mut sources = Sources::<(), TestWake>::default();
        let client = Arc::new(());
        let pending = sources
            .begin("content_source_session_web_issue", &Map::new())
            .unwrap();
        let mut page = json!({"capabilityToken":"web","entry":"file.html"});
        sources
            .install(
                &pending,
                client.clone(),
                &mut page,
                |_| Err(Denied),
                |_| true,
                |_, _| false,
            )
            .unwrap();
        let web = sources.web("web", true).unwrap();
        let token = "f".repeat(64);
        let child = json!({"capabilityToken":token,"sizeBytes":15,"displayName":"file.html","format":"html"});
        sources.attach_raw("web", &web, 0, &child).unwrap();
        let raw = sources.export(&token, true).unwrap();
        assert!(sources.export(&token, false).is_err());
        assert!(sources.project_action(&token, Action::Revoke).is_err());
        assert!(sources.signal("web", &(), true).is_none());
        assert_eq!(sources.signal("web", &client, false).unwrap().len(), 1);
        assert!(raw.wake.0.load(Ordering::Relaxed));
        assert!(sources.export(&token, true).is_err());
        assert!(sources.attach_raw("web", &web, 0, &child).is_err());
        sources.attach_raw("web", &web, 1, &child).unwrap();
        assert_eq!(sources.release("web").len(), 2);
        assert!(sources.web("web", true).is_err());
    }

    #[test]
    fn no_partial_or_extra_bytes_or_unconfirmed_participant() {
        assert!(ExactBytes::open(4, None).is_err());
        assert!(ExactBytes::open(4, Some(3)).is_err());
        let mut transfer = ExactBytes::open(4, Some(4)).unwrap();
        transfer.accept(b"abc").unwrap();
        assert!(transfer.accept(b"de").is_err());
        assert!(transfer.finish().is_err());
        let owner = uuid::Uuid::nil();
        assert!(SessionSource::admit(true, None, owner).is_err());
        assert!(SessionSource::admit(false, Some(uuid::Uuid::from_u128(1)), owner).is_err());
        assert!(SessionSource::admit(true, Some(owner), owner).is_ok());
        assert!(web_ticket(true, Some("t"), true).is_err());
        assert!(web_ticket(false, None, true).is_err());
    }
}
