//! Run the same byte transport natively and from JavaScript without a host runtime.
use serde_json::{Value, json};
use svode_client::{Endpoint, Handshake, HandshakeError, Progress};
use svode_protocol::{
    AgentHelloContext, CallerIdentity, Capability, ClientClass, ClientHello, DeviceIdentity,
    GENERATION, MachineIdentity, ParticipantProfile, Projection, Rejection, SUPPORTED_GENERATIONS,
    ServerHello, ServerMessage,
    framing::{control_frame, encode_frame},
};
use uuid::Uuid;

fn welcome(projection: Projection) -> ServerHello {
    ServerHello {
        generation: GENERATION,
        build: "server".into(),
        machine: MachineIdentity {
            id: Uuid::from_u128(1),
            name: "machine".into(),
        },
        instance_id: Uuid::from_u128(2),
        capabilities: match projection {
            Projection::Agent => vec![Capability::AgentTools],
            Projection::Interface => vec![Capability::OwnerIdentity],
        },
        projection,
        caller: CallerIdentity {
            participant_id: Uuid::from_u128(3),
            device_id: Uuid::from_u128(4),
        },
    }
}

fn owner() -> Endpoint {
    Endpoint::Owner {
        device: DeviceIdentity {
            id: Uuid::from_u128(4),
            name: "device".into(),
        },
        expected_machine_id: Some(Uuid::from_u128(1)),
    }
}

fn deliver(mut handshake: Handshake, reply: Option<ServerMessage>, chunk: usize) -> Value {
    let Some(reply) = reply else {
        assert!(matches!(handshake.closed(), HandshakeError::Closed));
        return json!("closed");
    };
    let bytes = encode_frame(&control_frame(&reply).unwrap()).unwrap();
    for mut bytes in bytes.chunks(chunk) {
        match handshake.receive(&mut bytes) {
            Ok(Progress::Waiting(next)) => handshake = next,
            Ok(Progress::Connected { hello, profile }) => {
                assert!(bytes.is_empty());
                return json!({ "hello": hello, "profile": profile });
            }
            Err(HandshakeError::Rejected(error)) => return json!({ "refused": error }),
            _ => panic!("unexpected handshake outcome"),
        }
    }
    panic!("complete frame did not finish the handshake")
}

fn transcript(fragment: u64) -> String {
    let chunk = usize::try_from(fragment).unwrap_or(usize::MAX);
    let agent = AgentHelloContext {
        caller_cwd: Some("project".into()),
        ..Default::default()
    };
    let scenarios = [
        (
            Endpoint::Interface,
            Some(ServerMessage::Welcome(welcome(Projection::Interface))),
        ),
        (
            owner(),
            Some(ServerMessage::OwnerWelcome {
                hello: welcome(Projection::Interface),
                profile: Some(ParticipantProfile {
                    name: "Owner".into(),
                    email: "owner@example.test".into(),
                }),
            }),
        ),
        (
            Endpoint::Agent(Some(agent)),
            Some(ServerMessage::Welcome(welcome(Projection::Agent))),
        ),
        (
            Endpoint::Interface,
            Some(ServerMessage::Rejected {
                error: Rejection::InvalidGenerations,
            }),
        ),
        (
            owner(),
            Some(ServerMessage::Rejected {
                error: Rejection::InvalidMessage,
            }),
        ),
        (Endpoint::Interface, None),
    ];
    let cases = scenarios.map(|(endpoint, reply)| {
        let hello = ClientHello {
            generations: SUPPORTED_GENERATIONS,
            client_class: if matches!(endpoint, Endpoint::Agent(_)) {
                ClientClass::AgentBridge
            } else {
                ClientClass::Desktop
            },
            build: "client".into(),
        };
        let (handshake, sent) = Handshake::open(hello, endpoint).unwrap();
        json!({ "sent": sent, "result": deliver(handshake, reply, chunk) })
    });
    assert_eq!(cases[0]["result"]["hello"]["projection"], "interface");
    assert_eq!(cases[1]["result"]["profile"]["name"], "Owner");
    assert_eq!(cases[2]["result"]["hello"]["projection"], "agent");
    assert_eq!(cases[3]["result"]["refused"]["code"], "invalid_generations");
    assert_eq!(
        cases[4]["result"]["refused"]["code"],
        "owner_identity_unavailable"
    );
    assert_eq!(cases[5]["result"], "closed");
    json!({ "fragment": fragment.to_string(), "cases": cases }).to_string()
}

fn main() {
    for chunk in [1, 13, u64::MAX] {
        println!("{}", transcript(chunk));
    }
}

// This test-only export borrows the transcript until the next call. The JS
// caller passes i64 as BigInt and reads the returned UTF-8 bytes directly.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub extern "C" fn replay(fragment: u64) -> u64 {
    use std::cell::RefCell;
    thread_local! { static OUTPUT: RefCell<String> = const { RefCell::new(String::new()) }; }
    OUTPUT.with_borrow_mut(|text| {
        *text = transcript(fragment);
        ((text.len() as u64) << 32) | text.as_ptr() as u64
    })
}
