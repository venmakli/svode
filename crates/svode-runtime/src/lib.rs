//! Transport-independent user interface operations for the Svode runtime.

mod actor_observation;
#[cfg(test)]
mod actor_observation_tests;
pub mod actors;
pub mod agent_context;
pub mod agent_sessions;
pub mod app_manifest;
pub mod app_process;
pub mod apps;
pub mod attachment_import;
pub mod attachments;
pub mod channel;
pub mod collections;
pub mod content_source;
pub mod device_agents;
pub mod error;
pub mod framing;
pub mod git;
pub mod identity;
pub mod index;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub mod installed_source;
pub mod lifecycle;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod local;
mod locked_file;
pub mod mcp;
pub mod navigation;
pub mod navigation_expansion;
mod outcomes;
pub mod pages;
pub mod personal_view;
pub mod project_catalogue;
pub mod project_details;
pub mod project_open;
pub mod project_provisioning;
pub mod project_removal;
pub mod project_runtime;
pub mod project_sessions;
pub mod projects;
mod registry;
pub mod routine_execution;
pub mod routines;
pub mod session_attachments;
pub mod signals;
pub mod spaces;
pub mod ssh_bridge;
pub mod storage;
pub mod stream;
pub mod subscriptions;
pub mod terminal;
pub mod variables;
pub mod watcher;

use std::future::Future;

use git::access as repository_access;
use registry::register_operations;
pub use registry::{ChannelCallContext, ChannelCapability, ChannelRegistry};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use svode_core::runtime::identity::CallerIdentity;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Projection {
    Interface,
    Agent,
}

/// The accepting host, not request parameters, establishes the author source.
/// Local Desktop and local service calls retain Git config precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthorSource {
    GitConfig,
    ParticipantProfile,
}

/// Created by the accepting host from the caller it authenticated.
pub struct Connection {
    projection: Projection,
    identity: CallerIdentity,
    author_source: AuthorSource,
    device_name: Option<String>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    local_interface: Option<std::sync::Arc<LocalInterfaceAcceptance>>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct LocalInterfaceAcceptance {
    host: std::sync::Weak<identity::RuntimeHost>,
    stream: std::sync::Weak<()>,
    generation: Option<u64>,
    publisher_bound: std::sync::atomic::AtomicBool,
}

impl Connection {
    /// Called by a placement after establishing its peer's identity and projection.
    pub fn authenticated(projection: Projection, identity: CallerIdentity) -> Self {
        Self {
            projection,
            identity,
            author_source: AuthorSource::GitConfig,
            device_name: None,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            local_interface: None,
        }
    }

    pub(crate) fn authenticated_owner_device(
        projection: Projection,
        identity: CallerIdentity,
    ) -> Self {
        Self {
            projection,
            identity,
            author_source: AuthorSource::ParticipantProfile,
            device_name: None,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            local_interface: None,
        }
    }

    /// Only the accepting native listener can bind the local Interface
    /// caller to its actual stream and host. Ordinary in-process callers
    /// and OwnerHello registrations carry no such acceptance.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn accepted_local_interface(
        host: &std::sync::Arc<identity::RuntimeHost>,
        stream: &std::sync::Arc<()>,
    ) -> Self {
        let mut connection = host.embedded_connection();
        connection.local_interface = Some(std::sync::Arc::new(LocalInterfaceAcceptance {
            host: std::sync::Arc::downgrade(host),
            stream: std::sync::Arc::downgrade(stream),
            generation: host.next_local_interface_generation(),
            publisher_bound: std::sync::atomic::AtomicBool::new(false),
        }));
        connection
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn is_current_local_interface(
        &self,
        host: &std::sync::Arc<identity::RuntimeHost>,
    ) -> bool {
        self.projection == Projection::Interface
            && self.identity == host.identity().owner()
            && self.local_interface.as_ref().is_some_and(|accepted| {
                accepted
                    .host
                    .upgrade()
                    .is_some_and(|actual| std::sync::Arc::ptr_eq(host, &actual))
                    && accepted.stream.upgrade().is_some()
            })
    }

    /// One publisher can be bound to this actual accepted stream, not a
    /// delayed channel Hello or a caller-supplied identity.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn take_local_active_publisher(
        &self,
        host: &std::sync::Arc<identity::RuntimeHost>,
    ) -> Option<(u64, std::sync::Weak<()>)> {
        use std::sync::atomic::Ordering;
        if !self.is_current_local_interface(host) {
            return None;
        }
        let accepted = self.local_interface.as_ref()?;
        let generation = accepted.generation?;
        accepted
            .publisher_bound
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .ok()?;
        Some((generation, accepted.stream.clone()))
    }

    /// An invocation owns the exact accepting connection information without
    /// extending the native stream's lifetime or minting a second publisher.
    pub(crate) fn for_invocation(&self) -> Self {
        Self {
            projection: self.projection,
            identity: self.identity,
            author_source: self.author_source,
            device_name: self.device_name.clone(),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            local_interface: self.local_interface.clone(),
        }
    }

    pub(crate) fn with_device_name(mut self, name: Option<String>) -> Self {
        self.device_name = name;
        self
    }

    pub fn device_name(&self) -> Option<&str> {
        self.device_name.as_deref()
    }

    pub fn author_source(&self) -> AuthorSource {
        self.author_source
    }

    pub fn projection(&self) -> Projection {
        self.projection
    }

    pub fn identity(&self) -> CallerIdentity {
        self.identity
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Pages,
    Collections,
    Index,
    AgentSessions,
    AgentDelegation,
    /// Per-client activation, separate from read-only delegation streams.
    AgentDelegationActivation,
    Terminals,
    AppProcess,
    AppManifest,
    Attachments,
    ContentSource,
    AttachmentImport,
    SessionAttachments,
    DeviceAgents,
    LocalAgentSignIn,
    AgentContext,
    Actors,
    Routines,
    /// A Desktop client may opt in to keyed restart confirmation.
    RoutineRestartConfirmation,
    RoutineDefinitions,
    Projects,
    Spaces,
    ProjectDetails,
    LocalProjectOpen,
    ProjectCatalogue,
    LocalAutomationHold,
    LocalMcpActiveContext,
    ProjectSelection,
    ProjectRemoval,
    ProjectProvisioning,
    OwnerIdentity,
    Lifecycle,
    Git,
    RepositoryAccess,
    Storage,
    Variables,
    Navigation,
    NavigationExpansion,
    PersonalViewQuery,
    Mcp,
    /// The Agent projection's served catalog, not Interface MCP settings.
    AgentTools,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Space,
    Project,
    Host,
    /// One operation with a host-global or project-scoped owner.
    HostOrProject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Read,
    Change,
    Create,
    Subscription,
}

/// Embedded addresses are the local handles already issued to the Desktop
/// platform layer. The host resolves them against its served projects.
pub enum Address<'a> {
    Space {
        space: &'a str,
        project: Option<&'a str>,
    },
    Project(&'a str),
    SpaceConfig {
        space: &'a str,
        project: Option<&'a str>,
    },
    Host,
    SpaceSet(&'a [String]),
    ReleaseSpace(Option<&'a str>),
    AgentWorkdir(&'a std::path::Path),
    DocumentPair {
        source: &'a str,
        target: &'a str,
    },
}

pub use registry::OperationRouting;

pub trait AddressResolver {
    fn admit(
        &self,
        address: Address<'_>,
    ) -> impl Future<Output = Result<(), error::AppError>> + Send;

    /// Most operations require the ordinary served address. A placement may
    /// explicitly admit registered metadata without opening project stores.
    fn admit_operation(
        &self,
        _operation: &str,
        address: Address<'_>,
    ) -> impl Future<Output = Result<(), error::AppError>> + Send {
        self.admit(address)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "class", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuntimeError {
    Operation { code: String, evidence: Value },
    InvalidParameters { message: String },
    ProjectionDenied,
    CapabilityUnavailable,
    AddressDenied,
    ControlMessageTooLarge,
    TransportBusy,
    RuntimeUnavailable,
    RuntimeRestarted,
    OperationKeyRequired,
    OperationKeyMismatch,
    OperationInstanceChanged,
    OperationOutcomeUnknown,
    CreationOutcomeUnknown { key: channel::OperationKey },
    IncompatibleRuntime { update_host: bool },
    RemoteConnectionUnavailable,
    RemoteCapabilityUnavailable { update_host: bool },
    ResponseEncoding { message: String },
}

impl RuntimeError {
    pub(crate) fn operation(code: &'static str, evidence: impl Serialize) -> Self {
        match serde_json::to_value(evidence) {
            Ok(evidence) => Self::Operation {
                code: code.into(),
                evidence,
            },
            Err(error) => Self::ResponseEncoding {
                message: error.to_string(),
            },
        }
    }
}

impl From<error::AppError> for RuntimeError {
    fn from(error: error::AppError) -> Self {
        match error {
            error::AppError::RuntimeCapabilityUnavailable => Self::CapabilityUnavailable,
            error::AppError::SpaceCreationUnconfirmed => Self::OperationOutcomeUnknown,
            other => Self::operation(other.kind(), other),
        }
    }
}

/// Values from the transport enter through the same registry on every host.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Call {
        operation: String,
        params: Value,
    },
    ConnectSignals,
    SetSignalInterest {
        scope: signals::SignalScope,
        enabled: bool,
    },
}

register_operations! {
    pages: [PageOperations, StructureOperations, LinkOperations, WatchOperations],
    collections: [CollectionOperations, SchemaOperations],
    index: [IndexOperations],
    agent_sessions: [AgentRuntimeOperations, AgentSessionsOperations],
    terminal: [TerminalOperations],
    routines: [RoutineOperations],
    routine_execution: [RoutineExecutionOperations],
    project_details: [ProjectDetailsOperations],
    projects: [ProjectOperations],
    project_removal: [ProjectRemovalOperations],
    project_provisioning: [ProjectProvisioningOperations],
    spaces: [SpaceOperations],
    git: [GitTransferOperations, GitOperations, GitWorkingTreeOperations, GitInspectionStatsOperations, GitIdentityOperations],
    repository_access: [RepositoryAccessOperations],
    app_process: [AppProcessOperations],
    app_manifest: [AppManifestOperations],
    attachments: [AttachmentOperations],
    attachment_import: [AttachmentImportOperations],
    session_attachments: [SessionAttachmentOperations],
    content_source: [ContentSourceOperations],
    device_agents: [DeviceAgentOperations, DeviceAgentIdentityOperations],
    agent_context: [AgentContextOperations],
    actors: [ActorOperations, ActorCandidateOperations, AgentActorOperations],
    storage: [StorageOperations, S3BindingOperations, LfsOperations, LfsPolicyOperations],
    variables: [VariableOperations],
    navigation: [NavigationOperations],
    navigation_expansion: [NavigationExpansionOperations],
    personal_view: [PersonalViewOperations],
    mcp: [McpOperations],
}
