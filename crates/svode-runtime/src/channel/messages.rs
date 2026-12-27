use super::events::SignalNotification;
use super::flow::Transfer;
use super::positioned::StreamQuery;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use svode_protocol::{
    AgentHelloContext, ClientHello, DeviceIdentity, ParticipantProfile, Rejection, RequestAddress,
    ServerHello,
};
use uuid::Uuid;

use crate::{Capability, RuntimeError, outcomes::OperationKey};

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

    use svode_protocol::{
        ActiveProjectContext, ClientClass, SUPPORTED_GENERATIONS, ShortTopologyContext,
    };

    #[test]
    fn private_agent_handshake_keeps_the_frozen_target_and_redacts_diagnostics() {
        let secret = Uuid::new_v4().to_string();
        let message = ClientMessage::AgentHello {
            hello: ClientHello {
                client_class: ClientClass::AgentBridge,
                generations: SUPPORTED_GENERATIONS,
                build: "fixture".into(),
            },
            context: AgentHelloContext {
                managed_token: Some(secret.clone()),
                project_path: Some("project".into()),
                caller_cwd: Some("cwd".into()),
                short_topology: Some(ShortTopologyContext {
                    session: true,
                    target: Some(ActiveProjectContext {
                        project_path: "selected".into(),
                        active_space_id: Some("space".into()),
                        active_space_path: "selected/space".into(),
                    }),
                }),
            },
        };
        let encoded = serde_json::to_value(message).unwrap();
        assert_eq!(
            encoded["context"],
            serde_json::json!({
                "managedToken": secret, "projectPath": "project", "callerCwd": "cwd",
                "shortTopology": {"session": true, "target": {
                    "projectPath": "selected", "activeSpaceId": "space", "activeSpacePath": "selected/space"
                }}
            })
        );
        let decoded: ClientMessage = serde_json::from_value(encoded.clone()).unwrap();
        assert!(!format!("{decoded:?}").contains(&secret));
        assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
    }
}
