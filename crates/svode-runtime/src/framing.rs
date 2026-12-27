//! Generation 1 framing for a runtime byte channel.

use std::io;

use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub use svode_protocol::framing::Frame;
use svode_protocol::framing::{self, Decode, decode_frame, encode_frame};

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

impl From<framing::FrameError> for FrameError {
    fn from(error: framing::FrameError) -> Self {
        match error {
            framing::FrameError::InvalidLength(length) => Self::InvalidLength(length),
            framing::FrameError::UnknownKind(kind) => Self::UnknownKind(kind),
            framing::FrameError::Json(error) => Self::Json(error),
            framing::FrameError::JsonTooLarge => Self::JsonTooLarge,
        }
    }
}

/// Returns `None` when the channel closes at a frame boundary. Discard the
/// channel after a read error or cancellation because a frame may be partial.
pub async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Frame>, FrameError> {
    let mut bytes = Vec::new();
    loop {
        match decode_frame(&bytes)? {
            Decode::Complete { value, .. } => return Ok(Some(value)),
            Decode::Incomplete { needed } => {
                let start = bytes.len();
                bytes.resize(needed, 0);
                let mut filled = start;
                while filled < needed {
                    let read = reader.read(&mut bytes[filled..]).await?;
                    if read == 0 {
                        return if filled == 0 {
                            Ok(None)
                        } else {
                            Err(FrameError::Truncated)
                        };
                    }
                    filled += read;
                }
            }
        }
    }
}

/// Validate the complete frame before writing any bytes. The caller owns flushing.
pub async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: &Frame,
) -> Result<(), FrameError> {
    writer.write_all(&encode_frame(frame)?).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
