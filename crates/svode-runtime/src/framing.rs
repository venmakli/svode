//! Generation 1 framing for a runtime byte channel.

use std::io;

use serde_json::{Map, Value};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const JSON: u8 = b'J';
const BINARY: u8 = b'B';
const HEADER_LEN: usize = 5;
const BINARY_METADATA_LEN: usize = 12;
pub(crate) const MAX_PAYLOAD_LEN: usize = 16 * 1024;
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

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("invalid runtime frame length: {0}")]
    InvalidLength(usize),
    #[error("unknown runtime frame kind: {0:#04x}")]
    UnknownKind(u8),
    #[error("channel closed inside a runtime frame")]
    Truncated,
    #[error("invalid runtime JSON frame: {0}")]
    Json(#[from] serde_json::Error),
    #[error("runtime JSON frame exceeds 16 KiB")]
    JsonTooLarge,
    #[error("runtime byte channel I/O: {0}")]
    Io(#[from] io::Error),
}

/// Returns `None` when the channel closes at a frame boundary. Discard the
/// channel after a read error or cancellation because a frame may be partial.
pub async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Frame>, FrameError> {
    let mut length = [0; 4];
    let consumed = reader.read(&mut length).await?;
    if consumed == 0 {
        return Ok(None);
    }
    read_required(reader, &mut length[consumed..]).await?;
    let length = u32::from_be_bytes(length) as usize;
    if !(1..=MAX_FRAME_LEN).contains(&length) {
        return Err(FrameError::InvalidLength(length));
    }

    let mut kind = [0];
    read_required(reader, &mut kind).await?;
    let body_len = length - 1;
    let frame = match kind[0] {
        JSON if (1..=MAX_PAYLOAD_LEN).contains(&body_len) => {
            let mut body = vec![0; body_len];
            read_required(reader, &mut body).await?;
            Frame::Json(serde_json::from_slice(&body)?)
        }
        BINARY if body_len > BINARY_METADATA_LEN => {
            let mut stream_id = [0; 4];
            let mut offset = [0; 8];
            read_required(reader, &mut stream_id).await?;
            read_required(reader, &mut offset).await?;

            let mut payload = vec![0; body_len - BINARY_METADATA_LEN];
            read_required(reader, &mut payload).await?;
            Frame::Binary {
                stream_id: u32::from_be_bytes(stream_id),
                offset: u64::from_be_bytes(offset),
                payload,
            }
        }
        JSON | BINARY => return Err(FrameError::InvalidLength(length)),
        kind => return Err(FrameError::UnknownKind(kind)),
    };
    Ok(Some(frame))
}

async fn read_required(
    reader: &mut (impl AsyncRead + Unpin),
    bytes: &mut [u8],
) -> Result<(), FrameError> {
    match reader.read_exact(bytes).await {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Err(FrameError::Truncated),
        Err(error) => Err(error.into()),
    }
}

/// Validates frame size before writing any bytes. Discard the channel after an
/// I/O error or cancellation. The caller owns flushing any buffered writer.
pub async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &Frame,
) -> Result<(), FrameError> {
    match frame {
        Frame::Json(object) => {
            // A mutable slice bounds serialization and reports WriteZero if full.
            let mut bytes = vec![0; HEADER_LEN + MAX_PAYLOAD_LEN];
            let mut output = &mut bytes[HEADER_LEN..];
            if let Err(error) = serde_json::to_writer(&mut output, object) {
                if error.io_error_kind() == Some(io::ErrorKind::WriteZero) {
                    return Err(FrameError::JsonTooLarge);
                }
                return Err(error.into());
            }
            let body_len = MAX_PAYLOAD_LEN - output.len();
            bytes[..HEADER_LEN].copy_from_slice(&header(JSON, body_len));
            writer.write_all(&bytes[..HEADER_LEN + body_len]).await?;
        }
        Frame::Binary {
            stream_id,
            offset,
            payload,
        } => {
            let body_len = BINARY_METADATA_LEN + payload.len();
            if !(1..=MAX_PAYLOAD_LEN).contains(&payload.len()) {
                return Err(FrameError::InvalidLength(1 + body_len));
            }
            let mut prefix = [0; HEADER_LEN + BINARY_METADATA_LEN];
            prefix[..HEADER_LEN].copy_from_slice(&header(BINARY, body_len));
            prefix[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&stream_id.to_be_bytes());
            prefix[HEADER_LEN + 4..].copy_from_slice(&offset.to_be_bytes());
            writer.write_all(&prefix).await?;
            writer.write_all(payload).await?;
        }
    }
    Ok(())
}

fn header(kind: u8, body_len: usize) -> [u8; HEADER_LEN] {
    let mut header = [0; HEADER_LEN];
    header[..4].copy_from_slice(&(1 + body_len as u32).to_be_bytes());
    header[4] = kind;
    header
}

#[cfg(test)]
mod tests;
