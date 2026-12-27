use serde_json::{Map, Value};
use svode_client::{
    flow::{Allowance, Effect, FlowError, JsonBudget, Read, Windows},
    transfers::{Call, prepare_call},
};
use svode_protocol::{
    ClientMessage, RequestAddress, Transfer,
    framing::{Frame, MAX_PAYLOAD_LEN, decode_control},
    stream::{FlowMessage, MAX_JSON_BYTES, MAX_STREAMS_PER_DIRECTION, StreamEnd, WINDOW},
};

#[test]
fn slow_consumer_stalls_only_its_window_and_stop_discards_queued_data() {
    let mut tx = Windows::default();
    let mut rx = Windows::default();
    let slow = tx.offer(None, "slow").unwrap();
    let fast = tx.offer(Some(3), "fast").unwrap();
    rx.accept(slow, None, "slow").unwrap();
    rx.accept(fast, Some(3), "fast").unwrap();
    assert!(rx.next_credit().is_none());
    assert_eq!(tx.allowance(slow), Ok(Allowance::Wait));
    assert!(matches!(rx.read(slow), Ok(Read::Grant)));
    tx.control(rx.next_credit().unwrap()).unwrap();

    for start in (0..WINDOW).step_by(MAX_PAYLOAD_LEN) {
        assert_eq!(tx.allowance(slow), Ok(Allowance::Read(MAX_PAYLOAD_LEN)));
        let Frame::Binary {
            stream_id,
            offset,
            payload,
        } = tx.block(slow, vec![7; MAX_PAYLOAD_LEN]).unwrap().unwrap()
        else {
            panic!()
        };
        assert_eq!((stream_id, offset), (slow, start));
        assert!(matches!(
            rx.push(slow, offset, payload),
            Ok(Effect::Wake("slow"))
        ));
    }
    let Read::Data(_, confirmation) = rx.read(slow).unwrap() else {
        panic!()
    };
    assert!(rx.next_credit().is_none());
    assert_eq!(tx.allowance(slow), Ok(Allowance::Wait));
    assert!(matches!(tx.block(slow, vec![1]), Err(FlowError::Invalid)));

    assert!(matches!(rx.read(fast), Ok(Read::Grant)));
    tx.control(rx.next_credit().unwrap()).unwrap();
    assert_eq!(tx.allowance(fast), Ok(Allowance::Read(3)));
    assert!(rx.confirm(confirmation));
    tx.control(rx.next_credit().unwrap()).unwrap();
    assert_eq!(tx.allowance(slow), Ok(Allowance::Read(MAX_PAYLOAD_LEN)));
    let late = tx.block(slow, vec![2]).unwrap().unwrap();
    assert!(matches!(
        tx.control(rx.stop(slow).unwrap()),
        Ok(Effect::Wake("slow"))
    ));
    assert!(tx.block(slow, vec![3]).unwrap().is_none());
    let Frame::Binary {
        offset, payload, ..
    } = late
    else {
        panic!()
    };
    assert!(matches!(rx.push(slow, offset, payload), Ok(Effect::None)));
    let end = tx.finish(slow, StreamEnd::Complete).unwrap();
    assert!(matches!(
        end,
        FlowMessage::End {
            reason: StreamEnd::Cancelled,
            ..
        }
    ));
    let Effect::Send(released) = rx.control(end).unwrap() else {
        panic!()
    };
    tx.control(released).unwrap();
    assert_eq!(tx.allowance(slow), Err(FlowError::Closed));
    assert!(rx.stop(slow).is_none());
    assert_eq!(tx.allowance(fast), Ok(Allowance::Read(3)));
    let Frame::Binary {
        offset, payload, ..
    } = tx.block(fast, vec![0, 255, 42]).unwrap().unwrap()
    else {
        panic!()
    };
    rx.push(fast, offset, payload).unwrap();
    rx.control(tx.finish(fast, StreamEnd::Complete).unwrap())
        .unwrap();
    let Read::Data(data, confirmation) = rx.read(fast).unwrap() else {
        panic!()
    };
    assert_eq!(data, [0, 255, 42]);
    assert!(matches!(rx.read(fast), Ok(Read::Complete)));
    tx.control(rx.stop(fast).unwrap()).unwrap();
    assert!(!rx.confirm(confirmation));
    assert!(rx.next_credit().is_none());
}

#[test]
fn unannounced_offer_and_failed_source_free_only_the_right_slots() {
    let mut windows = Windows::default();
    let mut last = 0;
    for _ in 0..MAX_STREAMS_PER_DIRECTION {
        last = windows.offer(Some(10), ()).unwrap();
        windows.accept(last, Some(10), ()).unwrap();
    }
    assert_eq!(windows.offer(None, ()), Err(FlowError::Limit));
    assert_eq!(windows.accept(last + 1, None, ()), Err(FlowError::Limit));
    windows.withdraw(last);
    let next = windows.offer(None, ()).unwrap();
    assert!(next > last);
    assert_eq!(windows.accept(next, None, ()), Err(FlowError::Limit));
    assert!(matches!(
        windows.control(FlowMessage::Released { stream_id: 1 }),
        Err(FlowError::Invalid)
    ));
    let end = windows.finish(1, StreamEnd::Complete).unwrap();
    assert!(matches!(windows.control(end), Ok(Effect::Failed(()))));
    assert!(matches!(
        windows.read(1),
        Err(FlowError::End(StreamEnd::SourceFailed))
    ));
    let release = windows.stop(1).unwrap();
    windows.control(release).unwrap();
    assert_eq!(windows.accept(1, None, ()), Err(FlowError::Invalid));
    windows.accept(next, None, ()).unwrap();
    windows.close();
    assert_eq!(windows.offer(None, ()), Err(FlowError::Closed));
    assert!(matches!(windows.read(next), Err(FlowError::Closed)));
}

#[test]
fn json_reservations_release_only_their_own_bytes() {
    let budget = JsonBudget::default();
    let head = budget.reserve(1).unwrap();
    let tail = budget.reserve(MAX_JSON_BYTES as u64 - 1).unwrap();
    assert!(matches!(budget.reserve(1), Err(FlowError::Limit)));
    drop(head);
    assert!(matches!(budget.reserve(2), Err(FlowError::Limit)));
    drop(tail);
    assert!(matches!(budget.reserve(u64::MAX), Err(FlowError::Limit)));
    assert!(budget.reserve(MAX_JSON_BYTES as u64).is_ok());
}

#[test]
fn a_control_envelope_overflow_uses_one_streamed_call() {
    let params = Map::from_iter([(
        "value".to_owned(),
        Value::String("x".repeat(MAX_PAYLOAD_LEN - 16)),
    )]);
    let expected = serde_json::to_vec(&params).unwrap();
    assert!(expected.len() <= MAX_PAYLOAD_LEN);
    let Call::Streamed { offer, bytes } =
        prepare_call(41, RequestAddress::Host, "op".into(), params, None).unwrap()
    else {
        panic!()
    };
    assert_eq!(bytes, expected);
    let transfer = Transfer {
        stream_id: 7,
        length: bytes.len() as u64,
    };
    let Frame::Json(message) = offer.announce(41, transfer).unwrap() else {
        panic!()
    };
    assert!(matches!(decode_control::<ClientMessage>(message).unwrap(),
        ClientMessage::StreamedRequest { id: 41, transfer: Transfer { stream_id: 7, length }, .. } if length == expected.len() as u64));
}

#[test]
fn confirmation_cannot_extend_a_new_connection_with_the_same_stream_number() {
    let read = || {
        let mut windows = Windows::default();
        windows.accept(1, None, ()).unwrap();
        assert!(matches!(windows.read(1), Ok(Read::Grant)));
        windows.next_credit().unwrap();
        windows
            .receive(Frame::Binary {
                stream_id: 1,
                offset: 0,
                payload: vec![42],
            })
            .unwrap();
        let Read::Data(_, confirmation) = windows.read(1).unwrap() else {
            panic!()
        };
        (windows, confirmation)
    };
    let (mut original, old) = read();
    original.close();
    let (mut current, own) = read();
    assert!(!current.confirm(old));
    assert!(current.next_credit().is_none());
    assert!(current.confirm(own));
    assert!(matches!(
        current.next_credit(),
        Some(FlowMessage::Credit {
            stream_id: 1,
            consumed: 1
        })
    ));
}
