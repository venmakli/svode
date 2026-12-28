//! Transport-independent contract shared by Svode clients and servers.

pub mod framing;
mod messages;
pub mod range;
pub mod routing;
pub mod stream;
pub use messages::{
    AgentTool, ClientMessage, MAX_REQUESTS, OperationKey, OperationOutcome, REPLY_OK_PREFIX,
    REPLY_OK_SUFFIX, Reply, RuntimeError, ServerMessage, SignalNotification, StreamQuery, Transfer,
};

use serde::{Deserialize, Deserializer, Serialize, de::value::StringDeserializer};
use uuid::Uuid;

pub const GENERATION: u16 = 1;
pub const SUPPORTED_GENERATIONS: Generations = Generations {
    min: GENERATION,
    max: GENERATION,
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Projection {
    Interface,
    Agent,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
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
    /// Optional snapshot read on an admitted Git connection.
    GitAutoVersion,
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

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectAddress {
    pub machine_id: Uuid,
    pub project_id: String,
}

/// Addressed target candidate only. It is not a physical claim or caller
/// authorization; the accepting host must establish those independently.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveProjectContext {
    pub project_path: String,
    pub active_space_id: Option<String>,
    pub active_space_path: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MachineIdentity {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CallerIdentity {
    pub participant_id: Uuid,
    pub device_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceIdentity {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ParticipantProfile {
    pub name: String,
    pub email: String,
}

/// Revision belongs to the persisted participant profile, not to a device or
/// runtime instance. A nil revision describes a pre-revision confirmed profile.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProfileSnapshot {
    pub participant_id: Uuid,
    pub profile: Option<ParticipantProfile>,
    pub revision: Uuid,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProfileMutation {
    Saved { canonical: ProfileSnapshot },
    Conflict { canonical: ProfileSnapshot },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Generations {
    pub min: u16,
    pub max: u16,
}

impl Generations {
    pub fn includes(self, generation: u16) -> bool {
        (self.min..=self.max).contains(&generation)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientClass {
    Desktop,
    Web,
    AgentBridge,
    Cli,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientHello {
    pub generations: Generations,
    pub client_class: ClientClass,
    pub build: String,
}

/// Frozen launch inputs of an OS-local Agent client. The token is
/// intentionally omitted from diagnostics; only the private R2 handshake
/// can carry it, never an ordinary tool argument.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentHelloContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_topology: Option<ShortTopologyContext>,
}

/// The short CLI or headless MCP topology route has already selected
/// its target. In particular, an unbound session must stay unbound here.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShortTopologyContext {
    pub session: bool,
    pub target: Option<ActiveProjectContext>,
}

impl std::fmt::Debug for AgentHelloContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHelloContext")
            .field(
                "managed",
                &self
                    .managed_token
                    .as_ref()
                    .is_some_and(|token| !token.is_empty()),
            )
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServerHello {
    pub generation: u16,
    pub machine: MachineIdentity,
    pub instance_id: Uuid,
    pub build: String,
    #[serde(deserialize_with = "known_capabilities")]
    pub capabilities: Vec<Capability>,
    pub projection: Projection,
    pub caller: CallerIdentity,
}

fn known_capabilities<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Capability>, D::Error> {
    let names = Vec::<String>::deserialize(deserializer)?;
    Ok(names
        .into_iter()
        .filter_map(|name| Capability::deserialize(StringDeserializer::<D::Error>::new(name)).ok())
        .collect())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "scope",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum RequestAddress {
    Host,
    Project {
        project: ProjectAddress,
    },
    Space {
        project: ProjectAddress,
        space_id: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case", deny_unknown_fields)]
pub enum Rejection {
    HandshakeRequired,
    InvalidMessage,
    InvalidGenerations,
    IncompatibleGenerations {
        client: Generations,
        runtime: Generations,
    },
    OwnerIdentityUnavailable,
    InvalidOwnerDevice,
    MachineChanged {
        expected: Uuid,
        actual: Uuid,
    },
}
