//! The SSH bridge preamble shared by the host process and its clients.

use std::io;
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

// This line, including the LF terminator, stays identical across protocol generations.
pub const READY_LINE: &[u8] = b"SVODE-RUNTIME-READY\n";
const MAX_PREAMBLE_BYTES: usize = 64 * 1024;

/// Discard complete lines through the bridge marker. Leave any following bytes
/// in the caller's buffered reader for the frame decoder. Discard the channel on error.
pub async fn wait_for_ready(
    reader: &mut (impl AsyncBufRead + Unpin),
    timeout: Duration,
) -> io::Result<()> {
    tokio::time::timeout(timeout, read_preamble(reader))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Timed out waiting for the runtime bridge",
            )
        })?
}

async fn read_preamble(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<()> {
    let mut bytes = 0;
    let mut matched = Some(0);
    while bytes < MAX_PREAMBLE_BYTES {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "The runtime bridge ended before the ready marker",
            ));
        }
        let available = &available[..available.len().min(MAX_PREAMBLE_BYTES - bytes)];
        let end = available.iter().position(|byte| *byte == b'\n');
        let count = end.map_or(available.len(), |end| end + 1);
        let chunk = &available[..count];
        bytes += count;
        if let Some(offset) = matched {
            matched = READY_LINE[offset..]
                .starts_with(chunk)
                .then_some(offset + count);
        }
        reader.consume(count);
        if end.is_some() {
            if matched == Some(READY_LINE.len()) {
                return Ok(());
            }
            matched = Some(0);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "The runtime bridge preamble exceeded its size limit",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, BufReader, duplex};

    const TIMEOUT: Duration = Duration::from_secs(1);
    const PREFIX: &[u8] = b"shell startup\nNot SVODE-RUNTIME-READY\nSVODE-RUNTIME-READY extra\n";
    const FRAME: &[u8] = b"\0\0\0\x03J{}";

    #[tokio::test]
    async fn skips_shell_lines_and_leaves_the_first_frame_unconsumed() {
        assert_eq!(READY_LINE, b"SVODE-RUNTIME-READY\n");
        let stream = [PREFIX, READY_LINE, FRAME].concat();
        for capacity in [3, stream.len()] {
            let mut reader = BufReader::with_capacity(capacity, stream.as_slice());
            wait_for_ready(&mut reader, TIMEOUT).await.unwrap();
            let mut frame = Vec::new();
            reader.read_to_end(&mut frame).await.unwrap();
            assert_eq!(frame, FRAME);
        }
    }

    #[tokio::test]
    async fn rejects_a_missing_or_incomplete_marker() {
        let mut reader = BufReader::new(&READY_LINE[..READY_LINE.len() - 1]);
        assert_eq!(
            wait_for_ready(&mut reader, TIMEOUT)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn bounds_preamble_output_even_without_a_newline() {
        let stream = [
            vec![b'x'; MAX_PREAMBLE_BYTES],
            b"\n".to_vec(),
            READY_LINE.to_vec(),
        ]
        .concat();
        let mut reader = BufReader::new(stream.as_slice());
        assert_eq!(
            wait_for_ready(&mut reader, TIMEOUT)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn waiting_for_the_bridge_has_a_deadline() {
        let (_writer, stream) = duplex(16);
        let mut reader = BufReader::new(stream);
        assert_eq!(
            wait_for_ready(&mut reader, Duration::from_millis(10))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
    }
}
