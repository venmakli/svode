use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, duplex, split};

use super::{Frame, FrameError, read_frame, write_frame};

const JSON_WIRE: &[u8] = b"\x00\x00\x00\x0fJ{\"label\":\"\xD1\x8F\"}";
const BINARY_WIRE: &[u8] =
    b"\x00\x00\x00\x10B\x01\x02\x03\x04\x01\x02\x03\x04\x05\x06\x07\x08\xff\x00\x80";

fn json_frame(label: &str) -> Frame {
    Frame::Json([("label".into(), label.into())].into_iter().collect())
}

#[tokio::test]
async fn golden_frames_survive_fragmented_reads_and_writes() {
    let (client, runtime) = duplex(3);
    round_trip_golden_frames(client, runtime).await;
}

#[cfg(unix)]
#[tokio::test]
async fn golden_frames_cross_a_local_socket() {
    let (client, runtime) = tokio::net::UnixStream::pair().unwrap();
    round_trip_golden_frames(client, runtime).await;
}

async fn round_trip_golden_frames(
    client: impl AsyncRead + AsyncWrite + Unpin,
    mut runtime: impl AsyncRead + AsyncWrite + Unpin,
) {
    let expected = [
        json_frame("я"),
        Frame::Binary {
            stream_id: 0x01020304,
            offset: 0x0102030405060708,
            payload: vec![0xff, 0, 0x80],
        },
    ];
    let golden = [JSON_WIRE, BINARY_WIRE].concat();
    let (mut client_rx, mut client_tx) = split(client);

    let send = async {
        client_tx.write_all(&golden).await.unwrap();
        client_tx.shutdown().await.unwrap();
    };
    let echo = async {
        for expected_frame in expected {
            let frame = read_frame(&mut runtime).await.unwrap().unwrap();
            assert_eq!(frame, expected_frame);
            write_frame(&mut runtime, &frame).await.unwrap();
        }
        assert_eq!(read_frame(&mut runtime).await.unwrap(), None);
        runtime.shutdown().await.unwrap();
    };
    let receive = async {
        let mut response = Vec::new();
        client_rx.read_to_end(&mut response).await.unwrap();
        assert_eq!(response, golden);
    };
    tokio::join!(send, echo, receive);
}

#[tokio::test]
async fn decodes_consecutive_frames_from_one_buffer() {
    let bytes = [JSON_WIRE, BINARY_WIRE].concat();
    let mut input = bytes.as_slice();
    assert_eq!(read_frame(&mut input).await.unwrap(), Some(json_frame("я")),);
    assert!(matches!(
        read_frame(&mut input).await,
        Ok(Some(Frame::Binary { .. }))
    ));
    assert_eq!(read_frame(&mut input).await.unwrap(), None);
}

#[tokio::test]
async fn permits_exactly_sixteen_kibibytes_of_json_or_binary_payload() {
    let max = 16_384;
    let label = "x".repeat(max - b"{\"label\":\"\"}".len());
    let json_wire = [b"\x00\x00\x40\x01J{\"label\":\"", label.as_bytes(), b"\"}"].concat();
    let binary = vec![0xff; max];
    let binary_wire = [
        b"\x00\x00\x40\x0dB\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00".as_slice(),
        &binary,
    ]
    .concat();

    for (frame, wire) in [
        (json_frame(&label), json_wire),
        (
            Frame::Binary {
                stream_id: 1,
                offset: 0,
                payload: binary,
            },
            binary_wire,
        ),
    ] {
        let mut encoded = Vec::new();
        write_frame(&mut encoded, &frame).await.unwrap();
        assert_eq!(encoded, wire);
        assert_eq!(read_frame(&mut wire.as_slice()).await.unwrap(), Some(frame));
    }
}

#[tokio::test]
async fn rejects_bad_length_and_kind_before_reading_any_body() {
    let sentinel = b"unread";
    for header in [
        b"\x00\x00\x00\x00".as_slice(),
        b"\xff\xff\xff\xff",
        b"\x00\x00\x40\x02J",
        b"\x00\x00\x00\x0dB",
        b"\x00\x00\x00\x01J",
    ] {
        let wire = [header, sentinel].concat();
        let mut input = wire.as_slice();
        assert!(matches!(
            read_frame(&mut input).await,
            Err(FrameError::InvalidLength(_))
        ));
        assert_eq!(input, sentinel);
    }

    let mut input = b"\x00\x00\x00\x06?unread".as_slice();
    assert!(matches!(
        read_frame(&mut input).await,
        Err(FrameError::UnknownKind(b'?'))
    ));
    assert_eq!(input, sentinel);
}

#[tokio::test]
async fn rejects_overlong_or_empty_output_before_writing_a_header() {
    let mut output = Vec::new();
    let label = "x".repeat(16_385 - b"{\"label\":\"\"}".len());
    assert!(matches!(
        write_frame(&mut output, &json_frame(&label)).await,
        Err(FrameError::JsonTooLarge)
    ));
    for payload in [Vec::new(), vec![0xff; 16_385]] {
        assert!(matches!(
            write_frame(
                &mut output,
                &Frame::Binary {
                    stream_id: 0,
                    offset: 0,
                    payload
                }
            )
            .await,
            Err(FrameError::InvalidLength(_))
        ));
    }
    assert!(output.is_empty());
}

#[tokio::test]
async fn rejects_invalid_json_and_nonobjects() {
    for mut wire in [
        b"\x00\x00\x00\x03J[]".as_slice(),
        b"\x00\x00\x00\x05J{}{}",
        b"\x00\x00\x00\x05J{\"x\"",
        b"\x00\x00\x00\x0aJ{\"x\":\"\xff\"}",
    ] {
        assert!(matches!(
            read_frame(&mut wire).await,
            Err(FrameError::Json(_))
        ));
    }
}

#[tokio::test]
async fn distinguishes_a_truncated_frame_from_eof_between_frames() {
    for wire in [JSON_WIRE, BINARY_WIRE] {
        for length in 1..wire.len() {
            assert!(matches!(
                read_frame(&mut &wire[..length]).await,
                Err(FrameError::Truncated)
            ));
        }
    }

    assert_eq!(read_frame(&mut &b""[..]).await.unwrap(), None);
}
