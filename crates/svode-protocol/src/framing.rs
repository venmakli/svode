//! Generation 1 framing. A decoder examines only the first item in its input.

use serde_json::{Map, Value};

const JSON: u8 = b'J';
const BINARY: u8 = b'B';
const HEADER_LEN: usize = 5;
const BINARY_METADATA_LEN: usize = 12;
pub const MAX_PAYLOAD_LEN: usize = 16 * 1024;
const MAX_FRAME_LEN: usize = 1 + BINARY_METADATA_LEN + MAX_PAYLOAD_LEN;

#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    Json(Map<String, Value>),
    Binary {
        stream_id: u32,
        offset: u64,
        payload: Vec<u8>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decode<T> {
    /// Total bytes needed for the next validation step, including the prefix.
    Incomplete {
        needed: usize,
    },
    Complete {
        value: T,
        consumed: usize,
    },
}

#[derive(Debug)]
pub enum FrameError {
    InvalidLength(usize),
    UnknownKind(u8),
    Json(serde_json::Error),
    JsonTooLarge,
}

pub fn decode_frame(bytes: &[u8]) -> Result<Decode<Frame>, FrameError> {
    let Some(prefix) = bytes.first_chunk::<4>() else {
        return Ok(Decode::Incomplete { needed: 4 });
    };
    let length = u32::from_be_bytes(*prefix) as usize;
    if !(1..=MAX_FRAME_LEN).contains(&length) {
        return Err(FrameError::InvalidLength(length));
    }
    let Some(&kind) = bytes.get(4) else {
        return Ok(Decode::Incomplete { needed: HEADER_LEN });
    };
    match kind {
        JSON if length > 1 && length <= MAX_PAYLOAD_LEN + 1 => {}
        BINARY if length > 1 + BINARY_METADATA_LEN => {}
        JSON | BINARY => return Err(FrameError::InvalidLength(length)),
        _ => return Err(FrameError::UnknownKind(kind)),
    }
    let consumed = 4 + length;
    let Some(body) = bytes.get(HEADER_LEN..consumed) else {
        return Ok(Decode::Incomplete { needed: consumed });
    };
    let value = if kind == JSON {
        Frame::Json(serde_json::from_slice(body).map_err(FrameError::Json)?)
    } else {
        Frame::Binary {
            stream_id: u32::from_be_bytes(body[..4].try_into().unwrap()),
            offset: u64::from_be_bytes(body[4..BINARY_METADATA_LEN].try_into().unwrap()),
            payload: body[BINARY_METADATA_LEN..].to_vec(),
        }
    };
    Ok(Decode::Complete { value, consumed })
}

pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, FrameError> {
    let (kind, mut bytes) = match frame {
        Frame::Json(object) => {
            let mut bytes = vec![0; HEADER_LEN + MAX_PAYLOAD_LEN];
            let mut output = &mut bytes[HEADER_LEN..];
            if let Err(error) = serde_json::to_writer(&mut output, object) {
                if error.io_error_kind() == Some(std::io::ErrorKind::WriteZero) {
                    return Err(FrameError::JsonTooLarge);
                }
                return Err(FrameError::Json(error));
            }
            let size = HEADER_LEN + MAX_PAYLOAD_LEN - output.len();
            bytes.truncate(size);
            (JSON, bytes)
        }
        Frame::Binary {
            stream_id,
            offset,
            payload,
        } => {
            let length = 1 + BINARY_METADATA_LEN + payload.len();
            if !(1..=MAX_PAYLOAD_LEN).contains(&payload.len()) {
                return Err(FrameError::InvalidLength(length));
            }
            let mut bytes = Vec::with_capacity(4 + length);
            bytes.resize(HEADER_LEN, 0);
            bytes.extend_from_slice(&stream_id.to_be_bytes());
            bytes.extend_from_slice(&offset.to_be_bytes());
            bytes.extend_from_slice(payload);
            (BINARY, bytes)
        }
    };
    let length = (bytes.len() - 4) as u32;
    bytes[..4].copy_from_slice(&length.to_be_bytes());
    bytes[4] = kind;
    Ok(bytes)
}

#[derive(Debug)]
pub enum ControlError {
    InvalidMessage,
    Json(serde_json::Error),
}

pub fn decode_control<T: serde::de::DeserializeOwned>(
    object: Map<String, Value>,
) -> Result<T, ControlError> {
    serde_json::from_value(Value::Object(object)).map_err(|_| ControlError::InvalidMessage)
}

pub fn control_frame(message: &impl serde::Serialize) -> Result<Frame, ControlError> {
    match serde_json::to_value(message).map_err(ControlError::Json)? {
        Value::Object(object) => Ok(Frame::Json(object)),
        _ => Err(ControlError::InvalidMessage),
    }
}

pub fn fits_control(frame: &Frame) -> Result<bool, ControlError> {
    let Frame::Json(object) = frame else {
        return Err(ControlError::InvalidMessage);
    };
    Ok(serde_json::to_vec(object)
        .map_err(ControlError::Json)?
        .len()
        <= MAX_PAYLOAD_LEN)
}
