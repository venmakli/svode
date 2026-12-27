//! Run the same byte transport natively and from JavaScript without a host runtime.
#[path = "client_parity/workspace.rs"]
mod workspace;

use serde_json::{Value, json};
use svode_client::flow::{Allowance, JsonBudget, Read, Windows};
use svode_client::positioned::{Follow, Record, ResumePosition, Step};
use svode_client::requests::{Delivery, Requests};
use svode_client::session::Session;
use svode_client::transfers::{Call, Offer, open_stream, prepare_call};
use svode_client::{Endpoint, Handshake, HandshakeError, Progress};
use svode_protocol::{
    AgentHelloContext, CallerIdentity, Capability, ClientClass, ClientHello, ClientMessage,
    DeviceIdentity, GENERATION, MachineIdentity, ParticipantProfile, ProjectAddress, Projection,
    Rejection, Reply, RequestAddress, SUPPORTED_GENERATIONS, ServerHello, ServerMessage,
    StreamQuery, Transfer,
    framing::{Decode, Frame, control_frame, decode_control, decode_frame, encode_frame},
    stream::{PositionedItem, StreamEnd, encode_record},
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
            Projection::Interface => vec![Capability::OwnerIdentity, Capability::Pages],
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

fn interests(hello: &ServerHello) -> Value {
    use svode_client::interests::{Change, Confirmed, Inbox, Interests, Scope};
    use svode_client::signals::{Route, route};
    use svode_protocol::SignalNotification;

    let project = ProjectAddress {
        machine_id: hello.machine.id,
        project_id: "A".into(),
    };
    let root = RequestAddress::Project {
        project: project.clone(),
    };
    let space = RequestAddress::Space {
        project: project.clone(),
        space_id: Some("notes".into()),
    };
    let caps = [
        Capability::Pages,
        Capability::ProjectDetails,
        Capability::DeviceAgents,
    ];
    let mut interests = Interests::default();
    interests.declare(Scope::ExecutionHost, Some(RequestAddress::Host));
    interests.declare(Scope::Space("opaque".into()), Some(space.clone()));
    interests.watch("opaque".into(), Some((space.clone(), true)));
    let plan = interests.changes(true, root.clone(), &caps, false);
    assert_eq!(plan.last(), Some(&Change::Snapshot(root.clone())));
    let mut confirmed = Confirmed::default();
    for change in plan.iter().cloned() {
        confirmed.observe(true, change, Ok(())).unwrap();
    }
    interests.commit(confirmed);
    assert!(
        interests
            .changes(false, root.clone(), &caps, false)
            .is_empty()
    );

    let mut calls = Requests::new(hello.instance_id);
    let id = calls.reserve("list_spaces").unwrap();
    calls.sent(id, None).unwrap();
    let mut inbox = Inbox::default();
    for (name, evidence) in [
        ("file:changed", json!({"path":"Plan.md","writeNonce":"own"})),
        ("file:changed", json!({"path":"Plan.md","writeNonce":null})),
        ("content:relocation", json!({"phase":"started"})),
        (
            "content:relocation",
            json!({"phase":"finished","relocations":[{"from":"Plan.md","to":"Moved.md"}]}),
        ),
    ] {
        let signal = ServerMessage::Signal {
            event: SignalNotification::Changed {
                address: space.clone(),
                name: name.into(),
                evidence,
            },
        };
        let bytes = encode_frame(&control_frame(&signal).unwrap()).unwrap();
        let Decode::Complete {
            value: Frame::Json(message),
            ..
        } = decode_frame(&bytes).unwrap()
        else {
            panic!()
        };
        let Delivery::Signal(event) = calls.receive(decode_control(message).unwrap()).unwrap()
        else {
            panic!()
        };
        inbox.push(event);
    }
    assert!(matches!(
        calls.receive(ServerMessage::Reply {
            id,
            instance_id: hello.instance_id,
            outcome: Reply::Ok { value: json!([]) },
        }),
        Ok(Delivery::Complete {
            waiter: "list_spaces",
            ..
        })
    ));
    let mut delivered = Vec::new();
    while let Some(event) = inbox.pop() {
        assert_eq!(route(&project, false, true, &event), Some(Route::Space));
        delivered.push(event);
    }
    for _ in 0..40 {
        inbox.push(SignalNotification::Changed {
            address: space.clone(),
            name: "file:changed".into(),
            evidence: json!({"path":"Plan.md"}),
        });
    }
    let lag = inbox.pop().unwrap();
    assert!(matches!(lag, SignalNotification::Refresh) && inbox.pop().is_none());
    interests.retire();
    let restored = interests.changes(true, root, &caps, false);
    assert_eq!(restored, plan);
    json!({ "plan": plan, "restored": restored, "delivered": delivered, "lag": lag })
}

fn recovery() -> Value {
    use std::time::Duration;
    use svode_client::recovery::{Access, ConnectionPhase, Wait};

    let mut hello = welcome(Projection::Interface);
    hello.capabilities.push(Capability::ProjectDetails);
    let project = ProjectAddress {
        machine_id: hello.machine.id,
        project_id: "A".into(),
    };
    let mut session = Session::default();
    session.validate_project(&project, &hello).unwrap();
    session.install(&project, &hello).unwrap();
    let first = session.connected().unwrap();
    assert_eq!(first, (ConnectionPhase::Connected, false));
    let old = session.read_page(&hello, None, "Plan.md".into()).unwrap();
    session.recovery.lost(Duration::ZERO);
    assert_eq!(
        session.recovery.wait(Duration::ZERO),
        Wait::After(Duration::from_millis(250))
    );
    let mut access = Access::default();
    assert!(access.suspend(ConnectionPhase::Disconnected));
    assert!(session.synchronize(&access).is_err());
    assert!(access.resume());
    assert!(session.synchronize(&access).unwrap());
    assert!(session.deliver(old.delivery, Ok(())).is_err());
    session.admit_join(Duration::ZERO, false).unwrap();
    session.install(&project, &hello).unwrap();
    let resumed = session.connected().unwrap();
    assert_eq!(resumed, (ConnectionPhase::Connected, true));
    hello.instance_id = Uuid::from_u128(42);
    session.install(&project, &hello).unwrap();
    let restarted = session.connected().unwrap();
    assert_eq!(restarted, (ConnectionPhase::Restarted, true));
    json!([first, resumed, restarted, session.generation()])
}

fn pages(hello: &ServerHello) -> Value {
    let a = ProjectAddress {
        machine_id: hello.machine.id,
        project_id: "A".into(),
    };
    let b = ProjectAddress {
        project_id: "B".into(),
        ..a.clone()
    };
    let open = |project, hello| {
        let mut session = Session::default();
        session.install(project, hello).unwrap();
        session
    };
    let mut session = open(&a, hello);
    let read = |session: &Session| session.read_page(hello, Some("notes".into()), "Plan.md".into());
    let mut calls = Requests::new(hello.instance_id);
    let mut sent = Vec::new();
    let mut results = Vec::new();
    for switch in [false, true] {
        let page = read(&session).unwrap();
        let id = calls.reserve(page.delivery).unwrap();
        let Call::Inline(frame) =
            prepare_call(id, page.address, page.operation.into(), page.params, None).unwrap()
        else {
            panic!()
        };
        let bytes = encode_frame(&frame).unwrap();
        let Decode::Complete {
            value: Frame::Json(message),
            ..
        } = decode_frame(&bytes).unwrap()
        else {
            panic!()
        };
        let request: ClientMessage = decode_control(message).unwrap();
        sent.push(json!({"bytes":bytes, "request": request}));
        calls.sent(id, None).unwrap();
        if switch {
            session.retire();
            session = open(&b, hello);
            assert!(
                matches!(read(&session).unwrap().address, RequestAddress::Space{project,..} if project == b)
            );
            session = open(&a, hello);
        }
        let reply = ServerMessage::Reply {
            id,
            instance_id: hello.instance_id,
            outcome: Reply::Ok {
                value: json!({"body":"text", "source_version":"1"}),
            },
        };
        let bytes = encode_frame(&control_frame(&reply).unwrap()).unwrap();
        let Decode::Complete {
            value: Frame::Json(message),
            ..
        } = decode_frame(&bytes).unwrap()
        else {
            panic!()
        };
        let Delivery::Complete {
            waiter,
            reply: Reply::Ok { value },
        } = calls.receive(decode_control(message).unwrap()).unwrap()
        else {
            panic!()
        };
        results.push(session.deliver(waiter, Ok(value)));
    }
    let mut limited = welcome(Projection::Interface);
    limited.capabilities.clear();
    session.install(&a, &limited).unwrap();
    let denied = session
        .read_page(&limited, None, "Plan.md".into())
        .err()
        .unwrap();
    json!({ "sent": sent, "results": results, "denied": denied })
}

fn lost_creation(hello: &ServerHello) -> Value {
    use svode_client::outcomes::{self, Mode};
    use svode_protocol::{OperationKey, RuntimeError, routing::operations};

    let project = ProjectAddress {
        machine_id: hello.machine.id,
        project_id: "A".into(),
    };
    let address = RequestAddress::Space {
        project: project.clone(),
        space_id: Some("notes".into()),
    };
    let mut session = Session::default();
    session.install(&project, hello).unwrap();
    let mut sent = vec![];
    let mut transport = |frame| {
        let bytes = encode_frame(&frame).unwrap();
        let Decode::Complete {
            value: Frame::Json(message),
            ..
        } = decode_frame(&bytes).unwrap()
        else {
            panic!()
        };
        let request: ClientMessage = decode_control(message).unwrap();
        sent.push(json!(request));
    };
    let route = operations::create_page;
    let params = json!({"title":"Once","parentPath":null})
        .as_object()
        .unwrap()
        .clone();
    let key = outcomes::key_for(route, &params, || OperationKey {
        instance_id: hello.instance_id,
        key: Uuid::from_u128(42),
    })
    .unwrap();
    let mut calls = Requests::new(hello.instance_id);
    let id = calls.reserve(key).unwrap();
    let Call::Inline(frame) =
        prepare_call(id, address.clone(), route.name.into(), params, key).unwrap()
    else {
        panic!()
    };
    calls.sent(id, None).unwrap();
    transport(frame);
    // The owner accepted this one request. Close before returning its reply.
    session.retire();
    let pending = calls.close().next().unwrap();
    let Err(RuntimeError::CreationOutcomeUnknown { key }) =
        outcomes::interrupted(route, pending, None, true)
    else {
        panic!()
    };
    session.install(&project, hello).unwrap();
    let mut calls = Requests::new(hello.instance_id);
    let mut results = Vec::new();
    for reply in [
        Reply::Error {
            error: RuntimeError::AddressDenied,
        },
        Reply::Ok {
            value: json!({"status":"running"}),
        },
        Reply::Ok {
            value: json!({"status":"completed","value":{"path":"Once.md"}}),
        },
    ] {
        let read = session
            .read_outcome(hello, &address, route.name, key)
            .unwrap();
        let id = calls.reserve(read.delivery).unwrap();
        calls.sent(id, None).unwrap();
        transport(
            control_frame(&ClientMessage::OperationOutcome {
                id,
                address: read.address,
                operation: read.operation.into(),
                key: read.key,
            })
            .unwrap(),
        );
        let reply = ServerMessage::Reply {
            id,
            instance_id: hello.instance_id,
            outcome: reply,
        };
        let bytes = encode_frame(&control_frame(&reply).unwrap()).unwrap();
        let Decode::Complete {
            value: Frame::Json(message),
            ..
        } = decode_frame(&bytes).unwrap()
        else {
            panic!()
        };
        let Delivery::Complete { waiter, reply } =
            calls.receive(decode_control(message).unwrap()).unwrap()
        else {
            panic!()
        };
        let result = match reply {
            Reply::Ok { value } => Some(serde_json::from_value(value).unwrap()),
            Reply::Error { .. } => None,
            _ => panic!(),
        };
        results.push(
            session
                .deliver(waiter, Ok(Mode::Explicit.observe(result)))
                .unwrap(),
        );
    }
    let mut replacement = welcome(Projection::Interface);
    replacement.instance_id = Uuid::from_u128(999);
    session.install(&project, &replacement).unwrap();
    let changed = session
        .read_outcome(&replacement, &address, route.name, key)
        .err()
        .unwrap();
    json!({"sent":sent,"results":results,"changed":changed})
}

fn requests(instance: Uuid) -> Value {
    let mut calls = Requests::new(instance);
    let first = calls.reserve("first").unwrap();
    let second = calls.reserve("second").unwrap();
    calls.sent(first, None).unwrap();
    calls.sent(second, None).unwrap();
    assert!(matches!(
        calls.receive(ServerMessage::Reply {
            id: first,
            instance_id: Uuid::nil(),
            outcome: Reply::Cancelled
        }),
        Ok(Delivery::Stale)
    ));
    let cancel = calls.cancel(first).unwrap();
    assert!(calls.cancel(first).is_none());
    let deliveries = [second, first].map(|id| {
        let reply = Reply::Ok { value: json!(id) };
        let Delivery::Complete { waiter, reply } = calls
            .receive(ServerMessage::Reply {
                id,
                instance_id: instance,
                outcome: reply,
            })
            .unwrap()
        else {
            panic!("missing reply");
        };
        json!({ "waiter": waiter, "reply": reply })
    });
    assert_eq!(deliveries[0]["waiter"], "second");
    assert_eq!(deliveries[1]["waiter"], "first");
    let last = calls.reserve("interrupted").unwrap();
    calls.sent(last, None).unwrap();
    let closed = calls.close().collect::<Vec<_>>();
    assert_eq!(closed, ["interrupted"]);
    json!({ "cancel": encode_frame(&control_frame(&cancel).unwrap()).unwrap(), "deliveries": deliveries, "closed": closed })
}

fn transfers(offset: u64, length: u64) -> Value {
    // The source offset and total upload length are wide even though the
    // requested range and the first uploaded block both fit in one frame.
    let bytes = vec![0, 254, 31, 255];
    let request = open_stream(
        2,
        RequestAddress::Host,
        Capability::ContentSource,
        StreamQuery::ByteRange {
            object: "source".into(),
            offset,
            length: bytes.len() as u64,
        },
    )
    .unwrap();
    let range = encode_frame(&request).unwrap();
    let Decode::Complete {
        value: Frame::Json(message),
        ..
    } = decode_frame(&range).unwrap()
    else {
        panic!()
    };
    let ClientMessage::OpenStream {
        query:
            StreamQuery::ByteRange {
                offset: at,
                length: count,
                ..
            },
        ..
    } = decode_control(message).unwrap()
    else {
        panic!()
    };
    assert_eq!(at, offset);

    let mut windows = Windows::default();
    let stream_id = windows.offer(Some(length), ()).unwrap();
    let upload = Offer::Upload {
        address: RequestAddress::Host,
        capability: Capability::Attachments,
        object: "upload".into(),
    }
    .announce(3, Transfer { stream_id, length })
    .unwrap();
    let upload = encode_frame(&upload).unwrap();
    let Decode::Complete {
        value: Frame::Json(message),
        ..
    } = decode_frame(&upload).unwrap()
    else {
        panic!()
    };
    let ClientMessage::Upload { transfer, .. } = decode_control(message).unwrap() else {
        panic!()
    };
    assert_eq!(transfer.length, length);

    // Independent directions may use the same stream number.
    windows.accept(stream_id, Some(count), ()).unwrap();
    assert!(matches!(windows.read(stream_id), Ok(Read::Grant)));
    assert_eq!(windows.allowance(stream_id), Ok(Allowance::Wait));
    let credit = windows.next_credit().unwrap();
    windows.control(credit).unwrap();
    let block = windows.block(stream_id, bytes.clone()).unwrap().unwrap();
    let encoded = encode_frame(&block).unwrap();
    let Decode::Complete {
        value:
            Frame::Binary {
                stream_id,
                offset: relative,
                payload,
            },
        ..
    } = decode_frame(&encoded).unwrap()
    else {
        panic!()
    };
    assert_eq!(relative, 0);
    windows.push(stream_id, relative, payload).unwrap();
    let Read::Data(result, confirmation) = windows.read(stream_id).unwrap() else {
        panic!()
    };
    assert_eq!(result, bytes);
    assert!(windows.confirm(confirmation));
    let credit = windows.next_credit().unwrap();
    let cancel = windows.finish(stream_id, StreamEnd::Cancelled).unwrap();
    let stop = windows.stop(stream_id).unwrap();
    json!({ "offset": at.to_string(), "length": transfer.length.to_string(), "range": range,
        "upload": upload, "block": encoded, "bytes": result, "credit": credit, "cancel": cancel, "stop": stop })
}

fn positions(instance: Uuid, after: u64, chunk: usize) -> Value {
    // One delta is continuous, the next skips a position. A late record in
    // the same transport block must disappear with the original transfer.
    let capability = Capability::AgentSessions;
    let resume = ResumePosition::new(
        instance,
        RequestAddress::Host,
        capability,
        "activity".into(),
        after,
    );
    let mut follow = Follow::new(
        instance,
        RequestAddress::Host,
        capability,
        "activity".into(),
        Some(resume),
    );
    let delta = |position| PositionedItem::Delta {
        position,
        value: json!(position.to_string()),
    };
    let stream = |items: Vec<PositionedItem>| {
        items
            .into_iter()
            .flat_map(|item| encode_record(&item).unwrap())
            .collect::<Vec<_>>()
    };
    let first = stream(vec![delta(after + 1), delta(after + 3), delta(after + 2)]);
    let second = stream(vec![
        PositionedItem::Snapshot {
            position: after + 4,
            value: json!("snapshot"),
        },
        delta(after + 5),
    ]);
    let mut sources = [first.as_slice(), second.as_slice()].into_iter();
    let mut sent = Vec::new();
    let mut delivered = Vec::new();
    let budget = JsonBudget::default();
    loop {
        match follow.step() {
            Step::Open(open) => {
                let frame = open_stream(
                    sent.len() as u64 + 1,
                    open.address,
                    open.capability,
                    open.query,
                )
                .unwrap();
                sent.push(encode_frame(&frame).unwrap());
                follow.attach((sources.next().unwrap(), Record::default()));
            }
            Step::Read((bytes, record)) => {
                let item = if bytes.is_empty() {
                    record.finish().unwrap();
                    None
                } else {
                    let size = chunk.min(bytes.len());
                    let mut input = &bytes[..size];
                    let item = record.receive(&mut input, &budget).unwrap();
                    *bytes = &bytes[size - input.len()..];
                    if item.is_none() {
                        continue;
                    }
                    item
                };
                if let Some(item) = follow.receive(item).unwrap() {
                    delivered.push(item);
                }
            }
            Step::End => break,
        }
    }
    assert_eq!(sent.len(), 2);
    assert_eq!(delivered.len(), 3);
    assert!(matches!(delivered[1], PositionedItem::Snapshot { .. }));
    let resume = follow.resume_position().unwrap().position;
    assert_eq!(resume, after + 5);
    json!({ "sent": sent, "items": delivered, "after": resume.to_string() })
}

fn transcript(fragment: u64, offset: u64, length: u64) -> String {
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
    let hello: ServerHello = serde_json::from_value(cases[0]["result"]["hello"].clone()).unwrap();
    let instance = hello.instance_id;
    json!({
        "fragment": fragment.to_string(),
        "cases": cases,
        "pages": pages(&hello),
        "lost": lost_creation(&hello),
        "recovery": recovery(),
        "interests": interests(&hello),
        "workspace": workspace::exercise(hello,chunk),
        "requests": requests(instance),
        "transfers": transfers(offset, length),
        "positions": positions(instance, offset, chunk)
    })
    .to_string()
}

fn main() {
    for chunk in [1, 13, u64::MAX] {
        println!("{}", transcript(chunk, (1 << 53) + 1, (1 << 53) + 7));
    }
}

// This test-only export borrows the transcript until the next call. The JS
// caller passes i64 as BigInt and reads the returned UTF-8 bytes directly.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub extern "C" fn replay(fragment: u64, offset: u64, length: u64) -> u64 {
    use std::cell::RefCell;
    thread_local! { static OUTPUT: RefCell<String> = const { RefCell::new(String::new()) }; }
    OUTPUT.with_borrow_mut(|text| {
        *text = transcript(fragment, offset, length);
        ((text.len() as u64) << 32) | text.as_ptr() as u64
    })
}
