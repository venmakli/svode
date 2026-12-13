use super::events::SignalNotification;
use super::flow::Transfer;
use super::positioned::StreamQuery;
use serde::{Deserialize, Deserializer, Serialize, de::value::StringDeserializer};
use serde_json::{Map, Value};
use svode_core::runtime::identity::{
    CallerIdentity, DeviceIdentity, MachineIdentity, ParticipantProfile,
};
use uuid::Uuid;

use crate::{
    Capability, Projection, RuntimeError, identity::ProjectAddress, outcomes::OperationKey,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Generations {
    pub min: u16,
    pub max: u16,
}

impl Generations {
    pub(crate) fn includes(self, generation: u16) -> bool {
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
    pub target: Option<crate::mcp::context::ActiveProjectContext>,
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

/// The exact catalogue and addresses issued by the accepting Agent owner.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTool {
    pub definition: Value,
    pub address: RequestAddress,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ClientMessage {
    Hello(ClientHello),
    AgentHello {
        hello: ClientHello,
        context: AgentHelloContext,
    },
    OwnerHello {
        hello: ClientHello,
        device: DeviceIdentity,
        #[serde(
            rename = "expectedMachineId",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        expected_machine_id: Option<Uuid>,
    },
    Request {
        id: u64,
        address: RequestAddress,
        operation: String,
        params: Map<String, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<OperationKey>,
    },
    StreamedRequest {
        id: u64,
        address: RequestAddress,
        operation: String,
        transfer: Transfer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<OperationKey>,
    },
    /// A purpose-scoped raw byte stream. Metadata/authorization is issued
    /// by the registered capability before a sender receives any credit.
    Upload {
        id: u64,
        address: RequestAddress,
        capability: Capability,
        object: String,
        transfer: Transfer,
    },
    AgentCatalogue {
        id: u64,
    },
    OperationOutcome {
        id: u64,
        address: RequestAddress,
        operation: String,
        key: OperationKey,
    },
    Interest {
        id: u64,
        address: RequestAddress,
        capability: Capability,
        enabled: bool,
    },
    OpenStream {
        id: u64,
        address: RequestAddress,
        capability: Capability,
        query: StreamQuery,
    },
    Cancel {
        id: u64,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ServerMessage {
    Welcome(ServerHello),
    OwnerWelcome {
        hello: ServerHello,
        profile: Option<ParticipantProfile>,
    },
    Rejected {
        error: Rejection,
    },
    Reply {
        id: u64,
        instance_id: Uuid,
        outcome: Reply,
    },
    Signal {
        event: SignalNotification,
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

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Reply {
    Ok { value: Value },
    Error { error: RuntimeError },
    Body { transfer: Transfer },
    Stream { stream_id: u32, length: Option<u64> },
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_welcome_keeps_known_capabilities_and_skips_unknown_names() {
        let id = Uuid::new_v4();
        let hello: ServerHello = serde_json::from_value(serde_json::json!({
            "generation": 1,
            "machine": { "id": id, "name": "fixture" },
            "instanceId": id,
            "build": "test",
            "capabilities": ["pages", "future_capability", "project_catalogue"],
            "projection": "interface",
            "caller": {"participantId": id, "deviceId": id}
        }))
        .unwrap();
        assert_eq!(
            hello.capabilities,
            [Capability::Pages, Capability::ProjectCatalogue]
        );
    }
}
