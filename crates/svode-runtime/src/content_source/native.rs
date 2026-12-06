//! Host proof for a deliberate same-machine OS intent. A display path is
//! not authority: resolve it using the ordinary content/catalogue owner.
use super::*;
use serde::{Deserialize, Serialize};
use svode_core::system_path;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum NativeSource {
    Document {
        space_id: Option<String>,
        target_path: String,
    },
    Media {
        space_id: Option<String>,
        target_path: String,
    },
    Asset {
        space_id: Option<String>,
        document_path: String,
        asset_path: String,
    },
    Artifact {
        owner_root: String,
        canonical_artifact_path: String,
    },
    Context {
        space_path: String,
        item_id: String,
        generation: u64,
        relative: Option<String>,
    },
    SessionCwd {
        session_id: String,
        cwd: String,
    },
    Issued {
        capability_token: String,
    },
    /// Explicit same-device open of the exact session observation. Preview
    /// eligibility is not native-open authority (oversized/unsupported media).
    SessionFile {
        session: svode_agents::identity::SessionKey,
        reference: super::session::SessionSourceReference,
        expected_participant: uuid::Uuid,
    },
}

/// A canonical local path and the object/version inspected by its host.
/// The client checks this immediately before handing the path to the OS.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativePathProof {
    pub path: PathBuf,
    directory: bool,
    size: u64,
    modified: Option<std::time::SystemTime>,
    created: Option<std::time::SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl NativePathProof {
    pub fn inspect(path: &Path, directory: bool) -> Result<Self, RuntimeError> {
        if !path.is_absolute() || system_path::is_network_path(&path.to_string_lossy()) {
            return Err(RuntimeError::AddressDenied);
        }
        let path = fs::canonicalize(path).map_err(|_| unavailable())?;
        let metadata = fs::symlink_metadata(&path).map_err(|_| unavailable())?;
        if metadata.file_type().is_symlink()
            || if directory {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err(RuntimeError::AddressDenied);
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            path,
            directory,
            size: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    pub fn require_current(&self) -> Result<&Path, RuntimeError> {
        if Self::inspect(&self.path, self.directory)? != *self {
            return Err(source_changed_error());
        }
        Ok(&self.path)
    }
}

fn canonical(path: &str) -> Result<PathBuf, RuntimeError> {
    let path = Path::new(path);
    if !path.is_absolute() || system_path::is_network_path(&path.to_string_lossy()) {
        return Err(RuntimeError::AddressDenied);
    }
    path.canonicalize().map_err(|_| unavailable())
}

fn registered_space(project: &Path, requested: &str) -> Result<PathBuf, RuntimeError> {
    let space = canonical(requested)?;
    let root = resolve_registered_owner(project, None).map_err(|_| unavailable())?;
    if space == root.space_path {
        return Ok(space);
    }
    let config = svode_core::space_config::read(&root.project_path).map_err(|_| unavailable())?;
    for entry in config.spaces.unwrap_or_default() {
        if resolve_registered_owner(project, Some(&entry.id))
            .is_ok_and(|owner| owner.space_path == space)
        {
            return Ok(space);
        }
    }
    Err(RuntimeError::AddressDenied)
}

pub(super) async fn resolve(
    host: &impl ContentSourceHost,
    project: &Path,
    source: NativeSource,
) -> Result<NativePathProof, RuntimeError> {
    if !host.allows_native_paths() || !host.admits_source_project(project) {
        return Err(RuntimeError::AddressDenied);
    }
    let project = project.canonicalize().map_err(|_| unavailable())?;
    let directory = matches!(&source, NativeSource::SessionCwd { .. });
    // A deliberate open of an observed/registered artifact may target the
    // directory itself. Preview/issued-file selectors remain regular files.
    let may_be_directory = matches!(
        &source,
        NativeSource::Artifact { .. } | NativeSource::SessionFile { .. }
    );
    let path = match source {
        NativeSource::Document {
            space_id,
            target_path,
        } => {
            document::resolve_document_source_for_external(
                &project,
                space_id.as_deref(),
                &target_path,
            )
            .map_err(document_error)?
            .path
        }
        NativeSource::Media {
            space_id,
            target_path,
        } => media::resolve_media_source_for_external(&project, space_id.as_deref(), &target_path)
            .map_err(media_error)?,
        NativeSource::Asset {
            space_id,
            document_path,
            asset_path,
        } => {
            let (id, relative) = resolve_asset(
                host.index_project_runtime().index(),
                &system_path::user_facing_path(&project),
                space_id,
                Some(&document_path),
                &asset_path,
            )
            .await?;
            let owner =
                resolve_registered_owner(&project, id.as_deref()).map_err(|_| unavailable())?;
            let path = owner
                .space_path
                .join(relative)
                .canonicalize()
                .map_err(|_| unavailable())?;
            if !path.starts_with(&owner.space_path) {
                return Err(RuntimeError::AddressDenied);
            }
            path
        }
        NativeSource::Artifact {
            owner_root,
            canonical_artifact_path,
        } => {
            let root = registered_space(&project, &owner_root)?;
            let path = canonical(&canonical_artifact_path)?;
            if !path.starts_with(&root) {
                return Err(RuntimeError::AddressDenied);
            }
            path
        }
        NativeSource::Context {
            space_path,
            item_id,
            generation,
            relative,
        } => {
            let space = registered_space(&project, &space_path)?;
            if !host.admits_context_handle(&item_id) {
                return Err(RuntimeError::AddressDenied);
            }
            // A deliberate native action re-observes the same catalogue:
            // an invalidated or replaced item may not keep its old admission.
            crate::agent_context::AgentContextOperations::agent_context_get_items(
                host,
                system_path::user_facing_path(&project),
                system_path::user_facing_path(&space),
            )
            .await?;
            host.context().native_item_path(
                &project,
                &space,
                &item_id,
                generation,
                relative.as_deref(),
            )?
        }
        NativeSource::SessionCwd { session_id, cwd } => {
            let catalogue = host
                .session_catalog()
                .list(
                    project.clone(),
                    host.sessions(),
                    host.setup(),
                    host.catalog_terminals(),
                )
                .await
                .map_err(RuntimeError::from)?;
            let session = catalogue
                .sessions
                .iter()
                .find(|row| row.is_addressed_by(&session_id))
                .ok_or(RuntimeError::AddressDenied)?;
            let expected = canonical(&cwd)?;
            let matches = session
                .cwd
                .as_deref()
                .into_iter()
                .chain(
                    session
                        .resume_command
                        .as_ref()
                        .and_then(|command| command.cwd.as_deref()),
                )
                .any(|path| canonical(path).is_ok_and(|path| path == expected));
            if !matches {
                return Err(RuntimeError::AddressDenied);
            }
            expected
        }
        NativeSource::SessionFile {
            session,
            reference,
            expected_participant,
        } => {
            if !host
                .session_source_owner()
                .is_some_and(|owner| owner.participant_id == expected_participant)
            {
                return Err(RuntimeError::AddressDenied);
            }
            let proof =
                super::session::SessionSourceProof::admit(host, &project, session, reference)
                    .await?;
            proof.resolve()?
        }
        NativeSource::Issued { capability_token } => {
            let source = host
                .sources()
                .get(host.source_consumer(), &project, &capability_token)?;
            source.resolve_target()?
        }
    };
    NativePathProof::inspect(&path, directory || (may_be_directory && path.is_dir()))
}
