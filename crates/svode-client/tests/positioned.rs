use serde_json::json;
use svode_client::{
    flow::{FlowError, JsonBudget},
    positioned::{Follow, Record, ResumePosition, Step},
};
use svode_protocol::{
    Capability, RequestAddress, StreamQuery,
    stream::{MAX_JSON_BYTES, PositionedItem, encode_record},
};
use uuid::Uuid;

const CAP: Capability = Capability::AgentSessions;
const INSTANCE: Uuid = Uuid::from_u128(1);

fn resume(position: u64) -> ResumePosition {
    ResumePosition::new(
        INSTANCE,
        RequestAddress::Host,
        CAP,
        "session".into(),
        position,
    )
}

fn delta(position: u64) -> PositionedItem {
    PositionedItem::Delta {
        position,
        value: json!("text"),
    }
}

fn open<T>(follow: &mut Follow<T>) -> Option<u64> {
    let Step::Open(request) = follow.step() else {
        panic!("expected open")
    };
    assert_eq!(request.address, RequestAddress::Host);
    assert_eq!(request.capability, CAP);
    let StreamQuery::Positioned { object, after } = request.query else {
        panic!("expected positioned stream")
    };
    assert_eq!(object, "session");
    after
}

#[test]
fn resume_requires_the_same_instance_address_capability_and_object() {
    for stale in [
        ResumePosition::new(Uuid::nil(), RequestAddress::Host, CAP, "session".into(), 1),
        ResumePosition::new(
            INSTANCE,
            RequestAddress::Project {
                project: svode_protocol::ProjectAddress {
                    machine_id: Uuid::nil(),
                    project_id: "project".into(),
                },
            },
            CAP,
            "session".into(),
            1,
        ),
        ResumePosition::new(
            INSTANCE,
            RequestAddress::Host,
            Capability::Terminals,
            "session".into(),
            1,
        ),
        ResumePosition::new(INSTANCE, RequestAddress::Host, CAP, "elsewhere".into(), 1),
    ] {
        let mut follow = Follow::<()>::new(
            INSTANCE,
            RequestAddress::Host,
            CAP,
            "session".into(),
            Some(stale),
        );
        assert_eq!(open(&mut follow), None);
        assert!(follow.resume_position().is_none());
    }
}

#[test]
fn gap_releases_the_old_source_before_open_and_never_resumes_its_position() {
    use std::rc::Rc;
    for invalid in [PositionedItem::Gap, delta(0), delta(u64::MAX)] {
        let mut follow = Follow::new(
            INSTANCE,
            RequestAddress::Host,
            CAP,
            "session".into(),
            Some(resume(u64::MAX)),
        );
        assert_eq!(open(&mut follow), Some(u64::MAX));
        let handle = Rc::new(());
        follow.attach(handle.clone());
        assert!(follow.receive(Some(invalid)).unwrap().is_none());
        assert_eq!(Rc::strong_count(&handle), 1);
        assert!(follow.resume_position().is_none());
        assert_eq!(open(&mut follow), None);
        // Cancellation while opening must not resurrect the previous cursor.
        assert_eq!(open(&mut follow), None);
        follow.attach(handle.clone());
        assert!(follow.receive(Some(delta(1))).is_err());
        assert_eq!(Rc::strong_count(&handle), 1);
        assert!(matches!(follow.step(), Step::End));
    }
}

#[test]
fn fragmented_record_reserves_until_delivery_or_detach_and_rejects_truncation() {
    let budget = JsonBudget::default();
    let bytes = encode_record(&delta(2)).unwrap();
    let mut record = Record::default();
    assert!(record.receive(&mut &bytes[..5], &budget).unwrap().is_none());
    assert!(matches!(
        budget.reserve(MAX_JSON_BYTES as u64),
        Err(FlowError::Limit)
    ));
    assert_eq!(record.finish(), Err(FlowError::Invalid));
    drop(record);
    let full = budget.reserve(MAX_JSON_BYTES as u64).unwrap();
    let mut record = Record::default();
    let mut input = &bytes[..];
    assert!(matches!(
        record.receive(&mut input, &budget),
        Err(FlowError::Limit)
    ));
    drop(full);
    assert!(matches!(
        record.receive(&mut input, &budget),
        Ok(Some(PositionedItem::Delta { position: 2, .. }))
    ));
    assert!(budget.reserve(MAX_JSON_BYTES as u64).is_ok());
    assert!(input.is_empty());
    record.finish().unwrap();
}
