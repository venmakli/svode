use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::json;
use svode_core::project::registry;
use svode_core::runtime::identity::CallerIdentity;
use tokio::io::{BufStream, DuplexStream, duplex};
use uuid::Uuid;

use crate::attachments::{AttachmentOperations, AttachmentOwnerIdentity, AttachmentsSnapshot};
use crate::error::AppError;
use crate::identity::ProjectAddress;
use crate::{AddressResolver, Capability, Projection, attachments};

use super::*;

struct Fixture {
    _dir: tempfile::TempDir,
    runtime: Arc<RuntimeHost>,
    root: PathBuf,
    other: PathBuf,
    calls: AtomicUsize,
    admissions: AtomicUsize,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let other = dir.path().join("other");
        let config = dir.path().join("installation");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(root.join("generation"), "from-host").unwrap();
        registry::add(&config, "served", root.to_str().unwrap()).unwrap();
        registry::add(&config, "other", other.to_str().unwrap()).unwrap();
        Self {
            _dir: dir,
            runtime: Arc::new(RuntimeHost::open(&config).unwrap()),
            root,
            other,
            calls: AtomicUsize::new(0),
            admissions: AtomicUsize::new(0),
        }
    }

    fn registry(&self) -> ChannelRegistry<'_> {
        ChannelRegistry::new([attachments::Operation::bind_channel(self).unwrap()])
    }

    fn target(&self, id: &str) -> RequestAddress {
        RequestAddress::Project {
            project: self.runtime.local_project_address(id.into()),
        }
    }

    async fn serve(&self, io: DuplexStream, connection: &Connection) -> Result<(), ChannelError> {
        serve_channel(
            BufStream::new(io),
            &self.runtime,
            connection,
            &self.registry(),
            "runtime-build",
            |caller, _, entry| {
                caller.identity() == self.runtime.identity().owner() && entry.id == "served"
            },
        )
        .await
    }

    fn assert_no_dispatch(&self) {
        assert_eq!(self.admissions.load(Ordering::Relaxed), 0);
        assert_eq!(self.calls.load(Ordering::Relaxed), 0);
    }
}

impl AddressResolver for Fixture {
    async fn admit(&self, address: Address<'_>) -> Result<(), AppError> {
        self.admissions.fetch_add(1, Ordering::Relaxed);
        if matches!(address, Address::Project(path) if Path::new(path) == self.root) {
            Ok(())
        } else {
            Err(AppError::SpaceNotFound("wrong owner scope".into()))
        }
    }
}

impl AttachmentOperations for Fixture {
    async fn attachments_list(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: Option<String>,
        branch_path: Option<String>,
    ) -> Result<AttachmentsSnapshot, AppError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        assert_eq!(Path::new(&project_path), self.root);
        assert!(space_id.is_none());
        if let Some(path) = owner_path {
            return Err(AppError::FileNotFound(path));
        }
        let generation = match branch_path.as_deref() {
            Some("large") => "a".repeat(17 * 1024),
            _ => fs::read_to_string(Path::new(&project_path).join("generation"))?,
        };
        Ok(AttachmentsSnapshot {
            generation,
            owner: AttachmentOwnerIdentity {
                project_path: String::new(),
                space_id,
                space_path: String::new(),
                owner_path: String::new(),
                repository_path: String::new(),
            },
            items: Vec::new(),
            diagnostics: Vec::new(),
        })
    }
}

fn hello(generations: Generations) -> ClientHello {
    ClientHello {
        client_class: ClientClass::Desktop,
        build: "test-client".into(),
        generations,
    }
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[tokio::test]
async fn handshake_and_registry_replies_roundtrip_on_the_same_channel() {
    let fixture = Fixture::new();
    let identity = fixture.runtime.identity();
    let connection = fixture.runtime.embedded_connection();
    let (server, client) = duplex(83);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let mut client = ChannelClient::connect(
            BufStream::new(client),
            hello(Generations { min: 0, max: 3 }),
        )
        .await
        .unwrap();
        let welcome = client.hello();
        assert_eq!(welcome.generation, GENERATION);
        assert_eq!(welcome.machine, identity.machine);
        assert_eq!(welcome.instance_id, identity.instance_id);
        assert_eq!(welcome.caller, identity.owner());
        assert_eq!(welcome.projection, Projection::Interface);
        assert_eq!(welcome.build, "runtime-build");
        assert_eq!(welcome.capabilities, [Capability::Attachments]);

        let address = fixture.target("served");
        let response = client
            .call(address.clone(), "attachments_list", Map::new())
            .await
            .unwrap();
        assert_eq!(response["generation"], "from-host");

        let error = client
            .call(
                address.clone(),
                "attachments_list",
                object(json!({"ownerPath": "missing.md"})),
            )
            .await
            .unwrap_err();
        let ChannelError::Operation(error) = error else {
            panic!("expected the owner's operation error");
        };
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            serde_json::to_value(RuntimeError::from(AppError::FileNotFound(
                "missing.md".into()
            )))
            .unwrap(),
        );

        assert!(matches!(
            client
                .call(
                    address.clone(),
                    "attachments_list",
                    object(json!({"branchPath": "large"})),
                )
                .await,
            Err(ChannelError::Operation(
                RuntimeError::ControlMessageTooLarge
            ))
        ));
        assert_eq!(
            client
                .call(address, "attachments_list", Map::new())
                .await
                .unwrap()["generation"],
            "from-host"
        );
    });
    served.unwrap();
    assert_eq!(fixture.calls.load(Ordering::Relaxed), 4);
    assert_eq!(fixture.admissions.load(Ordering::Relaxed), 4);
}

#[test]
fn newly_advertised_capabilities_keep_the_known_groups_available() {
    let welcome: ServerMessage = serde_json::from_value(json!({
        "type": "welcome",
        "generation": 1,
        "machine": { "id": Uuid::new_v4(), "name": "fixture" },
        "instanceId": Uuid::new_v4(),
        "build": "runtime-build",
        "capabilities": ["new_in_generation_1", "attachments"],
        "projection": "interface",
        "caller": { "participantId": Uuid::new_v4(), "deviceId": Uuid::new_v4() },
    }))
    .unwrap();
    let ServerMessage::Welcome(hello) = welcome else {
        panic!("expected a runtime welcome");
    };
    assert_eq!(hello.capabilities, [Capability::Attachments]);
}

#[tokio::test]
async fn negotiated_scope_and_capabilities_cannot_be_overridden_by_requests() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let (server, client) = duplex(256);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let mut client = ChannelClient::connect(client, hello(SUPPORTED_GENERATIONS))
            .await
            .unwrap();
        let foreign = RequestAddress::Project {
            project: ProjectAddress {
                machine_id: Uuid::new_v4(),
                project_id: "served".into(),
            },
        };
        for address in [
            foreign,
            fixture.target("other"),
            fixture.target(fixture.other.to_str().unwrap()),
            RequestAddress::Host,
            RequestAddress::Space {
                project: fixture.runtime.local_project_address("served".into()),
                space_id: None,
            },
        ] {
            assert!(matches!(
                client.call(address, "attachments_list", Map::new()).await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
        }

        for path in [&fixture.root, &fixture.other] {
            assert!(matches!(
                client
                    .call(
                        fixture.target("served"),
                        "attachments_list",
                        object(json!({"projectPath": path})),
                    )
                    .await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
        }

        assert!(matches!(
            client
                .call(
                    fixture.target("served"),
                    "attachments_list",
                    object(json!({"participantId": Uuid::new_v4()})),
                )
                .await,
            Err(ChannelError::Operation(
                RuntimeError::InvalidParameters { .. }
            ))
        ));

        // A missing capability is decided before even the deliberately
        // invalid address and arguments are interpreted.
        assert!(matches!(
            client
                .call(RequestAddress::Host, "read_page", Map::new())
                .await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
        ));
    });
    served.unwrap();
    fixture.assert_no_dispatch();
}

#[tokio::test]
async fn hello_class_cannot_acquire_another_projection_or_participant() {
    let fixture = Fixture::new();
    let caller = CallerIdentity {
        participant_id: Uuid::new_v4(),
        device_id: Uuid::new_v4(),
    };
    let connection = Connection::authenticated(Projection::Agent, caller);
    let (server, client) = duplex(128);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let mut client = ChannelClient::connect(client, hello(SUPPORTED_GENERATIONS))
            .await
            .unwrap();
        assert_eq!(client.hello().projection, Projection::Agent);
        assert_eq!(client.hello().caller, caller);
        assert!(client.hello().capabilities.is_empty());
        assert!(matches!(
            client
                .call(fixture.target("served"), "attachments_list", Map::new())
                .await,
            Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
        ));
    });
    served.unwrap();
    fixture.assert_no_dispatch();
}

#[tokio::test]
async fn a_nonoverlapping_range_reports_both_versions_in_either_direction() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    for client_range in [
        Generations { min: 0, max: 0 },
        Generations { min: 2, max: 4 },
    ] {
        let (server, client) = duplex(256);
        let (served, result) = tokio::join!(
            fixture.serve(server, &connection),
            ChannelClient::connect(client, hello(client_range))
        );
        served.unwrap();
        let Err(ChannelError::Rejected(Rejection::IncompatibleGenerations { client, runtime })) =
            result
        else {
            panic!("hello with an unsupported range did not report both ranges");
        };
        assert_eq!(client, client_range);
        assert_eq!(runtime, SUPPORTED_GENERATIONS);
    }
    fixture.assert_no_dispatch();
}

#[tokio::test]
async fn requests_before_hello_and_wire_identity_overrides_are_rejected() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let request = json!({
        "type": "request",
        "id": 51,
        "operation": "attachments_list",
        "address": fixture.target("served"),
        "params": {},
    });
    let mut spoofed = object(request.clone());
    spoofed.insert("participantId".into(), json!(Uuid::new_v4()));
    spoofed.insert("projection".into(), json!("interface"));

    for (sent, expect, handshake) in [
        (object(request), Rejection::HandshakeRequired, false),
        (spoofed, Rejection::InvalidMessage, true),
        (
            object(json!({
                "type": "hello",
                "generations": { "min": 1, "max": 1 },
                "clientClass": "desktop",
                "build": "test-client",
                "caller": connection.identity(),
            })),
            Rejection::InvalidMessage,
            false,
        ),
    ] {
        let (server, mut client) = duplex(128);
        let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
            if handshake {
                write_control(
                    &mut client,
                    &ClientMessage::Hello(hello(SUPPORTED_GENERATIONS)),
                )
                .await
                .unwrap();
                assert!(matches!(
                    read_control(&mut client).await,
                    Ok(Some(ServerMessage::Welcome(_)))
                ));
            }
            write_frame(&mut client, &Frame::Json(sent)).await.unwrap();
            let reply: ServerMessage = read_control(&mut client).await.unwrap().unwrap();
            assert!(matches!(reply, ServerMessage::Rejected { error } if error == expect));
            assert!(read_frame(&mut client).await.unwrap().is_none());
        });
        served.unwrap();
    }
    fixture.assert_no_dispatch();
}

#[tokio::test]
async fn a_reply_with_another_request_id_discards_the_channel() {
    let fixture = Fixture::new();
    let (mut server, client) = duplex(256);
    let ((), ()) = tokio::join!(
        async {
            assert!(matches!(
                read_control(&mut server).await,
                Ok(Some(ClientMessage::Hello(_)))
            ));
            let identity = fixture.runtime.identity();
            write_control(
                &mut server,
                &ServerMessage::Welcome(ServerHello {
                    generation: GENERATION,
                    machine: identity.machine.clone(),
                    instance_id: identity.instance_id,
                    build: "test-runtime".into(),
                    capabilities: vec![Capability::Attachments],
                    projection: Projection::Interface,
                    caller: identity.owner(),
                }),
            )
            .await
            .unwrap();
            let Some(ClientMessage::Request { id, .. }) = read_control(&mut server).await.unwrap()
            else {
                panic!("expected a registry request");
            };
            write_control(
                &mut server,
                &ServerMessage::Reply {
                    id: id + 1,
                    outcome: Reply::Ok { value: Value::Null },
                },
            )
            .await
            .unwrap();
            assert!(read_frame(&mut server).await.unwrap().is_none());
        },
        async {
            let mut client = ChannelClient::connect(client, hello(SUPPORTED_GENERATIONS))
                .await
                .unwrap();
            let address = fixture.target("served");
            assert!(matches!(
                client
                    .call(address.clone(), "attachments_list", Map::new())
                    .await,
                Err(ChannelError::UnexpectedReply)
            ));
            assert!(matches!(
                client.call(address, "attachments_list", Map::new()).await,
                Err(ChannelError::Closed)
            ));
        },
    );
}
