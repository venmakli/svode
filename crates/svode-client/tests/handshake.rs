use serde_json::{Value, json};
use svode_client::{Endpoint, Handshake, HandshakeError, Progress};
use svode_protocol::{
    ClientClass, ClientHello, DeviceIdentity, Rejection, SUPPORTED_GENERATIONS,
    framing::{control_frame, encode_frame},
};
use uuid::Uuid;

fn start(endpoint: Endpoint) -> Handshake {
    let hello = ClientHello {
        generations: SUPPORTED_GENERATIONS,
        client_class: ClientClass::Desktop,
        build: "fixture".into(),
    };
    Handshake::open(hello, endpoint).unwrap().0
}

fn welcome() -> Value {
    json!({
        "type": "welcome", "generation": 1, "build": "test", "projection": "interface",
        "machine": { "id": Uuid::from_u128(1), "name": "server" },
        "caller": { "deviceId": Uuid::from_u128(2), "participantId": Uuid::from_u128(3) },
        "instanceId": Uuid::from_u128(4), "capabilities": ["owner_identity"]
    })
}

fn frame(value: &Value) -> Vec<u8> {
    encode_frame(&control_frame(value).unwrap()).unwrap()
}

#[test]
fn accepts_just_one_frame_and_distinguishes_eof_inside_it() {
    let mut bytes = frame(&welcome());
    let first = bytes.len();
    bytes.extend(frame(&json!({"type": "signal"})));
    let mut input = &bytes[..];
    let mut handshake = start(Endpoint::Interface);
    for _ in 1..first {
        let Progress::Waiting(next) = handshake.receive(&mut &input[..1]).unwrap() else {
            panic!("accepted a partial welcome")
        };
        handshake = next;
        input = &input[1..];
    }
    assert!(matches!(
        handshake.receive(&mut input),
        Ok(Progress::Connected { .. })
    ));
    assert_eq!(input, &bytes[first..]);
    let Progress::Waiting(partial) = start(Endpoint::Interface)
        .receive(&mut &bytes[..1])
        .unwrap()
    else {
        unreachable!()
    };
    assert!(matches!(partial.closed(), HandshakeError::Truncated));
}

#[test]
fn rejects_wrong_generation_and_projection_before_releasing_a_channel() {
    let mut reply = welcome();
    reply["generation"] = json!(2);
    assert!(matches!(
        start(Endpoint::Interface).receive(&mut &frame(&reply)[..]),
        Err(HandshakeError::InvalidMessage)
    ));
    let mut reply = welcome();
    reply["projection"] = json!("agent");
    assert!(matches!(
        start(Endpoint::Interface).receive(&mut &frame(&reply)[..]),
        Err(HandshakeError::WrongProjection)
    ));
}

#[test]
fn owner_checks_the_device_capability_and_saved_machine() {
    let check = |mut hello: Value| {
        hello.as_object_mut().unwrap().remove("type");
        let reply = frame(&json!({"type": "owner_welcome", "hello": hello, "profile": null}));
        start(Endpoint::Owner {
            device: DeviceIdentity {
                id: Uuid::from_u128(2),
                name: "device".into(),
            },
            expected_machine_id: Some(Uuid::from_u128(1)),
        })
        .receive(&mut &reply[..])
    };
    assert!(matches!(check(welcome()), Ok(Progress::Connected { .. })));
    let mut other = welcome();
    other["machine"]["id"] = json!(Uuid::from_u128(5));
    assert!(
        matches!(check(other), Err(HandshakeError::Rejected(Rejection::MachineChanged { expected, actual })) if expected == Uuid::from_u128(1) && actual == Uuid::from_u128(5))
    );
    let mut other = welcome();
    other["caller"]["deviceId"] = json!(Uuid::nil());
    assert!(matches!(check(other), Err(HandshakeError::InvalidMessage)));
    let mut missing = welcome();
    missing["capabilities"] = json!([]);
    assert!(matches!(
        check(missing),
        Err(HandshakeError::InvalidMessage)
    ));
}
