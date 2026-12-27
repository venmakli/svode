//! Transport-independent state of a single Svode channel.

pub mod active;
pub mod agent_sessions;
pub mod apps;
pub mod attachments;
pub mod content;
pub mod flow;
pub mod git;
pub mod host;
pub mod interests;
pub mod management;
pub mod navigation;
pub mod outcomes;
pub mod positioned;
pub mod project;
pub mod recovery;
pub mod repair;
pub mod requests;
pub mod session;
pub mod settings;
pub mod signals;
pub mod targets;
pub mod terminal;
pub mod transfers;

use svode_protocol::{
    AgentHelloContext, Capability, ClientHello, ClientMessage, DeviceIdentity, GENERATION,
    Generations, ParticipantProfile, Projection, Rejection, ServerHello, ServerMessage,
    framing::{
        ControlError, Decode, Frame, FrameError, control_frame, decode_control, decode_frame,
        encode_frame,
    },
};
use uuid::Uuid;

/// The endpoint determines the expected projection, independently of the
/// client class in the greeting. Only a protected Agent endpoint takes context.
pub enum Endpoint {
    Interface,
    Agent(Option<AgentHelloContext>),
    Owner {
        device: DeviceIdentity,
        expected_machine_id: Option<Uuid>,
    },
}

enum Expected {
    Welcome(Projection),
    Owner {
        device_id: Uuid,
        machine_id: Option<Uuid>,
    },
}

#[derive(Debug)]
pub enum HandshakeError {
    Frame(FrameError),
    InvalidMessage,
    WrongProjection,
    Rejected(Rejection),
    Closed,
    Truncated,
}

impl From<ControlError> for HandshakeError {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::InvalidMessage => Self::InvalidMessage,
            ControlError::Json(error) => Self::Frame(FrameError::Json(error)),
        }
    }
}

/// A successful transition consumes the handshake. No credential or outgoing
/// frame is retained by the driver while it waits for the server.
pub struct Handshake {
    generations: Generations,
    expected: Expected,
    input: Vec<u8>,
    needed: usize,
}

pub enum Progress {
    Waiting(Handshake),
    Connected {
        hello: ServerHello,
        profile: Option<ParticipantProfile>,
    },
}

impl Handshake {
    /// Called once when the transport opens. Write the returned bytes exactly once.
    pub fn open(hello: ClientHello, endpoint: Endpoint) -> Result<(Self, Vec<u8>), HandshakeError> {
        let generations = hello.generations;
        let (expected, message) = match endpoint {
            Endpoint::Interface => (
                Expected::Welcome(Projection::Interface),
                ClientMessage::Hello(hello),
            ),
            Endpoint::Agent(context) => (
                Expected::Welcome(Projection::Agent),
                match context {
                    None => ClientMessage::Hello(hello),
                    Some(context) => ClientMessage::AgentHello { hello, context },
                },
            ),
            Endpoint::Owner {
                device,
                expected_machine_id,
            } => (
                Expected::Owner {
                    device_id: device.id,
                    machine_id: expected_machine_id,
                },
                ClientMessage::OwnerHello {
                    hello,
                    device,
                    expected_machine_id,
                },
            ),
        };
        let bytes = encode_frame(&control_frame(&message)?).map_err(HandshakeError::Frame)?;
        let Decode::Incomplete { needed } = decode_frame(&[]).map_err(HandshakeError::Frame)?
        else {
            unreachable!("an empty input cannot contain a frame");
        };
        Ok((
            Self {
                generations,
                expected,
                input: Vec::new(),
                needed,
            },
            bytes,
        ))
    }

    /// The native adapter can limit reads to leave subsequent frames on the socket.
    pub fn read_limit(&self) -> usize {
        self.needed - self.input.len()
    }

    pub fn closed(self) -> HandshakeError {
        if self.input.is_empty() {
            HandshakeError::Closed
        } else {
            HandshakeError::Truncated
        }
    }

    /// Consume only the greeting. The caller retains any coalesced data after it.
    pub fn receive(mut self, bytes: &mut &[u8]) -> Result<Progress, HandshakeError> {
        loop {
            let count = self.read_limit().min(bytes.len());
            self.input.extend_from_slice(&bytes[..count]);
            *bytes = &bytes[count..];
            if self.read_limit() != 0 {
                return Ok(Progress::Waiting(self));
            }
            match decode_frame(&self.input).map_err(HandshakeError::Frame)? {
                Decode::Incomplete { needed } => self.needed = needed,
                Decode::Complete {
                    value: Frame::Json(object),
                    ..
                } => return self.accept(decode_control(object)?),
                Decode::Complete { .. } => return Err(HandshakeError::InvalidMessage),
            }
        }
    }

    fn accept(self, message: ServerMessage) -> Result<Progress, HandshakeError> {
        use HandshakeError::{InvalidMessage, Rejected, WrongProjection};
        let (hello, profile, projection) = match (&self.expected, message) {
            (Expected::Welcome(projection), ServerMessage::Welcome(hello)) => {
                (hello, None, *projection)
            }
            (Expected::Owner { .. }, ServerMessage::OwnerWelcome { hello, profile }) => {
                (hello, profile, Projection::Interface)
            }
            // Generation 1 servers without owner identity must never be retried
            // with a plain greeting under the host's local device.
            (
                Expected::Owner { .. },
                ServerMessage::Rejected {
                    error: Rejection::InvalidMessage,
                },
            ) => return Err(Rejected(Rejection::OwnerIdentityUnavailable)),
            (_, ServerMessage::Rejected { error }) => return Err(Rejected(error)),
            _ => return Err(InvalidMessage),
        };
        if hello.generation != GENERATION || !self.generations.includes(hello.generation) {
            return Err(InvalidMessage);
        }
        if hello.projection != projection {
            return Err(match self.expected {
                Expected::Owner { .. } => InvalidMessage,
                Expected::Welcome(_) => WrongProjection,
            });
        }
        if let Expected::Owner {
            device_id,
            machine_id,
        } = self.expected
        {
            if hello.caller.device_id != device_id
                || !hello.capabilities.contains(&Capability::OwnerIdentity)
            {
                return Err(InvalidMessage);
            }
            if let Some(expected) = machine_id
                && expected != hello.machine.id
            {
                return Err(Rejected(Rejection::MachineChanged {
                    expected,
                    actual: hello.machine.id,
                }));
            }
        }
        Ok(Progress::Connected { hello, profile })
    }
}
