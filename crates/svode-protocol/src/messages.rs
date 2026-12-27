use crate::{
    AgentHelloContext, Capability, ClientHello, DeviceIdentity, ParticipantProfile, Rejection,
    RequestAddress, ServerHello,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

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
    CreationOutcomeUnknown { key: OperationKey },
    IncompatibleRuntime { update_host: bool },
    RemoteConnectionUnavailable,
    RemoteCapabilityUnavailable { update_host: bool },
    ResponseEncoding { message: String },
}

impl RuntimeError {
    pub fn operation(code: &'static str, evidence: impl Serialize) -> Self {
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

/// A caller can keep the key across reconnects to the same runtime instance.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OperationKey {
    pub instance_id: Uuid,
    pub key: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperationOutcome {
    Unknown,
    Running,
    Completed { value: Value },
    Failed { error: RuntimeError },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SignalNotification {
    Changed {
        address: RequestAddress,
        name: String,
        evidence: Value,
    },
    /// Re-read the scopes held by this connection.
    Refresh,
}

impl SignalNotification {
    /// Reserve room for the signal envelope around a queued event.
    pub fn fits_signal_frame(&self) -> bool {
        serde_json::to_vec(self)
            .is_ok_and(|bytes| bytes.len() <= crate::framing::MAX_PAYLOAD_LEN - 32)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Transfer {
    pub stream_id: u32,
    pub length: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StreamQuery {
    Bytes {
        object: String,
    },
    ByteRange {
        object: String,
        offset: u64,
        length: u64,
    },
    WebResource {
        object: String,
        ticket: String,
    },
    Positioned {
        object: String,
        after: Option<u64>,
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
pub enum ClientMessage {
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
pub enum ServerMessage {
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
pub enum Reply {
    Ok { value: Value },
    Error { error: RuntimeError },
    Body { transfer: Transfer },
    Stream { stream_id: u32, length: Option<u64> },
    Cancelled,
}

pub const MAX_REQUESTS: usize = 32;

/// A successful streamed reply wraps an already encoded value without copying it.
pub const REPLY_OK_PREFIX: &[u8] = br#"{"status":"ok","value":"#;
pub const REPLY_OK_SUFFIX: &[u8] = b"}";
