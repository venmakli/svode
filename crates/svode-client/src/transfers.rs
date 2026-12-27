//! Prepare the control frame or the single body announcement for a request.
//! The adapter provides the source and commits the announcement at enqueue.

use serde_json::{Map, Value};
use svode_protocol::{
    Capability, ClientMessage, OperationKey, RequestAddress, StreamQuery, Transfer,
    framing::{ControlError, Frame, MAX_PAYLOAD_LEN, control_frame, fits_control},
    stream::MAX_JSON_BYTES,
};

#[derive(Debug)]
pub enum PrepareError {
    Control(ControlError),
    Limit,
}

impl From<ControlError> for PrepareError {
    fn from(error: ControlError) -> Self {
        Self::Control(error)
    }
}

pub enum Call {
    Inline(Frame),
    Streamed { offer: Offer, bytes: Vec<u8> },
}

pub enum Offer {
    Parameters {
        address: RequestAddress,
        operation: String,
        key: Option<OperationKey>,
    },
    Upload {
        address: RequestAddress,
        capability: Capability,
        object: String,
    },
}

impl Offer {
    pub fn announce(self, id: u64, transfer: Transfer) -> Result<Frame, ControlError> {
        let message = match self {
            Self::Parameters {
                address,
                operation,
                key,
            } => ClientMessage::StreamedRequest {
                id,
                address,
                operation,
                transfer,
                key,
            },
            Self::Upload {
                address,
                capability,
                object,
            } => ClientMessage::Upload {
                id,
                address,
                capability,
                object,
                transfer,
            },
        };
        control_frame(&message)
    }
}

pub fn prepare_call(
    id: u64,
    address: RequestAddress,
    operation: String,
    params: Map<String, Value>,
    key: Option<OperationKey>,
) -> Result<Call, PrepareError> {
    let bytes = serde_json::to_vec(&params).map_err(ControlError::Json)?;
    if bytes.len() <= MAX_PAYLOAD_LEN {
        let frame = control_frame(&ClientMessage::Request {
            id,
            address: address.clone(),
            operation: operation.clone(),
            params,
            key,
        })?;
        if fits_control(&frame)? {
            return Ok(Call::Inline(frame));
        }
    }
    if bytes.len() > MAX_JSON_BYTES {
        return Err(PrepareError::Limit);
    }
    Ok(Call::Streamed {
        offer: Offer::Parameters {
            address,
            operation,
            key,
        },
        bytes,
    })
}

pub fn open_stream(
    id: u64,
    address: RequestAddress,
    capability: Capability,
    query: StreamQuery,
) -> Result<Frame, ControlError> {
    control_frame(&ClientMessage::OpenStream {
        id,
        address,
        capability,
        query,
    })
}
