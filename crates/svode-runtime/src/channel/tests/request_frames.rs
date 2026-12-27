use super::*;
use svode_protocol::{Transfer, framing::MAX_PAYLOAD_LEN, stream::FlowMessage};

/// Relay actual frames between the two native endpoints, counting both sides
/// of a single streamed call without replacing either endpoint's flow logic.
async fn relay(mut source: impl AsyncRead + Unpin, mut target: impl AsyncWrite + Unpin) -> u64 {
    let mut announcement: Option<(u64, Transfer)> = None;
    let mut offset = 0;
    let mut ended = false;
    let mut credit = None;
    let mut released = false;
    while let Some(frame) = read_frame(&mut source).await.unwrap() {
        write_frame(&mut target, &frame).await.unwrap();
        match frame {
            Frame::Binary {
                stream_id,
                offset: start,
                payload,
            } => {
                let (_, transfer) = announcement.unwrap();
                assert!(!ended);
                assert_eq!(stream_id, transfer.stream_id);
                assert_eq!(start, offset);
                // A reply may deliver the JSON envelope separately.
                assert!((1..=MAX_PAYLOAD_LEN).contains(&payload.len()));
                offset += payload.len() as u64;
                assert!(offset <= transfer.length);
            }
            Frame::Json(object) if FlowMessage::recognizes(&object) => {
                match decode::<FlowMessage>(object).unwrap() {
                    FlowMessage::Credit { consumed, .. } => {
                        assert!(credit.is_none_or(|previous| consumed > previous));
                        credit = Some(consumed);
                    }
                    FlowMessage::End {
                        stream_id,
                        offset: end,
                        reason: StreamEnd::Complete,
                    } => {
                        let (_, transfer) = announcement.unwrap();
                        assert!(!ended);
                        assert_eq!(stream_id, transfer.stream_id);
                        assert_eq!(end, offset);
                        assert_eq!(offset, transfer.length);
                        ended = true;
                    }
                    FlowMessage::Released { .. } => {
                        assert!(!released);
                        released = true;
                    }
                    other => panic!("unexpected transfer control: {other:?}"),
                }
            }
            Frame::Json(object) => {
                let pair = match object["type"].as_str().unwrap() {
                    "hello" | "welcome" => continue,
                    "streamed_request" => {
                        let ClientMessage::StreamedRequest { id, transfer, .. } =
                            decode(object).unwrap()
                        else {
                            unreachable!()
                        };
                        (id, transfer)
                    }
                    "reply" => {
                        let ServerMessage::Reply {
                            id,
                            outcome: Reply::Body { transfer },
                            ..
                        } = decode(object).unwrap()
                        else {
                            unreachable!()
                        };
                        (id, transfer)
                    }
                    other => panic!("unexpected message: {other}"),
                };
                assert!(announcement.replace(pair).is_none());
            }
        }
    }
    target.shutdown().await.unwrap();
    assert!(ended && released && credit.is_some());
    announcement.unwrap().0
}

#[tokio::test]
async fn only_link_transmits_each_body_once_and_unsent_cancellation_emits_nothing() {
    timeout(Duration::from_secs(10), async {
        let fixture = Fixture::new();
        let connection = fixture.runtime.embedded_connection();
        let (client_io, from_client) = duplex(1024);
        let (server_io, from_server) = duplex(1024);
        let (requests, to_client) = tokio::io::split(from_client);
        let (responses, to_server) = tokio::io::split(from_server);
        let (served, request_id, reply_id, ()) = tokio::join!(
            fixture.serve(server_io, &connection),
            relay(requests, to_server),
            relay(responses, to_client),
            async {
                let client = ChannelClient::connect(client_io, hello(SUPPORTED_GENERATIONS))
                    .await
                    .unwrap();
                let address = fixture.target("served");
                let text = "x".repeat(2 * MAX_PAYLOAD_LEN);
                for input in ["small", &text] {
                    let result = client
                        .call_cancellable(
                            address.clone(),
                            "attachments_list",
                            object(json!({"branchPath": input})),
                            std::future::ready(()),
                        )
                        .await;
                    assert!(matches!(result, Err(ChannelError::Cancelled)));
                }
                assert_eq!(
                    short_call(&client, &address, &text).await.unwrap()["generation"],
                    text
                );
                client.close().await.unwrap();
            },
        );
        served.unwrap();
        assert_eq!(reply_id, request_id);
        assert_eq!(fixture.calls.load(Ordering::Relaxed), 1);
    })
    .await
    .unwrap();
}
