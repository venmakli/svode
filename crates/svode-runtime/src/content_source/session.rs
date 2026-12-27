//! Personal session source provenance, shared by ordinary content and the
//! future isolated session HTML profile. This is not path-list authority.
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};
use svode_agents::{
    SessionFileProof,
    identity::SessionKey,
    session_files::{FileSelector, ItemFile, TextReference},
};
use svode_core::{project::registry, runtime::session_origin::SessionOriginStore, system_path};

use super::{ContentSourceHost, source_changed_error};
use crate::{agent_sessions::CatalogOwner, session_attachments::SessionAttachments};
use svode_protocol::RuntimeError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionSourceReference {
    Activity { item: ItemFile },
    Custody { reference: String },
}

#[derive(Clone)]
enum Evidence {
    Activity {
        proof: SessionFileProof,
        candidate: PathBuf,
    },
    Custody {
        attachments: SessionAttachments,
        reference: String,
    },
}

/// This proof captures the exact registered project, personal owner and
/// original session evidence. The format gate is deliberately separate.
#[derive(Clone)]
pub struct SessionSourceProof {
    project: PathBuf,
    project_id: String,
    config_dir: PathBuf,
    origins: SessionOriginStore,
    session: SessionKey,
    durable_origin: bool,
    evidence: Evidence,
    canonical: PathBuf,
}

pub fn unavailable() -> RuntimeError {
    RuntimeError::operation(
        "content_source",
        serde_json::json!({
            "kind":"source_inaccessible", "reason":"session_source_unavailable",
            "message":"Session file is no longer available"
        }),
    )
}

pub fn html_required(name: Option<&str>) -> RuntimeError {
    RuntimeError::operation(
        "content_source",
        serde_json::json!({
            "kind":"capability_unavailable", "reason":"session_html_unavailable",
            "displayName":name, "message":"HTML requires an isolated session viewport"
        }),
    )
}

impl SessionSourceProof {
    pub async fn admit(
        host: &impl ContentSourceHost,
        requested_project: &Path,
        session: SessionKey,
        reference: SessionSourceReference,
    ) -> Result<Self, RuntimeError> {
        let identity = host.identity_host();
        let own = CatalogOwner::for_host(identity);
        if host.session_source_owner() != Some(own) {
            return Err(RuntimeError::AddressDenied);
        }
        let project = requested_project
            .canonicalize()
            .map_err(|_| RuntimeError::AddressDenied)?;
        if !host.admits_session_source_project(&project) {
            return Err(RuntimeError::AddressDenied);
        }
        let registered = registry::find_by_path(identity.config_dir(), &project)
            .map_err(|_| RuntimeError::AddressDenied)?;
        let config_dir = identity
            .config_dir()
            .canonicalize()
            .map_err(|_| RuntimeError::AddressDenied)?;
        let origins = SessionOriginStore::new(&config_dir, own.machine_id, own.participant_id);
        let origin = origins
            .lookup(&session.origin_storage_key())
            .map_err(|_| RuntimeError::AddressDenied)?;
        if origin
            .as_ref()
            .is_some_and(|origin| origin.project_id != registered.id)
        {
            return Err(RuntimeError::AddressDenied);
        }
        let durable_origin = origin.is_some();
        let evidence = match reference {
            SessionSourceReference::Custody { reference } => {
                let attachments = identity.session_attachments().clone();
                // Claimed/accepted custody has its own exact durable session
                // association. It need not have a live provider or writer.
                attachments
                    .resolve(&registered.id, &session, &reference)
                    .map_err(|_| unavailable())?;
                Evidence::Custody {
                    attachments,
                    reference,
                }
            }
            SessionSourceReference::Activity { item } => {
                let runtime = host.sessions().runtime().clone();
                let proof = runtime
                    .observe_session_file(&session, item.clone())
                    .ok_or(RuntimeError::AddressDenied)?;
                if !durable_origin {
                    if !legacy_project(&config_dir, &registered.id, &project, proof.cwd())
                        || !host
                            .session_catalog()
                            .legacy_source_session(
                                project.clone(),
                                session.clone(),
                                runtime,
                                host.catalog_terminals(),
                                own,
                            )
                            .await
                            .map_err(|_| RuntimeError::AddressDenied)?
                    {
                        return Err(RuntimeError::AddressDenied);
                    }
                }
                let candidate = resolve_observed(
                    proof.observed(),
                    &item.selector,
                    proof.cwd(),
                    host.session_catalog().home_dir(),
                )?;
                Evidence::Activity { proof, candidate }
            }
        };
        let canonical = match &evidence {
            Evidence::Custody {
                attachments,
                reference,
            } => attachments
                .resolve(&registered.id, &session, reference)
                .map_err(|_| unavailable())?,
            Evidence::Activity { candidate, .. } => {
                let canonical = candidate.canonicalize().map_err(|_| unavailable())?;
                // Ordinary links never bypass the retained custody manifest
                // or open runtime state. The owner's normal documents and
                // media outside the project remain eligible.
                if canonical.starts_with(&config_dir) {
                    return Err(RuntimeError::AddressDenied);
                }
                canonical
            }
        };
        let proof = Self {
            project,
            project_id: registered.id,
            config_dir,
            origins,
            session,
            durable_origin,
            evidence,
            canonical,
        };
        proof.resolve()?;
        if !host.admits_session_source_project(&proof.project) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(proof)
    }

    pub fn project(&self) -> &Path {
        &self.project
    }
    /// HTML's existing source profile must additionally check the original
    /// final component, not silently turn an observed symlink into a root.
    pub fn original_candidate(&self) -> Result<PathBuf, RuntimeError> {
        self.resolve()?;
        Ok(match &self.evidence {
            Evidence::Activity { candidate, .. } => candidate.clone(),
            Evidence::Custody { .. } => self.canonical.clone(),
        })
    }

    pub(super) fn is_custody(&self) -> bool {
        matches!(&self.evidence, Evidence::Custody { .. })
    }

    pub(super) fn permits_web_resource(&self, path: &Path) -> bool {
        if self.is_custody() {
            path == self.canonical
        } else {
            !path.starts_with(&self.config_dir)
        }
    }

    /// Canonical registered project containing a path, if any. Resource
    /// requests may not introduce authority over another registered copy.
    pub(super) fn registered_project(&self, path: &Path) -> Result<Option<PathBuf>, RuntimeError> {
        let registry = registry::read(&self.config_dir).map_err(|_| unavailable())?;
        Ok(registry
            .spaces
            .into_iter()
            .filter_map(|entry| {
                let path = PathBuf::from(entry.path);
                path.is_absolute()
                    .then(|| path.canonicalize().unwrap_or(path))
            })
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count()))
    }

    pub fn display_name(&self) -> Option<&str> {
        self.canonical.file_name()?.to_str()
    }

    /// Cheap ownership fence per chunk; the actual item/literal proof and
    /// canonical file are checked on issue, validate, open and final EOF.
    pub fn scope_valid(&self) -> bool {
        if registry::resolve_id(&self.config_dir, &self.project_id)
            .ok()
            .and_then(|entry| Path::new(&entry.path).canonicalize().ok())
            .as_ref()
            != Some(&self.project)
        {
            return false;
        }
        let origin = self.origins.lookup(&self.session.origin_storage_key());
        match origin {
            Ok(Some(origin)) if origin.project_id == self.project_id => {}
            Ok(None) if !self.durable_origin => {
                if let Evidence::Activity { proof, .. } = &self.evidence
                    && !legacy_project(
                        &self.config_dir,
                        &self.project_id,
                        &self.project,
                        proof.cwd(),
                    )
                {
                    return false;
                }
            }
            _ => return false,
        }
        match &self.evidence {
            Evidence::Activity { proof, .. } => proof.current(),
            Evidence::Custody { .. } => true,
        }
    }

    pub fn resolve(&self) -> Result<PathBuf, RuntimeError> {
        if !self.scope_valid() {
            return Err(source_changed_error());
        }
        let current = match &self.evidence {
            Evidence::Activity { proof, candidate } => {
                if !proof.current() {
                    return Err(source_changed_error());
                }
                let current = candidate.canonicalize().map_err(|_| unavailable())?;
                if current.starts_with(&self.config_dir) {
                    return Err(RuntimeError::AddressDenied);
                }
                current
            }
            Evidence::Custody {
                attachments,
                reference,
            } => attachments
                .resolve(&self.project_id, &self.session, reference)
                .map_err(|_| unavailable())?,
        };
        if current != self.canonical || !self.scope_valid() {
            return Err(source_changed_error());
        }
        Ok(current)
    }

    /// Do not leave an admitted stream asleep at zero credit after its
    /// evidence disappears (including eviction without a projection delta).
    pub async fn invalidated(&self) {
        loop {
            if self.resolve().is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

fn legacy_project(config: &Path, id: &str, project: &Path, cwd: &Path) -> bool {
    let Ok(cwd) = cwd.canonicalize() else {
        return false;
    };
    let Ok(registry) = registry::read(config) else {
        return false;
    };
    let mut best: Option<(usize, String, PathBuf)> = None;
    let mut ambiguous = false;
    for entry in registry.spaces {
        let Ok(root) = Path::new(&entry.path).canonicalize() else {
            continue;
        };
        if !cwd.starts_with(&root) {
            continue;
        }
        let depth = root.components().count();
        match &best {
            Some((previous, _, _)) if *previous > depth => {}
            Some((previous, _, _)) if *previous == depth => ambiguous = true,
            _ => {
                best = Some((depth, entry.id, root));
                ambiguous = false;
            }
        }
    }
    !ambiguous && best.is_some_and(|(_, owner, root)| owner == id && root == project)
}

/// Resolve only an already proven observed literal using the host's cwd and
/// home. Never accept a client-expanded path as a substitute for that literal.
fn resolve_observed(
    value: &str,
    selector: &FileSelector,
    cwd: &Path,
    home: &Path,
) -> Result<PathBuf, RuntimeError> {
    let is_link = matches!(
        selector,
        FileSelector::Text {
            syntax: TextReference::Link | TextReference::Image,
            ..
        }
    );
    let value = if is_link {
        value
            .trim()
            .split_once('#')
            .map_or(value.trim(), |(path, _)| path)
    } else {
        value
    };
    let uri = value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"));
    let value = if uri {
        let parsed = url::Url::parse(value).map_err(|_| unavailable())?;
        // A file URI is a host-local object only; no network or URI scheme.
        if parsed.scheme() != "file" || parsed.host_str().is_some_and(|host| host != "localhost") {
            return Err(unavailable());
        }
        parsed
            .to_file_path()
            .map_err(|_| unavailable())?
            .to_str()
            .ok_or_else(unavailable)?
            .to_owned()
    } else if matches!(
        selector,
        FileSelector::Text {
            syntax: TextReference::Link | TextReference::Image,
            ..
        }
    ) {
        percent_encoding::percent_decode_str(value)
            .decode_utf8()
            .map_err(|_| unavailable())?
            .into_owned()
    } else {
        value.to_owned()
    };
    let value = if matches!(selector, FileSelector::Text { .. }) {
        strip_line_suffix(&value)
    } else {
        &value
    };
    if value.contains('\0') || system_path::is_network_path(value) || value.is_empty() {
        return Err(unavailable());
    }
    let path = Path::new(value);
    let path = if path.is_absolute() {
        path.to_owned()
    } else if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        home.join(rest)
    } else if matches!(
        selector,
        FileSelector::Text {
            syntax: TextReference::Link | TextReference::Image,
            ..
        }
    ) {
        // A relative link has the session cwd as base. Non-file schemes and
        // anchors are not paths, even when the provider writes them.
        if value.starts_with('#') || value.starts_with('~') || value.contains(':') {
            return Err(unavailable());
        }
        cwd.join(path)
    } else {
        return Err(unavailable());
    };
    if !path.is_absolute() || system_path::is_network_path(&path.to_string_lossy()) {
        return Err(unavailable());
    }
    Ok(path)
}

fn strip_line_suffix(value: &str) -> &str {
    static SUFFIX: OnceLock<regex::Regex> = OnceLock::new();
    let regex = SUFFIX
        .get_or_init(|| regex::Regex::new(r"(?:#L\d+(?:-L\d+)?|:\d+(?::\d+|-\d+)?)$").unwrap());
    regex.find(value).map_or(value, |m| &value[..m.start()])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn literal_resolution_uses_host_roots_and_rejects_non_files() {
        let fixture = tempfile::tempdir().unwrap();
        let cwd = &fixture.path().join("project");
        let home = &fixture.path().join("home");
        let link = FileSelector::Text {
            literal: "".into(),
            syntax: TextReference::Link,
        };
        assert_eq!(
            resolve_observed("notes/Doc%20One.pdf#L12", &link, cwd, home).unwrap(),
            cwd.join("notes/Doc One.pdf")
        );
        assert_eq!(
            resolve_observed("~/Media.pdf:42", &link, cwd, home).unwrap(),
            home.join("Media.pdf")
        );
        assert_eq!(
            resolve_observed("Report.pdf%23final.pdf", &link, cwd, home).unwrap(),
            cwd.join("Report.pdf#final.pdf")
        );
        let inline = FileSelector::Text {
            literal: String::new(),
            syntax: TextReference::InlineCode,
        };
        let hash = cwd.join("Report.pdf#final.pdf");
        assert_eq!(
            resolve_observed(hash.to_str().unwrap(), &inline, cwd, home).unwrap(),
            hash
        );
        assert!(resolve_observed("https://example.test/file.pdf", &link, cwd, home).is_err());
        assert!(resolve_observed("//host/share/file.pdf", &link, cwd, home).is_err());
        assert!(
            resolve_observed(
                "relative.pdf",
                &FileSelector::ToolLocation {
                    path: "relative.pdf".into()
                },
                cwd,
                home
            )
            .is_err()
        );
    }
}
