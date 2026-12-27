//! A lost CAS reply through the same admission, interest and outcome rules
//! exercised by the Desktop copy fixture. Only the peer and byte I/O are fake.
use super::*;
use svode_client::{
    interests::{Change, Effect, Inbox},
    outcomes::{ReadBack, Submission},
    signals::{Route, route},
};
use svode_protocol::{SignalNotification, routing::operations};

struct Peer {
    fragment: usize,
    hello: ServerHello,
    project: ProjectAddress,
    page: Value,
    wire: Requests<()>,
    sent: Vec<Value>,
    inbox: Inbox,
}

impl Peer {
    fn receive(&mut self, message: ServerMessage) -> Delivery<()> {
        let wire = encode_frame(&control_frame(&message).unwrap()).unwrap();
        let mut bytes = vec![];
        for chunk in wire.chunks(self.fragment) {
            bytes.extend_from_slice(chunk);
            if let Decode::Complete {
                value: Frame::Json(frame),
                consumed,
            } = decode_frame(&bytes).unwrap()
            {
                assert_eq!(consumed, wire.len());
                return self.wire.receive(decode_control(frame).unwrap()).unwrap();
            }
        }
        panic!("missing frame")
    }

    fn send(&mut self, effect: Effect) -> Option<Value> {
        let id = self.wire.reserve(()).unwrap();
        let frame = match effect {
            Effect::Interest(address, capability, enabled) => {
                control_frame(&ClientMessage::Interest {
                    id,
                    address,
                    capability,
                    enabled,
                })
                .unwrap()
            }
            Effect::Call(address, operation, params) => {
                let Call::Inline(frame) =
                    prepare_call(id, address, operation.into(), params, None).unwrap()
                else {
                    panic!()
                };
                frame
            }
        };
        let bytes = encode_frame(&frame).unwrap();
        self.wire.sent(id, None).unwrap();
        let Decode::Complete {
            value: Frame::Json(message),
            ..
        } = decode_frame(&bytes).unwrap()
        else {
            panic!()
        };
        let request: ClientMessage = decode_control(message).unwrap();
        self.sent.push(json!(request));
        let reply = match request {
            ClientMessage::Interest { .. } => Value::Null,
            ClientMessage::Request {
                operation,
                address,
                params,
                ..
            } => match operation.as_str() {
                "read_page" => self.page.clone(),
                "write_page_body" => {
                    assert_eq!(params["sourceVersion"], self.page["source_version"]);
                    self.page = json!({"body":params["content"],"source_version":"2"});
                    assert_eq!(self.wire.close().count(), 1);
                    return None;
                }
                "watch_space" => {
                    let Delivery::Signal(event) = self.receive(ServerMessage::Signal {
                        event: SignalNotification::Changed {
                            address,
                            name: "file:changed".into(),
                            evidence: json!({"path":"Plan.md"}),
                        },
                    }) else {
                        panic!()
                    };
                    self.inbox.push(event);
                    Value::Null
                }
                "list_spaces" => json!([{"id":"same/child:space"}]),
                "unwatch_space" => Value::Null,
                _ => panic!(),
            },
            _ => panic!(),
        };
        let Delivery::Complete {
            reply: Reply::Ok { value },
            ..
        } = self.receive(ServerMessage::Reply {
            id,
            instance_id: self.hello.instance_id,
            outcome: Reply::Ok { value: reply },
        })
        else {
            panic!()
        };
        Some(value)
    }

    fn sync(&mut self, session: &mut Session, joining: bool) {
        let root = RequestAddress::Project {
            project: self.project.clone(),
        };
        let mut candidate = session.interests.candidate(joining);
        if joining {
            session
                .validate_project(&self.project, &self.hello)
                .unwrap();
        }
        for change in session
            .interests
            .changes(joining, root, &self.hello.capabilities, false)
        {
            let response = self.send(change.effect()).unwrap();
            if matches!(change, Change::Snapshot(_)) {
                assert_eq!(response[0]["id"], "same/child:space");
            }
            candidate.observe(joining, change, Ok(())).unwrap();
        }
        if joining {
            session.install(&self.project, &self.hello).unwrap();
        }
        session.interests.commit(candidate);
    }

    fn read(&mut self, session: &Session, space: Option<String>, path: &str) -> Value {
        let read = session.read_page(&self.hello, space, path.into()).unwrap();
        let result = self
            .send(Effect::Call(read.address, read.operation, read.params))
            .unwrap();
        session.deliver(read.delivery, Ok(result)).unwrap()
    }
}

pub(super) fn exercise(mut hello: ServerHello, fragment: usize) -> Value {
    hello.capabilities.push(Capability::ProjectDetails);
    let project = ProjectAddress {
        machine_id: hello.machine.id,
        project_id: "same/record".into(),
    };
    let space = Some("same/child:space".to_owned());
    let address = RequestAddress::Space {
        project: project.clone(),
        space_id: space.clone(),
    };
    let mut peer = Peer {
        fragment,
        project,
        wire: Requests::new(hello.instance_id),
        hello,
        page: json!({"body":"Source A","source_version":"1"}),
        sent: vec![],
        inbox: Inbox::default(),
    };
    let mut session = Session::default();
    peer.sync(&mut session, true);
    peer.sent.clear();

    session
        .interests
        .watch("issued".into(), Some((address.clone(), true)));
    peer.sync(&mut session, false);
    let snapshot = peer.read(&session, space, "Plan.md");
    let write = operations::write_page_body;
    let pending = session.begin_call(&peer.hello, &address, write).unwrap();
    let params =
        json!({"path":"Plan.md","sourceVersion":snapshot["source_version"],"content":"Saved A"})
            .as_object()
            .unwrap()
            .clone();
    let attempt =
        Submission::capture(write, &params, || panic!("a CAS does not allocate a key")).unwrap();
    assert!(
        peer.send(Effect::Call(address.clone(), write.name, params))
            .is_none()
    );
    let ReadBack::Body(body) = attempt.interrupted(true).unwrap() else {
        panic!()
    };
    session.retire();
    peer.inbox = Inbox::default();
    peer.wire = Requests::new(peer.hello.instance_id);
    peer.sync(&mut session, true);
    assert!(session.deliver(pending, Ok(())).is_err());
    let (space, path) = body.read(&address, &peer.project).unwrap();
    let saved = body.reconcile(&peer.read(&session, space, path)).unwrap();
    let event = peer.inbox.pop().unwrap();
    assert_eq!(
        route(&peer.project, false, true, &event),
        Some(Route::Space)
    );
    assert!(peer.inbox.pop().is_none());

    session.interests.watch("issued".into(), None);
    peer.sync(&mut session, false);
    assert!(
        !session
            .interests
            .confirmed()
            .contains(&address, Capability::Pages)
    );
    session.retire();
    assert_eq!(peer.wire.close().count(), 0);
    json!({"sent":peer.sent,"saved":saved,"event":event})
}
