use crate::collections::CollectionError;
use crate::content_tree::ContentTreeError;
use crate::git::GitError;
use crate::index::IndexError;
use crate::index::update::IndexUpdateError;
use crate::page::PageSourceError;
use crate::page::frontmatter::FrontmatterError;
use crate::page::naming::DocumentNameConflict;
use crate::storage::routes::ManagedRouteError;

/// Failure of a Page mutation. Variants and messages mirror the Desktop error
/// categories so rollback causes and applied warnings keep their wording.
#[derive(Debug, thiserror::Error)]
pub enum PageError {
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
    #[error("Space not found: {0}")]
    SpaceNotFound(String),
    #[error("Path not accessible: {0}")]
    PathNotAccessible(String),
    #[error("Index error: {0}")]
    Index(String),
    #[error("Database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("Storage: {0}")]
    Storage(String),
    #[error("Attachment import cancelled before publication")]
    ImportCancelled,
    /// A Git LFS route of a managed import is not ready on this device.
    #[error("Storage: {}", .0.import_message())]
    LfsNotReady(crate::storage::connection::LfsNotReady),
    #[error("Page name is already used in this container")]
    DocumentNameConflict(DocumentNameConflict),
    #[error("Page write recovery failed after {cause}; unrestored paths: {paths:?}")]
    Recovery { cause: String, paths: Vec<String> },
    #[error("IO error: invalid UTF-8: {0}")]
    InvalidEncoding(String),
    #[error("Source is busy: another Svode operation is writing {path}; retry later")]
    SourceBusy { path: String },
    #[error("Source changed after it was read: {path}; read it again and reapply the change")]
    SourceStale { path: String },
    #[error("{path} is a {kind}: rename it by changing its title")]
    TitleRenameRequired { path: String, kind: TitledContent },
    #[error("{path} cannot be renamed by path: only a folder without a title can")]
    UnsupportedRenameTarget { path: String },
    #[error(
        "{path} cannot be a move parent: use a folder, a folder Page or its README.md, a leaf Page, or an empty path for the Space root"
    )]
    UnsupportedMoveParent { path: String },
    #[error("{path} belongs to Space {space_id}; run the operation in that Space")]
    PathInOtherSpace { path: String, space_id: String },
    #[error(
        "relation target {path} belongs to Space {space_id}; set relation_scope of that Space for the relation"
    )]
    RelationTargetInOtherSpace { path: String, space_id: String },
    #[error("{0}")]
    General(String),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Actor(#[from] crate::actors::ActorError),
    #[error(transparent)]
    AgentContext(#[from] crate::agent_context::AgentContextError),
    #[error(transparent)]
    Routine(#[from] crate::routines::RoutineStoreError),
    #[error(transparent)]
    Observation(#[from] crate::routines::observation::ObservationError),
}

/// Content whose name follows its title, so it is renamed by a title change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitledContent {
    Page,
    CollectionItem,
    Collection,
}

impl std::fmt::Display for TitledContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Page => "Page",
            Self::CollectionItem => "Collection item",
            Self::Collection => "Collection",
        })
    }
}

/// A Page error never locates the repositories of an access denial; hosts
/// authorize with their own error.
impl crate::git::access::RepositoryAccessRefusal for PageError {
    fn access_blockers(&self) -> Option<&[crate::git::access::RepositoryAccessBlocker]> {
        None
    }
}

impl From<CollectionError> for PageError {
    fn from(error: CollectionError) -> Self {
        match error {
            CollectionError::Io(error) => Self::Io(error),
            CollectionError::Schema(message) => Self::General(format!("schema error: {message}")),
            CollectionError::NewerVersion(message) => Self::General(message),
            CollectionError::Index(message) => Self::Index(message),
            CollectionError::Sqlx(error) => Self::Db(error),
            CollectionError::FrontmatterParse(message) => Self::FrontmatterParse(message),
            CollectionError::FileNotFound(path) => Self::FileNotFound(path),
            CollectionError::SerdeJson(error) => Self::Serde(error),
            CollectionError::General(message) => Self::General(message),
            CollectionError::Git(error) => Self::Git(error),
            CollectionError::Actor(error) => Self::Actor(error),
            CollectionError::PageSource(error) => error.into(),
            CollectionError::DocumentNameConflict(conflict) => Self::DocumentNameConflict(conflict),
            CollectionError::Recovery { cause, paths } => Self::Recovery { cause, paths },
            CollectionError::PathInOtherSpace { path, space_id } => {
                Self::PathInOtherSpace { path, space_id }
            }
            CollectionError::RelationTargetInOtherSpace { path, space_id } => {
                Self::RelationTargetInOtherSpace { path, space_id }
            }
        }
    }
}

impl From<PageSourceError> for PageError {
    fn from(error: PageSourceError) -> Self {
        match error {
            PageSourceError::Missing(path) => Self::FileNotFound(path),
            PageSourceError::SpaceNotFound(id) => Self::SpaceNotFound(id),
            PageSourceError::InvalidConfig(error) => Self::Serde(error),
            PageSourceError::InvalidPath(path)
            | PageSourceError::Forbidden(path)
            | PageSourceError::InvalidOwner(path) => Self::PathNotAccessible(path),
            PageSourceError::InvalidEncoding(path) => Self::InvalidEncoding(path),
            PageSourceError::Access(path) => Self::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                path,
            )),
            PageSourceError::Io(error) => Self::Io(error),
        }
    }
}

impl From<IndexError> for PageError {
    fn from(error: IndexError) -> Self {
        match error {
            IndexError::Io(error) => Self::Io(error),
            IndexError::Sqlx(error) => Self::Db(error),
            IndexError::Git(error) => Self::Git(error),
            IndexError::AgentContext(error) => Self::AgentContext(error),
            IndexError::SpaceNotFound(id) => Self::SpaceNotFound(id),
            IndexError::Index(message) => Self::Index(message),
        }
    }
}

impl From<IndexUpdateError> for PageError {
    fn from(error: IndexUpdateError) -> Self {
        match error {
            IndexUpdateError::Sqlx(error) => Self::Db(error),
            IndexUpdateError::Index(error) => error.into(),
            IndexUpdateError::Routine(error) => Self::Routine(error),
            IndexUpdateError::Observation(error) => Self::Observation(error),
        }
    }
}

impl From<ContentTreeError> for PageError {
    fn from(error: ContentTreeError) -> Self {
        match error {
            ContentTreeError::Io(error) => Self::Io(error),
            ContentTreeError::Serde(error) => Self::Serde(error),
            ContentTreeError::FileNotFound(path) => Self::FileNotFound(path),
            ContentTreeError::PathNotAccessible(path) => Self::PathNotAccessible(path),
            ContentTreeError::Source(error) => error.into(),
            ContentTreeError::Invalid(message) => Self::General(message),
            error @ ContentTreeError::UnreadableOrder(_) => Self::General(error.to_string()),
        }
    }
}

impl From<FrontmatterError> for PageError {
    fn from(error: FrontmatterError) -> Self {
        match error {
            FrontmatterError::Parse(message) => Self::FrontmatterParse(message),
            FrontmatterError::InvalidField(_) => Self::General(error.to_string()),
        }
    }
}

impl From<ManagedRouteError> for PageError {
    fn from(error: ManagedRouteError) -> Self {
        match error {
            ManagedRouteError::Io(error) => Self::Io(error),
            ManagedRouteError::Malformed(message) => Self::Storage(message),
        }
    }
}

impl From<crate::storage::config::StorageConfigError> for PageError {
    fn from(error: crate::storage::config::StorageConfigError) -> Self {
        use crate::storage::config::StorageConfigError;
        match error {
            StorageConfigError::Missing(path) => Self::FileNotFound(path),
            StorageConfigError::Io(error) => Self::Io(error),
            StorageConfigError::Serde(error) => Self::Serde(error),
        }
    }
}

impl From<crate::storage::scope::AssetsScopeError> for PageError {
    fn from(error: crate::storage::scope::AssetsScopeError) -> Self {
        use crate::storage::scope::AssetsScopeError;
        match error {
            AssetsScopeError::Config(error) => error.into(),
            AssetsScopeError::Index(error) => error.into(),
        }
    }
}

impl From<crate::storage::policy::StoragePolicyError> for PageError {
    fn from(error: crate::storage::policy::StoragePolicyError) -> Self {
        use crate::storage::policy::StoragePolicyError;
        match error {
            StoragePolicyError::Io(error) => Self::Io(error),
            StoragePolicyError::Storage(message) => Self::Storage(message),
            StoragePolicyError::Git(error) => Self::Git(error),
        }
    }
}
