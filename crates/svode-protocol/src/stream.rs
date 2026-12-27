//! Stream controls and positioned JSON records, independent of delivery.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::framing::Decode;

pub const MAX_STREAMS_PER_DIRECTION: usize = 4;
pub const MAX_JSON_BYTES: usize = 64 * 1024 * 1024;
pub const RECORD_PREFIX_LEN: usize = 4;
pub const WINDOW: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamEnd {
    Complete,
    Cancelled,
    SourceFailed,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FlowMessage {
    #[serde(rename = "stream_credit")]
    Credit { stream_id: u32, consumed: u64 },
    #[serde(rename = "stream_end")]
    End {
        stream_id: u32,
        offset: u64,
        reason: StreamEnd,
    },
    #[serde(rename = "stream_stop")]
    Stop { stream_id: u32 },
    #[serde(rename = "stream_released")]
    Released { stream_id: u32 },
}

impl FlowMessage {
    pub fn recognizes(value: &Map<String, Value>) -> bool {
        matches!(
            value.get("type").and_then(Value::as_str),
            Some("stream_credit" | "stream_end" | "stream_stop" | "stream_released")
        )
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PositionedItem {
    Snapshot { position: u64, value: Value },
    Delta { position: u64, value: Value },
    Gap,
}

#[derive(Debug)]
pub enum RecordError {
    TooLarge,
    Json(serde_json::Error),
}

pub fn encode_record(item: &PositionedItem) -> Result<Vec<u8>, RecordError> {
    let mut bytes = vec![0; RECORD_PREFIX_LEN];
    serde_json::to_writer(&mut bytes, item).map_err(RecordError::Json)?;
    let length = bytes.len() - RECORD_PREFIX_LEN;
    if length > MAX_JSON_BYTES {
        return Err(RecordError::TooLarge);
    }
    bytes[..RECORD_PREFIX_LEN].copy_from_slice(&(length as u32).to_be_bytes());
    Ok(bytes)
}

pub fn decode_record(bytes: &[u8]) -> Result<Decode<PositionedItem>, RecordError> {
    let Some(prefix) = bytes.first_chunk::<RECORD_PREFIX_LEN>() else {
        return Ok(Decode::Incomplete {
            needed: RECORD_PREFIX_LEN,
        });
    };
    let length = u32::from_be_bytes(*prefix) as usize;
    if length > MAX_JSON_BYTES {
        return Err(RecordError::TooLarge);
    }
    let consumed = length + RECORD_PREFIX_LEN;
    let Some(body) = bytes.get(RECORD_PREFIX_LEN..consumed) else {
        return Ok(Decode::Incomplete { needed: consumed });
    };
    let value = serde_json::from_slice(body).map_err(RecordError::Json)?;
    Ok(Decode::Complete { value, consumed })
}
