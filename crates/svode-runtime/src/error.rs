mod agent_projection;

use serde::Serialize;
use svode_core::git::access::{RepositoryAccessBlocker, RepositoryAccessRefusal};
use svode_core::variables::{self as core, SourceOwner};

/// Why a catalog or one of its owners cannot be read. `owner` holds the
/// affected files; the Global owner means application settings shared by
/// every project. Recovery is offered only for a finishable journal.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VariablesProblem {
    pub category: core::Category,
    /// Absent for a failure outside the Variables model.
    pub code: Option<core::Error>,
    pub owner: SourceOwner,
    pub file: Option<String>,
    pub section: Option<&'static str>,
    pub recoverable: bool,
}
impl VariablesProblem {
    pub fn new(failure: core::Failure, owner: SourceOwner) -> Self {
        Self {
            category: failure.error.category(),
            recoverable: failure.error == core::Error::PendingRecovery,
            code: Some(failure.error),
            owner,
            file: failure
                .file
                .as_deref()
                .map(svode_core::system_path::user_facing_path),
            section: failure.section,
        }
    }
    /// A failure outside the Variables model; its cause is not guessed.
    pub fn unknown(owner: SourceOwner) -> Self {
        Self {
            category: core::Category::Unknown,
            code: None,
            owner,
            file: None,
            section: None,
            recoverable: false,
        }
    }
}
impl std::fmt::Display for VariablesProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.code {
            Some(code) => code.fmt(f),
            None => f.write_str("Variables cannot be read"),
        }
    }
}

impl From<svode_core::actors::ActorError> for AppError {
    fn from(error: svode_core::actors::ActorError) -> Self {
        match error {
            svode_core::actors::ActorError::Io(error) => Self::Io(error),
            svode_core::actors::ActorError::Git(error) => error.into(),
            svode_core::actors::ActorError::GitCommandFailed(message) => {
                Self::GitCommandFailed(message)
            }
            svode_core::actors::ActorError::FileNotFound(message) => Self::FileNotFound(message),
            svode_core::actors::ActorError::General(message) => Self::General(message),
        }
    }
}

impl From<svode_core::collections::CollectionError> for AppError {
    fn from(error: svode_core::collections::CollectionError) -> Self {
        match error {
            svode_core::collections::CollectionError::Io(error) => Self::Io(error),
            svode_core::collections::CollectionError::Schema(message) => {
                Self::General(format!("schema error: {message}"))
            }
            svode_core::collections::CollectionError::NewerVersion(message) => {
                Self::General(message)
            }
            svode_core::collections::CollectionError::Index(message) => Self::Index(message),
            svode_core::collections::CollectionError::Sqlx(error) => Self::Db(error),
            svode_core::collections::CollectionError::FrontmatterParse(message) => {
                Self::FrontmatterParse(message)
            }
            svode_core::collections::CollectionError::FileNotFound(path) => {
                Self::FileNotFound(path)
            }
            svode_core::collections::CollectionError::SerdeJson(error) => Self::Serde(error),
            svode_core::collections::CollectionError::General(message) => Self::General(message),
            svode_core::collections::CollectionError::Git(error) => error.into(),
            svode_core::collections::CollectionError::Actor(error) => error.into(),
            svode_core::collections::CollectionError::PageSource(error) => error.into(),
            svode_core::collections::CollectionError::DocumentNameConflict(conflict) => {
                Self::DocumentNameConflict(conflict)
            }
            svode_core::collections::CollectionError::Recovery { cause, paths } => {
                Self::PageWriteRecovery { cause, paths }
            }
            svode_core::collections::CollectionError::PathInOtherSpace { path, space_id }
            | svode_core::collections::CollectionError::RelationTargetInOtherSpace {
                path,
                space_id,
            } => Self::PathInOtherSpace { path, space_id },
        }
    }
}

impl From<svode_core::agent_adapters::SourceRegistryError> for AppError {
    fn from(error: svode_core::agent_adapters::SourceRegistryError) -> Self {
        match error {
            svode_core::agent_adapters::SourceRegistryError::PathNotAccessible(message) => {
                Self::PathNotAccessible(message)
            }
        }
    }
}

impl From<svode_agents::AgentRuntimeError> for AppError {
    fn from(error: svode_agents::AgentRuntimeError) -> Self {
        Self::AgentRuntime(error)
    }
}

impl From<svode_agents::adapters::AdapterError> for AppError {
    fn from(error: svode_agents::adapters::AdapterError) -> Self {
        Self::AgentAdapter(error)
    }
}

impl From<svode_agents::custom::CustomAgentError> for AppError {
    fn from(error: svode_agents::custom::CustomAgentError) -> Self {
        Self::CustomAgent(error)
    }
}

impl From<svode_agents::host::AgentSetupError> for AppError {
    fn from(error: svode_agents::host::AgentSetupError) -> Self {
        use svode_agents::host::AgentSetupError;
        match error {
            AgentSetupError::HomeUnavailable => Self::PathNotAccessible(error.to_string()),
            AgentSetupError::InvalidConfig(message) => Self::General(message),
            AgentSetupError::Io(error) => Self::Io(error),
            AgentSetupError::Serde(error) => Self::Serde(error),
            AgentSetupError::CustomAgent(error) => error.into(),
            AgentSetupError::Adapter(error) => error.into(),
        }
    }
}

impl From<svode_core::agent_context::AgentContextError> for AppError {
    fn from(error: svode_core::agent_context::AgentContextError) -> Self {
        match error {
            svode_core::agent_context::AgentContextError::PathNotAccessible(message) => {
                Self::PathNotAccessible(message)
            }
            svode_core::agent_context::AgentContextError::General(message) => {
                Self::General(message)
            }
            svode_core::agent_context::AgentContextError::SourceRegistry(
                svode_core::agent_adapters::SourceRegistryError::PathNotAccessible(message),
            ) => Self::PathNotAccessible(message),
        }
    }
}

/// Mutation paths keep the plain Variables message; catalog reads build a
/// structured `VariablesProblem` where the affected owner is known.
impl From<svode_core::variables::Failure> for AppError {
    fn from(failure: svode_core::variables::Failure) -> Self {
        Self::Storage(failure.to_string())
    }
}

impl From<svode_core::routines::local::LocalConfigError> for AppError {
    fn from(error: svode_core::routines::local::LocalConfigError) -> Self {
        match error {
            svode_core::routines::local::LocalConfigError::Io(error) => Self::Io(error),
            svode_core::routines::local::LocalConfigError::Serde(error) => Self::Serde(error),
            svode_core::routines::local::LocalConfigError::Storage(error) => {
                Self::Storage(error.to_string())
            }
        }
    }
}

impl From<svode_core::default_agent::DefaultAgentError> for AppError {
    fn from(error: svode_core::default_agent::DefaultAgentError) -> Self {
        match error {
            svode_core::default_agent::DefaultAgentError::Io(error) => Self::Io(error),
            error => Self::General(error.to_string()),
        }
    }
}

impl From<svode_core::space_config::SpaceConfigError> for AppError {
    fn from(error: svode_core::space_config::SpaceConfigError) -> Self {
        use svode_core::space_config::SpaceConfigError;
        match error {
            SpaceConfigError::Missing(path) => Self::FileNotFound(path),
            SpaceConfigError::Io(error) => Self::Io(error),
            SpaceConfigError::Serde(error) => Self::Serde(error),
            SpaceConfigError::Storage(error) => Self::Storage(error.to_string()),
            error @ (SpaceConfigError::Unreadable(_) | SpaceConfigError::Exists) => {
                Self::General(error.to_string())
            }
        }
    }
}

impl From<svode_core::project::ProjectError> for AppError {
    fn from(error: svode_core::project::ProjectError) -> Self {
        use svode_core::project::ProjectError;
        match error {
            ProjectError::InvalidFolder(path) | ProjectError::PathNotAccessible(path) => {
                Self::PathNotAccessible(path)
            }
            ProjectError::FileAlreadyExists(path) => Self::FileAlreadyExists(path),
            ProjectError::ProjectAlreadyExists(path) => Self::ProjectAlreadyExists(path),
            ProjectError::ProjectNested { path, project } => Self::ProjectNested { path, project },
            ProjectError::Registry(error) => error.into(),
            ProjectError::Config(error) => error.into(),
            ProjectError::LocalConfig(error) => error.into(),
            ProjectError::Git(error) => error.into(),
            ProjectError::Io(error) => Self::Io(error),
            error @ (ProjectError::NameRequired
            | ProjectError::NoProjectRepository
            | ProjectError::RollbackIncomplete { .. }) => Self::General(error.to_string()),
        }
    }
}

impl From<svode_core::project::registry::RegistryError> for AppError {
    fn from(error: svode_core::project::registry::RegistryError) -> Self {
        use svode_core::project::registry::RegistryError;
        match error {
            RegistryError::Io(error) => Self::Io(error),
            RegistryError::Json(error) => Self::Serde(error),
            RegistryError::Busy(path) => Self::SourceBusy { path },
            error @ (RegistryError::NotRegistered | RegistryError::Ambiguous) => {
                Self::Storage(error.to_string())
            }
        }
    }
}

impl From<svode_core::index::IndexError> for AppError {
    fn from(error: svode_core::index::IndexError) -> Self {
        match error {
            svode_core::index::IndexError::Io(error) => Self::Io(error),
            svode_core::index::IndexError::Sqlx(error) => Self::Db(error),
            svode_core::index::IndexError::Git(error) => error.into(),
            svode_core::index::IndexError::AgentContext(error) => error.into(),
            svode_core::index::IndexError::SpaceNotFound(id) => Self::SpaceNotFound(id),
            svode_core::index::IndexError::Index(message) => Self::Index(message),
        }
    }
}

impl From<svode_core::index::update::IndexUpdateError> for AppError {
    fn from(error: svode_core::index::update::IndexUpdateError) -> Self {
        match error {
            svode_core::index::update::IndexUpdateError::Sqlx(error) => Self::Db(error),
            svode_core::index::update::IndexUpdateError::Index(error) => error.into(),
            svode_core::index::update::IndexUpdateError::Routine(error) => error.into(),
            svode_core::index::update::IndexUpdateError::Observation(error) => error.into(),
        }
    }
}

impl From<svode_core::routines::RoutineStoreError> for AppError {
    fn from(error: svode_core::routines::RoutineStoreError) -> Self {
        match error {
            svode_core::routines::RoutineStoreError::Io(error) => Self::Io(error),
            svode_core::routines::RoutineStoreError::Sqlx(error) => Self::Db(error),
            svode_core::routines::RoutineStoreError::Index(error) => error.into(),
            svode_core::routines::RoutineStoreError::Local(error) => error.into(),
            svode_core::routines::RoutineStoreError::General(message) => Self::General(message),
        }
    }
}

impl From<svode_core::routines::service::RoutineServiceError> for AppError {
    fn from(error: svode_core::routines::service::RoutineServiceError) -> Self {
        use svode_core::routines::service::RoutineServiceError;
        match error {
            RoutineServiceError::Io(error) => Self::Io(error),
            RoutineServiceError::Serde(error) => Self::Serde(error),
            RoutineServiceError::FileNotFound(path) => Self::FileNotFound(path),
            RoutineServiceError::FileAlreadyExists(path) => Self::FileAlreadyExists(path),
            RoutineServiceError::SpaceNotFound(id) => Self::SpaceNotFound(id),
            RoutineServiceError::PathNotAccessible(path) => Self::PathNotAccessible(path),
            RoutineServiceError::Db(error) => Self::Db(error),
            RoutineServiceError::General(message) => Self::General(message),
            RoutineServiceError::Git(error) => error.into(),
            RoutineServiceError::Index(error) => error.into(),
            RoutineServiceError::Store(error) => error.into(),
            RoutineServiceError::SpaceConfig(error) => error.into(),
        }
    }
}

impl From<svode_core::routines::observation::ObservationError> for AppError {
    fn from(error: svode_core::routines::observation::ObservationError) -> Self {
        match error {
            svode_core::routines::observation::ObservationError::Sqlx(error) => Self::Db(error),
            svode_core::routines::observation::ObservationError::Serde(error) => Self::Serde(error),
        }
    }
}

impl From<svode_core::apps::manifest::AppManifestError> for AppError {
    fn from(error: svode_core::apps::manifest::AppManifestError) -> Self {
        use svode_core::apps::manifest::AppManifestError;
        match error {
            AppManifestError::Io(error) => Self::Io(error),
            AppManifestError::PageSource(error) => error.into(),
            AppManifestError::Git(error) => error.into(),
            AppManifestError::PathNotAccessible(path) => Self::PathNotAccessible(path),
        }
    }
}

impl From<svode_core::git::GitError> for AppError {
    fn from(error: svode_core::git::GitError) -> Self {
        use svode_core::git::GitError;
        match error {
            GitError::GitNotFound => Self::GitNotFound,
            GitError::GitUnsupported { version } => Self::GitUnsupported { version },
            GitError::GitCommandFailed(message) => Self::GitCommandFailed(message),
            GitError::PathNotAccessible(path) => Self::PathNotAccessible(path),
            GitError::RepositoryAccessDenied {
                repository_id,
                status,
                reason,
            } => Self::RepositoryAccessDenied {
                repository_id,
                status,
                reason,
                blockers: Vec::new(),
            },
            GitError::SourceBusy { path } => Self::SourceBusy { path },
            GitError::PublicationBlocked { repository, reason } => {
                Self::GitPublicationBlocked { repository, reason }
            }
            GitError::BranchBlocked { reason } => Self::GitBranchBlocked { reason },
            GitError::PushRejected {
                reason,
                object_count,
                lfs_declaration,
            } => Self::GitPushRejected {
                reason,
                object_count,
                lfs_declaration,
            },
            GitError::PullBlocked { repository, files } => {
                Self::GitPullBlocked { repository, files }
            }
            GitError::StatusTimedOut {
                repository,
                seconds,
            } => Self::GitStatusTimedOut {
                repository,
                seconds,
            },
            GitError::SaveFailed {
                failure,
                reason,
                exit_code,
                path_count,
                path_sample,
            } => Self::GitSaveFailed {
                failure,
                reason,
                exit_code,
                path_count,
                path_sample,
            },
            GitError::SyncFailed(failure) => Self::GitSyncFailed(failure),
            GitError::Conflict(message) => Self::GitConflict(message),
            GitError::VersionAuthorConflict => Self::GitVersionAuthorConflict,
            GitError::ConflictMarkers { path } => Self::GitConflictMarkers { path },
            GitError::AuthRequired(message) => Self::GitAuthRequired(message),
            GitError::NoRemote => Self::GitNoRemote,
            GitError::RemoteNotEmpty => Self::GitRemoteNotEmpty,
            GitError::InvalidUrl(url) => Self::InvalidUrl(url),
            GitError::Io(error) => Self::Io(error),
            GitError::Serde(error) => Self::Serde(error),
            GitError::General(message) => Self::General(message),
        }
    }
}

impl From<svode_core::content_tree::ContentTreeError> for AppError {
    fn from(error: svode_core::content_tree::ContentTreeError) -> Self {
        use svode_core::content_tree::ContentTreeError;
        match error {
            ContentTreeError::Io(error) => Self::Io(error),
            ContentTreeError::Serde(error) => Self::Serde(error),
            ContentTreeError::FileNotFound(path) => Self::FileNotFound(path),
            ContentTreeError::PathNotAccessible(path) => Self::PathNotAccessible(path),
            ContentTreeError::Source(error) => error.into(),
            ContentTreeError::Invalid(message) => Self::General(message),
            ContentTreeError::UnreadableOrder(path) => Self::TreeOrderUnreadable {
                path: path.display().to_string(),
            },
        }
    }
}

impl From<svode_core::page::frontmatter::FrontmatterError> for AppError {
    fn from(error: svode_core::page::frontmatter::FrontmatterError) -> Self {
        use svode_core::page::frontmatter::FrontmatterError;
        match error {
            FrontmatterError::Parse(message) => Self::FrontmatterParse(message),
            FrontmatterError::InvalidField(_) => Self::General(error.to_string()),
        }
    }
}

impl From<svode_core::page::PageSourceError> for AppError {
    fn from(error: svode_core::page::PageSourceError) -> Self {
        use svode_core::page::PageSourceError;
        match error {
            PageSourceError::Missing(path) => Self::FileNotFound(path),
            PageSourceError::SpaceNotFound(id) => Self::SpaceNotFound(id),
            PageSourceError::InvalidConfig(error) => Self::Serde(error),
            PageSourceError::InvalidPath(path)
            | PageSourceError::Forbidden(path)
            | PageSourceError::InvalidOwner(path) => Self::PathNotAccessible(path),
            PageSourceError::InvalidEncoding(path) => Self::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid UTF-8: {path}"),
            )),
            PageSourceError::Access(path) => Self::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                path,
            )),
            PageSourceError::Io(error) => Self::Io(error),
        }
    }
}

impl From<svode_core::runtime::session::SessionError> for AppError {
    fn from(error: svode_core::runtime::session::SessionError) -> Self {
        use svode_core::runtime::session::SessionError;
        match error {
            SessionError::Project(error) => error.into(),
            SessionError::OtherProject { .. } => Self::General(error.to_string()),
        }
    }
}

impl From<svode_core::page::PageError> for AppError {
    fn from(error: svode_core::page::PageError) -> Self {
        use svode_core::page::PageError;
        match error {
            PageError::Io(error) => Self::Io(error),
            PageError::Serde(error) => Self::Serde(error),
            PageError::FileNotFound(path) => Self::FileNotFound(path),
            PageError::FileAlreadyExists(path) => Self::FileAlreadyExists(path),
            PageError::FrontmatterParse(message) => Self::FrontmatterParse(message),
            PageError::SpaceNotFound(id) => Self::SpaceNotFound(id),
            PageError::PathNotAccessible(path) => Self::PathNotAccessible(path),
            PageError::Index(message) => Self::Index(message),
            PageError::Db(error) => Self::Db(error),
            PageError::Storage(message) => Self::Storage(message),
            PageError::ImportCancelled => {
                Self::General("Attachment import cancelled before publication".into())
            }
            PageError::LfsNotReady(reason) => Self::LfsNotReady(reason),
            PageError::DocumentNameConflict(conflict) => Self::DocumentNameConflict(conflict),
            PageError::Recovery { cause, paths } => Self::PageWriteRecovery { cause, paths },
            PageError::InvalidEncoding(path) => Self::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid UTF-8: {path}"),
            )),
            PageError::SourceBusy { path } => Self::SourceBusy { path },
            PageError::SourceStale { path } => Self::SourceStale { path },
            PageError::TitleRenameRequired { path, kind } => {
                Self::TitleRenameRequired { path, kind }
            }
            PageError::UnsupportedRenameTarget { path } => Self::UnsupportedRenameTarget { path },
            PageError::UnsupportedMoveParent { path } => Self::UnsupportedMoveParent { path },
            PageError::PathInOtherSpace { path, space_id }
            | PageError::RelationTargetInOtherSpace { path, space_id } => {
                Self::PathInOtherSpace { path, space_id }
            }
            PageError::General(message) => Self::General(message),
            PageError::Git(error) => error.into(),
            PageError::Actor(error) => error.into(),
            PageError::AgentContext(error) => error.into(),
            PageError::Routine(error) => error.into(),
            PageError::Observation(error) => error.into(),
        }
    }
}

impl From<svode_core::storage::config::StorageConfigError> for AppError {
    fn from(error: svode_core::storage::config::StorageConfigError) -> Self {
        use svode_core::storage::config::StorageConfigError;
        match error {
            StorageConfigError::Missing(path) => Self::FileNotFound(path),
            StorageConfigError::Io(error) => Self::Io(error),
            StorageConfigError::Serde(error) => Self::Serde(error),
        }
    }
}

impl From<svode_core::storage::scope::AssetsScopeError> for AppError {
    fn from(error: svode_core::storage::scope::AssetsScopeError) -> Self {
        use svode_core::storage::scope::AssetsScopeError;
        match error {
            AssetsScopeError::Config(error) => error.into(),
            AssetsScopeError::Index(error) => error.into(),
        }
    }
}

impl From<svode_core::storage::policy::StoragePolicyError> for AppError {
    fn from(error: svode_core::storage::policy::StoragePolicyError) -> Self {
        use svode_core::storage::policy::StoragePolicyError;
        match error {
            StoragePolicyError::Io(error) => Self::Io(error),
            StoragePolicyError::Storage(message) => Self::Storage(message),
            StoragePolicyError::Git(error) => error.into(),
        }
    }
}

impl From<svode_core::storage::strategy::StrategyError> for AppError {
    fn from(error: svode_core::storage::strategy::StrategyError) -> Self {
        use svode_core::storage::strategy::StrategyError;
        match error {
            StrategyError::Inherited => Self::StrategyInherited,
            StrategyError::Unsupported(message) => Self::Storage(message),
            error @ StrategyError::ActiveStrategy { .. } => Self::Storage(error.to_string()),
            StrategyError::Config(error) => error.into(),
            StrategyError::Policy(error) => error.into(),
        }
    }
}

impl From<svode_core::storage::lfs::LfsError> for AppError {
    fn from(error: svode_core::storage::lfs::LfsError) -> Self {
        use svode_core::storage::lfs::LfsError;
        match error {
            LfsError::Git(error) => error.into(),
            LfsError::Storage(message) => Self::Storage(message),
        }
    }
}

/// A denial names its repositories by the user-facing location the windows
/// use to name their owners and open their Git settings.
impl RepositoryAccessRefusal for AppError {
    fn access_blockers(&self) -> Option<&[RepositoryAccessBlocker]> {
        match self {
            Self::RepositoryAccessDenied { blockers, .. } if !blockers.is_empty() => Some(blockers),
            _ => None,
        }
    }
}

impl From<svode_core::storage::routes::ManagedRouteError> for AppError {
    fn from(error: svode_core::storage::routes::ManagedRouteError) -> Self {
        use svode_core::storage::routes::ManagedRouteError;
        match error {
            ManagedRouteError::Io(error) => Self::Io(error),
            ManagedRouteError::Malformed(message) => Self::Storage(message),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("File not found: {0}")]
    FileNotFound(String),

    #[error("File already exists: {0}")]
    FileAlreadyExists(String),

    #[error("Frontmatter parse error: {0}")]
    FrontmatterParse(String),

    #[error("File watcher error: {0}")]
    Watcher(String),

    #[error(
        "Could not confirm Space creation. Check the Space list and project folder before retrying."
    )]
    SpaceCreationUnconfirmed,

    #[error("Space not found: {0}")]
    SpaceNotFound(String),

    #[error("Path not accessible: {0}")]
    PathNotAccessible(String),

    #[error("App process requires an open project or its retained App owner")]
    AppProjectNotOpen,

    #[error("The project still has live work")]
    ProjectLiveWork {
        work: Vec<crate::lifecycle::ActiveWork>,
    },

    #[error("Project already exists at: {0}")]
    ProjectAlreadyExists(String),

    #[error("This folder has no Svode project. Choose Create project and select this folder.")]
    ProjectFolderUninitialized,

    #[error(
        "Required local Routine records are missing. Choose Clone in Svode and select a new folder."
    )]
    ProjectRoutineHistoryMissing,

    #[error("{path} is inside the Svode project {project}: create a space in that project instead")]
    ProjectNested { path: String, project: String },

    #[error("Agent CLI not found: {0}")]
    AgentCliNotFound(String),

    #[error("Agent spawn failed: {0}")]
    AgentSpawnFailed(String),

    #[error("Git not found")]
    GitNotFound,

    #[error(
        "Git {version} is older than {}, the oldest Git Svode supports. Update Git, then retry.",
        svode_core::git::version::GitVersion::MINIMUM
    )]
    GitUnsupported { version: String },

    #[error("Git command failed: {0}")]
    GitCommandFailed(String),
    #[error("Project publication blocked: {reason:?}")]
    GitPublicationBlocked {
        repository: String,
        reason: svode_core::git::publication::PublicationBlockReason,
    },

    #[error(
        "Git branch preparation blocked: {reason:?}. Restore the branch and local work in Git, then retry."
    )]
    GitBranchBlocked {
        reason: svode_core::git::branch::BranchBlockReason,
    },

    #[error("Git push rejected: {reason:?}")]
    GitPushRejected {
        reason: svode_core::git::push_rejection::PushRejectionReason,
        object_count: Option<usize>,
        lfs_declaration: Option<svode_core::storage::lfs_declaration::LfsDeclarationState>,
    },

    #[error("Git pull blocked by uncommitted or untracked files in {repository}: {}", files.join(", "))]
    GitPullBlocked {
        repository: String,
        files: Vec<String>,
    },

    #[error("Git did not return the status of {repository} within {seconds} seconds")]
    GitStatusTimedOut { repository: String, seconds: u64 },

    #[error("Git save of {failure}: {reason} ({path_count} paths)")]
    GitSaveFailed {
        failure: svode_core::git::diagnostics::GitFailure,
        reason: &'static str,
        exit_code: Option<i32>,
        path_count: usize,
        path_sample: Option<String>,
    },

    #[error("Git sync of {0} failed")]
    GitSyncFailed(svode_core::git::diagnostics::GitFailure),

    #[error(
        "A version with a different author is still being completed in this repository. Retry after it finishes."
    )]
    GitVersionAuthorConflict,

    #[error("Git conflict: {0}")]
    GitConflict(String),

    #[error("Git conflict: Conflict markers remain in {path}")]
    GitConflictMarkers { path: String },

    #[error("Git auth required: {0}")]
    GitAuthRequired(String),

    #[error(
        "Repository access denied: repository={repository_id}, status={status}, reason={reason}"
    )]
    RepositoryAccessDenied {
        repository_id: String,
        status: String,
        reason: String,
        /// Every blocking repository of the gated operation; the top-level
        /// fields describe the first of them.
        blockers: Vec<RepositoryAccessBlocker>,
    },

    #[error("Git no remote configured")]
    GitNoRemote,

    #[error("Remote repository is not empty")]
    GitRemoteNotEmpty,

    #[error("Invalid URL: {0}")]
    InvalidUrl(String),

    #[error("Index error: {0}")]
    Index(String),

    #[error("Database error: {0}")]
    Db(#[from] sqlx::Error),

    #[error("Storage: {0}")]
    Storage(String),

    #[error("{}", .0.import_message())]
    LfsNotReady(svode_core::storage::connection::LfsNotReady),

    #[error("{0}")]
    VariablesProblem(VariablesProblem),

    #[error("strategy is inherited from project")]
    StrategyInherited,

    #[error("Git identity not configured")]
    IdentityMissing,

    #[error("Invalid identity field: {0}")]
    IdentityInvalid(&'static str),

    #[error("Page name is already used in this container")]
    DocumentNameConflict(svode_core::page::naming::DocumentNameConflict),

    #[error("Page write recovery failed after {cause}; unrestored paths: {paths:?}")]
    PageWriteRecovery { cause: String, paths: Vec<String> },

    #[error("Source is busy: another Svode operation is writing {path}; retry later")]
    SourceBusy { path: String },

    #[error("Source changed after it was read: {path}; read it again and reapply the change")]
    SourceStale { path: String },

    #[error("Page order file {path} cannot be read; fix or remove it, then reorder again")]
    TreeOrderUnreadable { path: String },

    #[error("{path} is a {kind}: rename it by changing its title")]
    TitleRenameRequired {
        path: String,
        kind: svode_core::page::TitledContent,
    },

    #[error("{path} cannot be renamed by path: only a folder without a title can")]
    UnsupportedRenameTarget { path: String },

    #[error(
        "{path} cannot be a move parent: use a folder, a folder Page or its README.md, a leaf Page, or an empty path for the Space root"
    )]
    UnsupportedMoveParent { path: String },

    #[error("{path} belongs to Space {space_id}; run the operation in that Space")]
    PathInOtherSpace { path: String, space_id: String },

    #[error("{0}")]
    AgentRuntime(svode_agents::AgentRuntimeError),

    #[error("{0}")]
    AgentAdapter(svode_agents::adapters::AdapterError),

    #[error("{0}")]
    CustomAgent(svode_agents::custom::CustomAgentError),

    #[error(transparent)]
    LocalOwnership(#[from] crate::local::LocalError),

    #[error("The project runtime lacks a required capability")]
    RuntimeCapabilityUnavailable,

    #[error("{0}")]
    General(String),
}

impl AppError {
    pub fn kind(&self) -> &'static str {
        match self {
            AppError::Io(_) => "io",
            AppError::Serde(_) => "serde",
            AppError::FileNotFound(_) => "file_not_found",
            AppError::FileAlreadyExists(_) => "file_already_exists",
            AppError::FrontmatterParse(_) => "frontmatter_parse",
            AppError::Watcher(_) => "watcher",
            AppError::SpaceNotFound(_) => "space_not_found",
            AppError::SpaceCreationUnconfirmed => "space_creation_unconfirmed",
            AppError::PathNotAccessible(_) => "path_not_accessible",
            AppError::AppProjectNotOpen => "app_project_not_open",
            AppError::ProjectLiveWork { .. } => "project_live_work",
            AppError::ProjectAlreadyExists(_) => "project_already_exists",
            AppError::ProjectFolderUninitialized => "project_folder_uninitialized",
            AppError::ProjectRoutineHistoryMissing => "project_routine_history_missing",
            AppError::ProjectNested { .. } => "project_nested",
            AppError::AgentCliNotFound(_) => "agent_cli_not_found",
            AppError::AgentSpawnFailed(_) => "agent_spawn_failed",
            AppError::GitNotFound => "git_not_found",
            AppError::GitUnsupported { .. } => "git_unsupported",
            AppError::GitCommandFailed(_) => "git_command_failed",
            AppError::GitPublicationBlocked { .. } => "git_publication_blocked",
            AppError::GitBranchBlocked { .. } => "git_branch_blocked",
            AppError::GitPushRejected { .. } => "git_push_rejected",
            AppError::GitPullBlocked { .. } => "git_pull_blocked",
            AppError::GitStatusTimedOut { .. } => "git_status_timed_out",
            AppError::GitSaveFailed { .. } => "git_save_failed",
            AppError::GitSyncFailed(_) => "git_sync_failed",
            AppError::GitConflict(_) | AppError::GitConflictMarkers { .. } => "git_conflict",
            AppError::GitVersionAuthorConflict => "git_version_author_conflict",
            AppError::GitAuthRequired(_) => "git_auth_required",
            AppError::RepositoryAccessDenied { .. } => "repository_access_denied",
            AppError::GitNoRemote => "git_no_remote",
            AppError::GitRemoteNotEmpty => "git_remote_not_empty",
            AppError::InvalidUrl(_) => "invalid_url",
            AppError::Index(_) => "index",
            AppError::Db(_) => "db",
            AppError::Storage(_) => "storage",
            AppError::LfsNotReady(_) => "lfs_not_ready",
            AppError::VariablesProblem(_) => "variables_problem",
            AppError::StrategyInherited => "strategy_inherited",
            AppError::IdentityMissing => "identity_missing",
            AppError::IdentityInvalid(_) => "identity_invalid",
            AppError::DocumentNameConflict(_) => "page_name_conflict",
            AppError::PageWriteRecovery { .. } => "page_write_recovery",
            AppError::SourceBusy { .. } => "source_busy",
            AppError::SourceStale { .. } => "source_stale",
            AppError::TreeOrderUnreadable { .. } => "tree_order_unreadable",
            AppError::TitleRenameRequired { .. } => "title_rename_required",
            AppError::UnsupportedRenameTarget { .. } => "unsupported_rename_target",
            AppError::UnsupportedMoveParent { .. } => "unsupported_move_parent",
            AppError::PathInOtherSpace { .. } => "path_in_other_space",
            AppError::AgentRuntime(_) => "agent_runtime",
            AppError::AgentAdapter(_) => "agent_adapter",
            AppError::CustomAgent(_) => "custom_agent",
            AppError::LocalOwnership(crate::local::LocalError::ProjectOwned(_)) => {
                "project_runtime_owned"
            }
            AppError::LocalOwnership(_) => "project_runtime_ownership_unavailable",
            AppError::RuntimeCapabilityUnavailable => "capability_unavailable",
            AppError::General(_) => "general",
        }
    }
}

impl Serialize for AppError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            AppError::PageWriteRecovery { cause, paths } => {
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "cause": cause, "paths": paths }).serialize(serializer)
            }
            AppError::VariablesProblem(problem) => {
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "problem": problem }).serialize(serializer)
            }
            AppError::LfsNotReady(reason) => {
                lfs_not_ready_transport(self.kind(), self.to_string(), reason).serialize(serializer)
            }
            AppError::AgentRuntime(error) => {
                let code = serde_json::to_value(error)
                    .ok()
                    .and_then(|value| value.get("code").cloned());
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "code": code }).serialize(serializer)
            }
            AppError::AgentAdapter(error) => {
                let mut value = serde_json::to_value(error).unwrap_or_default();
                if let Some(fields) = value.as_object_mut() {
                    fields.insert("kind".into(), self.kind().into());
                    fields.insert("message".into(), self.to_string().into());
                }
                value.serialize(serializer)
            }
            AppError::CustomAgent(error) => {
                let mut value = serde_json::to_value(error).unwrap_or_default();
                if let Some(fields) = value.as_object_mut() {
                    fields.insert("kind".into(), self.kind().into());
                    fields.insert("message".into(), self.to_string().into());
                }
                value.serialize(serializer)
            }
            AppError::FileAlreadyExists(path)
            | AppError::SourceBusy { path }
            | AppError::SourceStale { path }
            | AppError::TreeOrderUnreadable { path }
            | AppError::TitleRenameRequired { path, .. }
            | AppError::UnsupportedRenameTarget { path }
            | AppError::UnsupportedMoveParent { path } => {
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "path": path }).serialize(serializer)
            }
            AppError::PathInOtherSpace { path, space_id } => {
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "path": path, "spaceId": space_id }).serialize(serializer)
            }
            AppError::ProjectLiveWork { work } => {
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "work": work }).serialize(serializer)
            }
            AppError::ProjectNested { path, project } => {
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "path": path, "project": project }).serialize(serializer)
            }
            AppError::GitPublicationBlocked { repository, reason } => {
                svode_core::git::publication::BlockedTransport { kind: self.kind(), repository, reason }.serialize(serializer)
            }
            AppError::GitBranchBlocked { reason } => {
                serde_json::json!({ "kind": self.kind(), "reason": reason }).serialize(serializer)
            }
            AppError::ProjectFolderUninitialized
            | AppError::ProjectRoutineHistoryMissing
            | AppError::GitVersionAuthorConflict => serde_json::json!({ "kind": self.kind(), "message": self.to_string() }).serialize(serializer),
            AppError::GitConflictMarkers { path } => {
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "reason": "markers", "path": path }).serialize(serializer)
            }
            AppError::GitUnsupported { version } => {
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "version": version, "minimumVersion": svode_core::git::version::GitVersion::MINIMUM.to_string() }).serialize(serializer)
            }
            AppError::GitPushRejected { reason, object_count, lfs_declaration } => {
                serde_json::json!({ "kind": self.kind(), "reason": reason, "objectCount": object_count, "lfsDeclaration": lfs_declaration }).serialize(serializer)
            }
            AppError::GitPullBlocked { repository, files } => {
                serde_json::json!({ "kind": self.kind(), "repository": repository, "files": files }).serialize(serializer)
            }
            AppError::GitStatusTimedOut { repository, seconds } => {
                serde_json::json!({ "kind": self.kind(), "message": self.to_string(), "repository": repository, "seconds": seconds }).serialize(serializer)
            }
            AppError::GitSaveFailed { failure, reason, exit_code, path_count, path_sample } => {
                serde_json::json!({ "kind": self.kind(), "repository": failure.repository, "stage": failure.stage, "cause": failure.cause, "reason": reason, "exitCode": exit_code, "pathCount": path_count, "pathSample": path_sample }).serialize(serializer)
            }
            AppError::GitSyncFailed(failure) => {
                let mut value = serde_json::json!({ "kind": self.kind(), "repository": failure.repository, "stage": failure.stage, "cause": failure.cause });
                if let Some(transfer) = &failure.transfer {
                    value["transfer"] = serde_json::json!(transfer);
                }
                value.serialize(serializer)
            }
            AppError::RepositoryAccessDenied {
                repository_id,
                status,
                reason,
                blockers,
            } => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct StructuredError<'a> {
                    kind: &'static str,
                    repository_id: &'a str,
                    status: &'a str,
                    reason: &'a str,
                    blockers: &'a [RepositoryAccessBlocker],
                }
                StructuredError {
                    kind: self.kind(),
                    repository_id,
                    status,
                    reason,
                    blockers,
                }
                .serialize(serializer)
            }
            AppError::DocumentNameConflict(conflict) => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct StructuredError<'a> {
                    kind: &'static str,
                    conflict: &'a svode_core::page::naming::DocumentNameConflict,
                }
                StructuredError {
                    kind: self.kind(),
                    conflict,
                }
                .serialize(serializer)
            }
            _ => serializer.serialize_str(&self.to_string()),
        }
    }
}

/// A managed import refused by the Git LFS route: the reason by kind and
/// stable code, with the strategy or Secret name it names, so the frontend
/// shows it in the interface language. No Secret value or path is sent.
fn lfs_not_ready_transport(
    kind: &'static str,
    message: String,
    reason: &svode_core::storage::connection::LfsNotReady,
) -> serde_json::Value {
    use svode_core::storage::connection::LfsNotReady;
    let mut value = serde_json::json!({
        "kind": kind,
        "message": message,
        "code": reason.code(),
        "reason": match reason {
            LfsNotReady::StrategyMismatch { .. } => "strategy_mismatch",
            LfsNotReady::S3AddressMissing => "s3_address_missing",
            LfsNotReady::S3NotConnected { .. } => "s3_not_connected",
            LfsNotReady::Secret(_) => "secret",
            LfsNotReady::S3CheckFailed { .. } => "s3_check_failed",
            LfsNotReady::LfsToolingUnavailable { .. } => "lfs_tooling_unavailable",
            LfsNotReady::RemoteUnreachable => "remote_unreachable",
            LfsNotReady::RemoteOffline => "remote_offline",
        },
    });
    match reason {
        LfsNotReady::StrategyMismatch { strategy } => value["strategy"] = strategy.as_str().into(),
        LfsNotReady::Secret(failure) => value["secret"] = failure.name.as_str().into(),
        _ => {}
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_runtime_error_serializes_its_code() {
        let value =
            serde_json::to_value(AppError::from(svode_agents::AgentRuntimeError::TurnActive))
                .unwrap();

        assert_eq!(value["kind"], "agent_runtime");
        assert_eq!(value["code"], "turn_active");
        assert_eq!(value["message"], "a turn is already active in this session");
    }

    #[test]
    fn qwen_legacy_drive_root_survives_the_runtime_operation_wire() {
        let error = svode_protocol::RuntimeError::from(AppError::from(
            svode_agents::AgentRuntimeError::QwenLegacyDriveRoot,
        ));
        let wire = serde_json::to_value(error).unwrap();
        let svode_protocol::RuntimeError::Operation { code, evidence } =
            serde_json::from_value(wire).unwrap()
        else {
            panic!("missing operation error");
        };
        assert_eq!(code, "agent_runtime");
        assert_eq!(evidence["kind"], "agent_runtime");
        assert_eq!(evidence["code"], "qwen_legacy_drive_root");
        assert_eq!(
            evidence["message"],
            "Qwen Code could not resolve the drive root of a legacy session"
        );
    }

    #[test]
    fn publication_refusals_serialize_the_core_transport_shape() {
        use svode_core::git::publication::{BlockedSpace, PublicationBlockReason, SpaceBlockClass};
        let project = serde_json::to_value(AppError::from(
            svode_core::git::GitError::PublicationBlocked {
                repository: "/project".into(),
                reason: PublicationBlockReason::SourceUnavailable,
            },
        ))
        .unwrap();
        assert_eq!(
            project,
            serde_json::json!({
                "kind": "git_publication_blocked",
                "repository": "/project",
                "reason": "source_unavailable",
            })
        );
        let spaces = serde_json::to_value(AppError::from(
            svode_core::git::GitError::PublicationBlocked {
                repository: "/project".into(),
                reason: PublicationBlockReason::Spaces {
                    spaces: vec![
                        BlockedSpace {
                            path: "compliance".into(),
                            class: SpaceBlockClass::LocalCommits,
                        },
                        BlockedSpace {
                            path: "legal".into(),
                            class: SpaceBlockClass::Missing,
                        },
                    ],
                },
            },
        ))
        .unwrap();
        assert_eq!(
            spaces,
            serde_json::json!({
                "kind": "git_publication_blocked",
                "repository": "/project",
                "reason": "spaces",
                "spaces": [
                    { "path": "compliance", "class": "local_commits" },
                    { "path": "legal", "class": "missing" },
                ],
            })
        );
    }

    #[test]
    fn outdated_git_refusal_serializes_the_release_found_and_the_minimum() {
        let value =
            serde_json::to_value(AppError::from(svode_core::git::GitError::GitUnsupported {
                version: "2.30.1".into(),
            }))
            .unwrap();
        assert_eq!(value["kind"], "git_unsupported");
        assert_eq!(value["version"], "2.30.1");
        assert_eq!(value["minimumVersion"], "2.31.0");
        assert_eq!(
            value["message"],
            "Git 2.30.1 is older than 2.31.0, the oldest Git Svode supports. Update Git, then retry."
        );
    }

    #[test]
    fn taken_name_serializes_its_kind_message_and_path() {
        let value = serde_json::to_value(AppError::from(
            svode_core::page::PageError::FileAlreadyExists("docs/New folder".into()),
        ))
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "kind": "file_already_exists",
                "message": "File already exists: docs/New folder",
                "path": "docs/New folder",
            })
        );
    }

    #[test]
    fn rename_target_refusals_serialize_their_kind_and_path() {
        let titled = serde_json::to_value(AppError::from(
            svode_core::page::PageError::TitleRenameRequired {
                path: "Plan.md".into(),
                kind: svode_core::page::TitledContent::Page,
            },
        ))
        .unwrap();
        assert_eq!(titled["kind"], "title_rename_required");
        assert_eq!(titled["path"], "Plan.md");
        assert_eq!(
            titled["message"],
            "Plan.md is a Page: rename it by changing its title"
        );

        let unsupported = serde_json::to_value(AppError::from(
            svode_core::page::PageError::UnsupportedRenameTarget {
                path: "photo.png".into(),
            },
        ))
        .unwrap();
        assert_eq!(unsupported["kind"], "unsupported_rename_target");
        assert_eq!(unsupported["path"], "photo.png");

        let other_space = serde_json::to_value(AppError::from(
            svode_core::page::PageError::PathInOtherSpace {
                path: "eng/README.md".into(),
                space_id: "eng".into(),
            },
        ))
        .unwrap();
        assert_eq!(other_space["kind"], "path_in_other_space");
        assert_eq!(other_space["path"], "eng/README.md");
        assert_eq!(other_space["spaceId"], "eng");
        assert_eq!(
            other_space["message"],
            "eng/README.md belongs to Space eng; run the operation in that Space"
        );
        let schema_other_space = serde_json::to_value(AppError::from(
            svode_core::collections::CollectionError::PathInOtherSpace {
                path: "eng/Tasks".into(),
                space_id: "eng".into(),
            },
        ))
        .unwrap();
        assert_eq!(schema_other_space["kind"], "path_in_other_space");
        assert_eq!(schema_other_space["path"], "eng/Tasks");
        assert_eq!(schema_other_space["spaceId"], "eng");
        assert_eq!(
            schema_other_space["message"],
            "eng/Tasks belongs to Space eng; run the operation in that Space"
        );
        for relation_target in [
            AppError::from(
                svode_core::collections::CollectionError::RelationTargetInOtherSpace {
                    path: "eng/Tasks".into(),
                    space_id: "eng".into(),
                },
            ),
            AppError::from(svode_core::page::PageError::RelationTargetInOtherSpace {
                path: "eng/Tasks".into(),
                space_id: "eng".into(),
            }),
        ] {
            let relation_target = serde_json::to_value(relation_target).unwrap();
            assert_eq!(relation_target["kind"], "path_in_other_space");
            assert_eq!(relation_target["path"], "eng/Tasks");
            assert_eq!(relation_target["spaceId"], "eng");
        }

        let parent = serde_json::to_value(AppError::from(
            svode_core::page::PageError::UnsupportedMoveParent {
                path: "data.txt".into(),
            },
        ))
        .unwrap();
        assert_eq!(parent["kind"], "unsupported_move_parent");
        assert_eq!(parent["path"], "data.txt");
    }

    #[test]
    fn agent_adapter_error_serializes_its_code_and_fields() {
        let value = serde_json::to_value(AppError::from(
            svode_agents::adapters::AdapterError::NodeUnsupported {
                version: "v20.19.0".into(),
                required: 22,
            },
        ))
        .unwrap();

        assert_eq!(value["kind"], "agent_adapter");
        assert_eq!(value["code"], "node_unsupported");
        assert_eq!(value["version"], "v20.19.0");
        assert_eq!(value["required"], 22);
        assert_eq!(
            value["message"],
            "Node.js v20.19.0 is older than the required 22"
        );
    }

    #[test]
    fn custom_agent_error_serializes_its_code_and_fields() {
        let value = serde_json::to_value(AppError::from(
            svode_agents::custom::CustomAgentError::InvalidVariable {
                name: "1KEY".into(),
            },
        ))
        .unwrap();

        assert_eq!(value["kind"], "custom_agent");
        assert_eq!(value["code"], "invalid_variable");
        assert_eq!(value["name"], "1KEY");
    }

    #[test]
    fn page_name_conflict_serializes_as_structured_tauri_error() {
        let value = serde_json::to_value(AppError::DocumentNameConflict(
            svode_core::page::naming::DocumentNameConflict {
                parent_path: Some("docs".to_string()),
                conflicts: vec![svode_core::page::naming::DocumentNameConflictEvidence {
                    path: "docs/existing.md".to_string(),
                    title: "Existing".to_string(),
                }],
            },
        ))
        .unwrap();

        assert_eq!(value["kind"], "page_name_conflict");
        assert_eq!(value["conflict"]["parentPath"], "docs");
        assert_eq!(
            value["conflict"]["conflicts"][0]["path"],
            "docs/existing.md"
        );
    }

    #[test]
    fn repository_access_denial_serializes_as_structured_tauri_error() {
        let value = serde_json::to_value(AppError::RepositoryAccessDenied {
            repository_id: "repo-opaque".to_string(),
            status: "unknown".to_string(),
            reason: "mutation_plan_changed".to_string(),
            blockers: Vec::new(),
        })
        .unwrap();

        assert_eq!(value["kind"], "repository_access_denied");
        assert_eq!(value["repositoryId"], "repo-opaque");
        assert_eq!(value["status"], "unknown");
        assert_eq!(value["reason"], "mutation_plan_changed");
        assert_eq!(value["blockers"], serde_json::json!([]));
    }

    #[test]
    fn repository_access_denial_serializes_every_blocker_with_its_location() {
        let blocker = |id: &str, path: &str, status: &str, reason: &str| RepositoryAccessBlocker {
            repository_id: id.to_string(),
            repository_path: path.to_string(),
            status: status.to_string(),
            reason: reason.to_string(),
        };
        let value = serde_json::to_value(AppError::RepositoryAccessDenied {
            repository_id: "repo-b".to_string(),
            status: "read_only".to_string(),
            reason: "none".to_string(),
            blockers: vec![
                blocker("repo-b", "/project/b", "read_only", "none"),
                blocker("repo-c", "/project/c", "unknown", "not_checked"),
            ],
        })
        .unwrap();

        assert_eq!(value["repositoryId"], "repo-b");
        assert_eq!(
            value["blockers"],
            serde_json::json!([
                {
                    "repositoryId": "repo-b",
                    "repositoryPath": "/project/b",
                    "status": "read_only",
                    "reason": "none",
                },
                {
                    "repositoryId": "repo-c",
                    "repositoryPath": "/project/c",
                    "status": "unknown",
                    "reason": "not_checked",
                },
            ])
        );
    }

    #[test]
    fn only_a_located_access_denial_names_its_refusing_repositories() {
        let blocker = RepositoryAccessBlocker {
            repository_id: "repo-b".to_string(),
            repository_path: "/project/b".to_string(),
            status: "read_only".to_string(),
            reason: "none".to_string(),
        };
        let denied = |blockers: Vec<RepositoryAccessBlocker>| AppError::RepositoryAccessDenied {
            repository_id: "repo-b".to_string(),
            status: "read_only".to_string(),
            reason: "none".to_string(),
            blockers,
        };

        assert_eq!(
            denied(vec![blocker.clone()]).access_blockers(),
            Some(&[blocker][..])
        );
        assert_eq!(denied(Vec::new()).access_blockers(), None);
        assert_eq!(AppError::General("x".into()).access_blockers(), None);
    }

    #[test]
    fn push_rejection_keeps_the_core_transport_shape() {
        let core = svode_core::git::GitError::PushRejected {
            reason: svode_core::git::push_rejection::PushRejectionReason::LfsObjectsMissing,
            object_count: Some(2),
            lfs_declaration: Some(
                svode_core::storage::lfs_declaration::LfsDeclarationState::Pending,
            ),
        };
        let expected = serde_json::to_value(&core).unwrap();
        let value = serde_json::to_value(AppError::from(core)).unwrap();

        assert_eq!(value, expected);
        assert_eq!(value["kind"], "git_push_rejected");
        assert_eq!(value["lfsDeclaration"], "pending");
    }

    #[test]
    fn write_access_denial_reaches_the_transport_as_a_push_rejection() {
        let value = serde_json::to_value(AppError::from(svode_core::git::GitError::PushRejected {
            reason: svode_core::git::push_rejection::PushRejectionReason::WriteAccessDenied,
            object_count: None,
            lfs_declaration: None,
        }))
        .unwrap();

        assert_eq!(
            value,
            serde_json::json!({
                "kind": "git_push_rejected",
                "reason": "write_access_denied",
                "objectCount": null,
                "lfsDeclaration": null,
            })
        );
    }

    #[test]
    fn status_timeout_keeps_the_core_transport_shape() {
        let core = svode_core::git::GitError::StatusTimedOut {
            repository: "Research".into(),
            seconds: 30,
        };
        let expected = serde_json::to_value(&core).unwrap();
        let value = serde_json::to_value(AppError::from(core)).unwrap();

        assert_eq!(value, expected);
        assert_eq!(
            value,
            serde_json::json!({
                "kind": "git_status_timed_out",
                "message": "Git did not return the status of Research within 30 seconds",
                "repository": "Research",
                "seconds": 30,
            })
        );
    }

    #[test]
    fn save_and_sync_failures_keep_the_core_transport_shape() {
        use svode_core::git::diagnostics::{GitFailure, GitFailureCause, GitStage};
        let failure = |stage| GitFailure {
            repository: "Research".into(),
            stage,
            cause: Some(GitFailureCause::Hook),
            transfer: None,
        };
        for core in [
            svode_core::git::GitError::SaveFailed {
                failure: failure(GitStage::Commit),
                reason: "command_failed",
                exit_code: Some(1),
                path_count: 1,
                path_sample: Some("note.md".into()),
            },
            svode_core::git::GitError::SyncFailed(failure(GitStage::Push)),
        ] {
            let expected = serde_json::to_value(&core).unwrap();
            let value = serde_json::to_value(AppError::from(core)).unwrap();
            assert_eq!(value, expected);
            assert_eq!(value["repository"], "Research");
            assert_eq!(value["cause"], "hook");
        }
    }

    #[test]
    fn an_unreachable_file_server_keeps_its_cause_in_the_core_transport_shape() {
        use svode_core::git::diagnostics::GitFailure;
        use svode_core::git::diagnostics::GitStage;
        let core = svode_core::git::GitError::SyncFailed(GitFailure::from_output(
            std::path::Path::new("/nonexistent/Research"),
            GitStage::Push,
            "ssh: connect to host 10.255.255.1 port 2222: Operation timed out",
            true,
        ));
        let expected = serde_json::to_value(&core).unwrap();
        let value = serde_json::to_value(AppError::from(core)).unwrap();
        assert_eq!(value, expected);
        assert_eq!(value["kind"], "git_sync_failed");
        assert_eq!(value["stage"], "push");
        assert_eq!(value["cause"], "file_server_unreachable");
    }

    #[test]
    fn a_stalled_transfer_keeps_its_file_in_the_core_transport_shape() {
        use svode_core::git::diagnostics::{GitFailure, GitStage};
        use svode_core::git::transfer::{IDLE_LIMIT, TransferDirection, TransferStall};
        let core = svode_core::git::GitError::SyncFailed(GitFailure::transfer_stalled(
            std::path::Path::new("/nonexistent/Research"),
            GitStage::Push,
            TransferStall {
                direction: TransferDirection::Upload,
                path: Some("media/video.mov".into()),
                size: Some(99_614_720),
                idle_limit: IDLE_LIMIT,
            },
        ));
        let expected = serde_json::to_value(&core).unwrap();
        let value = serde_json::to_value(AppError::from(core)).unwrap();
        assert_eq!(value, expected);
        assert_eq!(value["cause"], "transfer_stalled");
        assert_eq!(
            value["transfer"],
            serde_json::json!({ "direction": "upload", "path": "media/video.mov", "size": 99_614_720 })
        );
    }

    #[test]
    fn markers_refusal_carries_its_reason_and_path() {
        let core = svode_core::git::GitError::ConflictMarkers {
            path: "pages/plan.md".into(),
        };
        let expected = serde_json::to_value(&core).unwrap();
        let value = serde_json::to_value(AppError::from(core)).unwrap();

        assert_eq!(value, expected);
        assert_eq!(
            value,
            serde_json::json!({
                "kind": "git_conflict",
                "message": "Git conflict: Conflict markers remain in pages/plan.md",
                "reason": "markers",
                "path": "pages/plan.md",
            })
        );
    }

    #[test]
    fn pull_block_keeps_the_core_transport_shape() {
        let core = svode_core::git::GitError::PullBlocked {
            repository: "/project/space".into(),
            files: vec![".gitattributes".into(), ".gitignore".into()],
        };
        let expected = serde_json::to_value(&core).unwrap();
        let value = serde_json::to_value(AppError::from(core)).unwrap();

        assert_eq!(value, expected);
        assert_eq!(
            value,
            serde_json::json!({
                "kind": "git_pull_blocked",
                "repository": "/project/space",
                "files": [".gitattributes", ".gitignore"],
            })
        );
    }

    #[test]
    fn lfs_refusal_of_an_import_serializes_its_reason_and_code() {
        use svode_core::page::PageError;
        use svode_core::storage::connection::LfsNotReady;
        use svode_core::storage::s3::SecretFailure;

        let not_connected = serde_json::to_value(AppError::from(PageError::LfsNotReady(
            LfsNotReady::S3NotConnected { detail: None },
        )))
        .unwrap();
        assert_eq!(
            not_connected,
            serde_json::json!({
                "kind": "lfs_not_ready",
                "message": "Git LFS route is not ready: this device is not connected to the S3 storage of the project",
                "code": "S3_NOT_CONNECTED",
                "reason": "s3_not_connected",
            })
        );

        let tooling = serde_json::to_value(AppError::from(PageError::LfsNotReady(
            LfsNotReady::LfsToolingUnavailable {
                detail: "git-lfs is not installed".into(),
            },
        )))
        .unwrap();
        assert_eq!(tooling["reason"], "lfs_tooling_unavailable");
        assert_eq!(tooling["code"], "LFS_TOOLING_UNAVAILABLE");
        assert_eq!(
            tooling["message"],
            "Git LFS route is not ready: git-lfs is not installed"
        );

        let strategy = serde_json::to_value(AppError::from(PageError::LfsNotReady(
            LfsNotReady::StrategyMismatch {
                strategy: "lfs-future".into(),
            },
        )))
        .unwrap();
        assert_eq!(strategy["reason"], "strategy_mismatch");
        assert_eq!(strategy["code"], "STORAGE_STRATEGY_MISMATCH");
        assert_eq!(strategy["strategy"], "lfs-future");

        let secret = serde_json::to_value(AppError::from(PageError::LfsNotReady(
            LfsNotReady::Secret(SecretFailure {
                error: svode_core::variables::Error::Missing,
                name: "S3_KEY".into(),
                file: "/config/secrets.json".into(),
            }),
        )))
        .unwrap();
        assert_eq!(secret["reason"], "secret");
        assert_eq!(secret["code"], "SECRET_NOT_FOUND");
        assert_eq!(secret["secret"], "S3_KEY");
        assert!(!secret.to_string().contains("/config/secrets.json"));

        let offline = serde_json::to_value(AppError::from(PageError::LfsNotReady(
            LfsNotReady::RemoteOffline,
        )))
        .unwrap();
        assert_eq!(offline["reason"], "remote_offline");
        assert_eq!(offline["code"], serde_json::Value::Null);
    }
}
