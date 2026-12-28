use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use svode_core::actors::resolver::ActorInvalidationPayload;
use svode_core::index::resolver::SpaceStatus;
use svode_core::routines::model::RoutineInvalidationPayload;
use svode_core::storage::lfs_download::LfsStatus;
use svode_core::variables::Change;
pub use svode_tools::host::ContentRelocation;

use crate::Address;
use crate::git::GitSignal;
use svode_protocol::Capability;

/// Declared interest in changes rooted at an issued project or Space.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SignalScope {
    Host,
    ExecutionHost,
    Project { project: String },
    Space { project: String, space: String },
}

impl SignalScope {
    pub fn address(&self) -> Address<'_> {
        match self {
            Self::Host | Self::ExecutionHost => Address::Host,
            Self::Project { project } => Address::Project(project),
            Self::Space { project, space } => Address::Space {
                space,
                project: Some(project),
            },
        }
    }
}

/// A Space file watch is addressed as it was registered with the watcher.
/// Other scoped invalidations identify both their project and their Space.
pub enum SignalTarget<'a> {
    Host,
    Project(&'a str),
    FileWatch(&'a str),
    ProjectSpace { project: &'a str, space: &'a str },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum FileChange {
    #[serde(rename = "file:created")]
    Created,
    #[serde(rename = "file:changed")]
    Changed,
    #[serde(rename = "file:deleted")]
    Deleted,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSignal {
    pub space: String,
    pub path: String,
    pub kind: &'static str,
    pub is_dir: bool,
    pub parent_path: String,
    pub affects_tree: bool,
    pub affects_metadata: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_nonce: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum RelocationSignal {
    Started {
        space: String,
    },
    Finished {
        space: String,
        relocations: Vec<ContentRelocation>,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppProcessInvalidation {
    pub project_path: String,
    pub owner_directory: String,
    /// On the byte channel publish this Project-relative identity, never
    /// the absolute host source path as a client-local path.
    #[serde(skip)]
    pub relative_owner: String,
}

/// Changes to project discovery and the membership of a registered project.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "name", content = "payload", rename_all_fields = "camelCase")]
pub enum ProjectSignal {
    #[serde(rename = "projects:changed")]
    RegistryChanged(()),
    #[serde(rename = "projects:saved-copy-removed")]
    SavedCopyRemoved { project_id: String },
    /// Client-local removal of machine bindings, not deletion of host projects.
    #[serde(rename = "projects:machine-unbound")]
    MachineUnbound { project_ids: Vec<String> },
    #[serde(rename = "project:retired")]
    ProjectRetired { project_path: String },
    #[serde(rename = "spaces:list_changed")]
    SpaceListChanged { project_path: String },
    #[serde(rename = "space:added")]
    SpaceAdded {
        project_path: String,
        space_id: String,
        space_path: String,
        status: SpaceStatus,
    },
    #[serde(rename = "space:removed")]
    SpaceRemoved {
        project_path: String,
        space_id: String,
    },
    #[serde(rename = "space:status_changed")]
    SpaceStatusChanged {
        project_path: String,
        space_id: String,
        old_status: SpaceStatus,
        new_status: SpaceStatus,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentInvalidationKind {
    Page,
    Binary,
    Boundary,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttachmentChange {
    pub path: String,
    pub kind: AttachmentInvalidationKind,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentsInvalidationPayload {
    pub space_path: String,
    pub owner_path: String,
    pub generation: u64,
    pub changes: Vec<AttachmentChange>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentsInvalidation {
    pub project_path: String,
    #[serde(flatten)]
    pub evidence: AttachmentsInvalidationPayload,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "name", content = "payload", rename_all_fields = "camelCase")]
pub enum DeviceAgentSignal {
    #[serde(rename = "agents:custom-changed")]
    CustomChanged(()),
    #[serde(rename = "agents:enabled-changed")]
    EnabledChanged(()),
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "name", content = "payload", rename_all_fields = "camelCase")]
pub enum ActorSignal {
    #[serde(rename = "actors:invalidated")]
    CatalogInvalidated {
        project_path: String,
        #[serde(flatten)]
        evidence: ActorInvalidationPayload,
    },
    #[serde(rename = "agent-actors:invalidated")]
    AgentActorsInvalidated {
        project_path: String,
        owner_path: String,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentContextInvalidation {
    pub project_path: String,
    pub space_path: String,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum VariablesChange {
    Mutation(Change),
    Owner {
        #[serde(rename = "ownerPath")]
        owner_path: PathBuf,
    },
    Unspecified(()),
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LfsStateChange {
    pub project_path: String,
    pub space_id: Option<String>,
    #[serde(flatten)]
    pub status: LfsStatus,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetsChange {
    pub project_path: String,
    pub space: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "name", content = "payload")]
pub enum StorageSignal {
    #[serde(rename = "space:lfs_state_changed")]
    LfsStateChanged(LfsStateChange),
    #[serde(rename = "space:assets_changed")]
    AssetsChanged(AssetsChange),
}

/// Change evidence identifies sources so clients can reload them or follow
/// their relocation. The signal never contains a source's data.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Signal {
    Project(ProjectSignal),
    DeviceAgents(DeviceAgentSignal),
    Actors(ActorSignal),
    AgentContext {
        name: &'static str,
        payload: AgentContextInvalidation,
    },

    Git(GitSignal),
    Storage(StorageSignal),
    Variables {
        name: &'static str,
        payload: VariablesChange,
    },
    Navigation {
        name: &'static str,
        payload: NavigationChange,
    },
    PersonalView {
        name: &'static str,
        payload: NavigationChange,
    },
    Mcp {
        name: &'static str,
        payload: (),
    },
    File {
        name: FileChange,
        payload: FileSignal,
    },
    Relocation {
        name: &'static str,
        payload: RelocationSignal,
    },
    AppProcess {
        name: &'static str,
        payload: AppProcessInvalidation,
    },
    WebSource {
        name: &'static str,
        payload: WebSourceChange,
    },
    Attachments {
        name: &'static str,
        payload: AttachmentsInvalidation,
    },
    Routine {
        name: &'static str,
        payload: RoutineInvalidationPayload,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSourceChange {
    pub project_path: String,
    pub capability_token: String,
    pub invalid: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigationChange {
    pub project_path: String,
}

impl Signal {
    pub fn relocation(space: String, relocations: Option<&[ContentRelocation]>) -> Self {
        Self::Relocation {
            name: "content:relocation",
            payload: match relocations {
                None => RelocationSignal::Started { space },
                Some(relocations) => RelocationSignal::Finished {
                    space,
                    relocations: relocations.to_vec(),
                },
            },
        }
    }

    pub fn app_process(project: &Path, owner: &Path) -> Option<Self> {
        let relative = owner.strip_prefix(project).ok()?;
        let relative_owner = svode_core::git::path::path_to_repo_path(
            relative,
            svode_core::git::path::RootMode::Allow,
        )
        .ok()?;
        Some(Self::AppProcess {
            name: "app-process:changed",
            payload: AppProcessInvalidation {
                project_path: svode_core::system_path::user_facing_path(project),
                owner_directory: svode_core::system_path::user_facing_path(owner),
                relative_owner,
            },
        })
    }

    pub fn attachments(payload: AttachmentsInvalidation) -> Self {
        Self::Attachments {
            name: "attachments:invalidated",
            payload,
        }
    }

    pub fn routine(payload: RoutineInvalidationPayload) -> Self {
        Self::Routine {
            name: "routines:invalidated",
            payload,
        }
    }

    pub fn agent_context(payload: AgentContextInvalidation) -> Self {
        Self::AgentContext {
            name: "agent-context:changed",
            payload,
        }
    }

    pub fn variables(payload: VariablesChange) -> Self {
        Self::Variables {
            name: "app-settings:variables-changed",
            payload,
        }
    }

    pub fn navigation_changed(project_path: String) -> Self {
        Self::Navigation {
            name: "navigation:changed",
            payload: NavigationChange { project_path },
        }
    }

    pub fn personal_view_changed(project_path: String) -> Self {
        Self::PersonalView {
            name: "personal-view:changed",
            payload: NavigationChange { project_path },
        }
    }

    pub fn mcp_status_changed() -> Self {
        Self::Mcp {
            name: "mcp:status-changed",
            payload: (),
        }
    }

    pub fn capability(&self) -> Capability {
        match self {
            Self::File { .. } | Self::Relocation { .. } => Capability::Pages,
            Self::Attachments { .. } => Capability::Attachments,
            Self::WebSource { .. } => Capability::ContentSource,
            Self::AppProcess { .. } => Capability::AppProcess,
            Self::Routine { .. } => Capability::RoutineDefinitions,
            Self::Project(ProjectSignal::RegistryChanged(_)) => Capability::ProjectCatalogue,
            Self::Project(
                ProjectSignal::SavedCopyRemoved { .. } | ProjectSignal::MachineUnbound { .. },
            ) => Capability::Projects,
            Self::Project(_) => Capability::ProjectDetails,
            Self::DeviceAgents(_) => Capability::DeviceAgents,
            Self::Actors(_) => Capability::Actors,
            Self::AgentContext { .. } => Capability::AgentContext,

            Self::Git(GitSignal::RepositoryAccessChanged { .. }) => Capability::RepositoryAccess,
            Self::Git(_) => Capability::Git,
            Self::Storage(_) => Capability::Storage,
            Self::Variables { .. } => Capability::Variables,
            Self::Navigation { .. } => Capability::Navigation,
            Self::PersonalView { .. } => Capability::PersonalViewQuery,
            Self::Mcp { .. } => Capability::Mcp,
        }
    }

    /// Match delivery without changing the address issued to a client or the
    /// key of its watch lease. These Git observers publish display paths on
    /// Windows while the channel subscribes with verbatim drive paths.
    pub(crate) fn matches_target(&self, accepts: impl Fn(SignalTarget<'_>) -> bool) -> bool {
        if accepts(self.target()) {
            return true;
        }
        #[cfg(windows)]
        {
            let path = match self {
                Self::Actors(ActorSignal::CatalogInvalidated { project_path, .. })
                | Self::Git(GitSignal::AutoVersion { project_path, .. }) => project_path,
                Self::Git(GitSignal::Committed { space_path, .. }) => space_path,
                _ => return false,
            };
            let plain = path.strip_prefix(r"\\?\").unwrap_or(path);
            if !matches!(plain.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic())
            {
                return false;
            }
            let prefixed;
            let other = if plain == path {
                prefixed = format!(r"\\?\{plain}");
                &prefixed
            } else {
                plain
            };
            accepts(match self {
                Self::Actors(_) | Self::Git(GitSignal::AutoVersion { .. }) => {
                    SignalTarget::Project(other)
                }
                _ => SignalTarget::FileWatch(other),
            })
        }
        #[cfg(not(windows))]
        false
    }

    pub fn target(&self) -> SignalTarget<'_> {
        match self {
            Self::DeviceAgents(_) => SignalTarget::Host,
            Self::Actors(signal) => match signal {
                ActorSignal::CatalogInvalidated { project_path, .. } => {
                    SignalTarget::Project(project_path)
                }
                ActorSignal::AgentActorsInvalidated {
                    project_path,
                    owner_path,
                } => SignalTarget::ProjectSpace {
                    project: project_path,
                    space: owner_path,
                },
            },
            Self::AgentContext { payload, .. } => SignalTarget::ProjectSpace {
                project: &payload.project_path,
                space: &payload.space_path,
            },

            Self::Git(signal) => signal.target(),
            Self::Variables { .. } | Self::Mcp { .. } => SignalTarget::Host,
            Self::Navigation { payload, .. } | Self::PersonalView { payload, .. } => {
                SignalTarget::Project(&payload.project_path)
            }
            Self::Storage(signal) => match signal {
                StorageSignal::LfsStateChanged(payload) => {
                    SignalTarget::Project(&payload.project_path)
                }
                StorageSignal::AssetsChanged(payload) => SignalTarget::ProjectSpace {
                    project: &payload.project_path,
                    space: &payload.space,
                },
            },
            Self::Project(signal) => match signal {
                ProjectSignal::RegistryChanged(())
                | ProjectSignal::SavedCopyRemoved { .. }
                | ProjectSignal::MachineUnbound { .. } => SignalTarget::Host,
                ProjectSignal::ProjectRetired { project_path }
                | ProjectSignal::SpaceListChanged { project_path }
                | ProjectSignal::SpaceAdded { project_path, .. }
                | ProjectSignal::SpaceRemoved { project_path, .. }
                | ProjectSignal::SpaceStatusChanged { project_path, .. } => {
                    SignalTarget::Project(project_path)
                }
            },
            Self::File { payload, .. } => SignalTarget::FileWatch(&payload.space),
            Self::Relocation { payload, .. } => match payload {
                RelocationSignal::Started { space } | RelocationSignal::Finished { space, .. } => {
                    SignalTarget::FileWatch(space)
                }
            },
            Self::AppProcess { payload, .. } => SignalTarget::Project(&payload.project_path),
            Self::WebSource { payload, .. } => SignalTarget::Project(&payload.project_path),
            Self::Attachments { payload, .. } => SignalTarget::ProjectSpace {
                project: &payload.project_path,
                space: &payload.evidence.space_path,
            },
            Self::Routine { payload, .. } => SignalTarget::ProjectSpace {
                project: &payload.project_path,
                space: &payload.space_path,
            },
        }
    }
}
