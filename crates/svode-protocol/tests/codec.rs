use serde_json::json;
use svode_protocol::framing::{
    Decode, Frame, FrameError, MAX_PAYLOAD_LEN, control_frame, decode_control, decode_frame,
    encode_frame,
};
use svode_protocol::stream::{
    FlowMessage, MAX_JSON_BYTES, PositionedItem, RecordError, StreamEnd, decode_record,
    encode_record,
};
use svode_protocol::{REPLY_OK_PREFIX, REPLY_OK_SUFFIX, Reply};

#[test]
fn frame_decode_handles_every_partial_prefix_and_consumes_only_one_frame() {
    let binary = Frame::Binary {
        stream_id: 0x01020304,
        offset: 0x0102030405060708,
        payload: vec![0xff, 0],
    };
    let bytes = encode_frame(&binary).unwrap();
    assert_eq!(
        bytes,
        b"\x00\x00\x00\x0fB\x01\x02\x03\x04\x01\x02\x03\x04\x05\x06\x07\x08\xff\x00"
    );
    let json = b"\x00\x00\x00\x03J{}";
    for input in [bytes.as_slice(), json] {
        for end in 0..input.len() {
            assert!(
                matches!(decode_frame(&input[..end]).unwrap(), Decode::Incomplete { needed } if needed > end && needed <= input.len())
            );
        }
    }
    let input = [bytes.as_slice(), json].concat();
    assert_eq!(
        decode_frame(&input).unwrap(),
        Decode::Complete {
            value: binary,
            consumed: bytes.len()
        }
    );
    assert_eq!(
        decode_frame(&input[bytes.len()..]).unwrap(),
        Decode::Complete {
            value: Frame::Json(Default::default()),
            consumed: json.len()
        }
    );
}

#[test]
fn limits_and_invalid_tags_are_detected_before_requesting_a_body() {
    for input in [
        b"\x00\x00\x40\x02J".as_slice(),
        b"\x00\x00\x40\x0eB",
        b"\x00\x00\x00\x0dB",
        b"\xff\xff\xff\xff",
    ] {
        assert!(matches!(
            decode_frame(input),
            Err(FrameError::InvalidLength(_))
        ));
    }
    assert!(matches!(
        decode_frame(b"\x00\x00\x00\x04?"),
        Err(FrameError::UnknownKind(b'?'))
    ));
    assert!(matches!(
        decode_frame(b"\x00\x00\x00\x03J[]"),
        Err(FrameError::Json(_))
    ));
    let frame = Frame::Binary {
        stream_id: 1,
        offset: 0,
        payload: vec![0; MAX_PAYLOAD_LEN],
    };
    let bytes = encode_frame(&frame).unwrap();
    assert_eq!(
        decode_frame(&bytes).unwrap(),
        Decode::Complete {
            value: frame,
            consumed: bytes.len()
        }
    );
}

#[test]
fn records_keep_large_positions_and_stop_at_the_network_length() {
    let bytes = encode_record(&PositionedItem::Gap).unwrap();
    assert_eq!(bytes, b"\x00\x00\x00\x0e{\"kind\":\"gap\"}");
    for end in 0..bytes.len() {
        assert!(
            matches!(decode_record(&bytes[..end]).unwrap(), Decode::Incomplete { needed } if needed > end && needed <= bytes.len())
        );
    }
    let delta = encode_record(&PositionedItem::Delta {
        position: u64::MAX,
        value: json!(false),
    })
    .unwrap();
    let input = [bytes.as_slice(), &delta].concat();
    let Decode::Complete {
        value: PositionedItem::Gap,
        consumed,
    } = decode_record(&input).unwrap()
    else {
        panic!()
    };
    assert_eq!(consumed, bytes.len());
    assert!(
        matches!(decode_record(&input[consumed..]).unwrap(), Decode::Complete { value: PositionedItem::Delta{ position: u64::MAX, .. }, consumed } if consumed == delta.len())
    );
    assert!(
        matches!(decode_record(&(MAX_JSON_BYTES as u32).to_be_bytes()), Ok(Decode::Incomplete{ needed }) if needed == MAX_JSON_BYTES + 4)
    );
    assert!(matches!(
        decode_record(&((MAX_JSON_BYTES + 1) as u32).to_be_bytes()),
        Err(RecordError::TooLarge)
    ));
    assert!(matches!(decode_record(&[0; 4]), Err(RecordError::Json(_))));
}

#[test]
fn controls_and_streamed_success_keep_their_envelopes() {
    let message = FlowMessage::End {
        stream_id: 1,
        offset: u64::MAX,
        reason: StreamEnd::Cancelled,
    };
    let Frame::Json(object) = control_frame(&message).unwrap() else {
        panic!()
    };
    assert!(FlowMessage::recognizes(&object));
    assert_eq!(object["type"], "stream_end");
    assert!(matches!(
        decode_control(object).unwrap(),
        FlowMessage::End {
            stream_id: 1,
            offset: u64::MAX,
            reason: StreamEnd::Cancelled
        }
    ));
    let bytes = [REPLY_OK_PREFIX, b"42", REPLY_OK_SUFFIX].concat();
    assert_eq!(
        bytes,
        serde_json::to_vec(&Reply::Ok { value: json!(42) }).unwrap()
    );
}
