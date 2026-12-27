use std::{
    fs,
    future::{Future, pending},
    io,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll},
    time::{Duration, Instant},
};

mod agent_projection;
mod messages;
mod mutations;
mod request_frames;

use futures_util::future::BoxFuture;
use futures_util::stream::{self, FuturesUnordered, StreamExt};
use serde_json::json;
use sha2::{Digest, Sha256};
use svode_core::attachments::format::AttachmentAvailability;
use svode_core::page::identity::SourceShape;
use svode_core::project::registry;
use svode_core::runtime::identity::{CallerIdentity, DeviceIdentity};
use tokio::io::{BufStream, DuplexStream, ReadBuf, duplex};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use crate::attachments::{
    AttachmentItem, AttachmentKind, AttachmentOperations, AttachmentOwnerIdentity,
    AttachmentsSnapshot,
};
use crate::error::AppError;
use crate::signals::{AttachmentsInvalidation, AttachmentsInvalidationPayload, Signal};
use crate::subscriptions::SignalSubscriptions;
use crate::{AddressResolver, ChannelRegistry, attachments};
use svode_protocol::{Capability, ProjectAddress, Projection};

use super::*;
use svode_protocol::{
    ClientClass, ClientHello, ClientMessage, GENERATION, Generations, OperationKey,
    OperationOutcome, Reply, SUPPORTED_GENERATIONS, ServerHello, SignalNotification, StreamQuery,
    routing::names::READ_OWNER_PROFILE, stream::PositionedItem,
};

struct Fixture {
    _dir: tempfile::TempDir,
    runtime: Arc<RuntimeHost>,
    root: PathBuf,
    other: PathBuf,
    calls: AtomicUsize,
    admissions: AtomicUsize,
    signals: SignalSubscriptions,
    progressed: Arc<AtomicUsize>,
    source_dropped: Arc<AtomicUsize>,
    cancel_source: Arc<Notify>,
    finished_file: Arc<AtomicBool>,
    read_snapshot: Notify,
    return_snapshot: Notify,
    started_call: Notify,
    dropped_call: AtomicUsize,
}

impl Fixture {
    fn new() -> Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("project");
        let other = base.join("other");
        let config = dir.path().join("installation");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(root.join("generation"), "from-host").unwrap();
        registry::add(&config, "served", root.to_str().unwrap()).unwrap();
        registry::add(&config, "other", other.to_str().unwrap()).unwrap();
        Arc::new(Self {
            _dir: dir,
            runtime: Arc::new(RuntimeHost::open(&config).unwrap()),
            root,
            other,
            calls: AtomicUsize::new(0),
            admissions: AtomicUsize::new(0),
            signals: SignalSubscriptions::default(),
            progressed: Arc::default(),
            source_dropped: Arc::default(),
            cancel_source: Arc::default(),
            finished_file: Arc::default(),
            read_snapshot: Notify::new(),
            return_snapshot: Notify::new(),
            started_call: Notify::new(),
            dropped_call: AtomicUsize::new(0),
        })
    }

    fn registry(self: &Arc<Self>) -> ChannelRegistry {
        ChannelRegistry::new([attachments::Operation::bind_channel(self.clone()).unwrap()])
    }

    fn target(&self, id: &str) -> RequestAddress {
        RequestAddress::Project {
            project: self.runtime.local_project_address(id.into()),
        }
    }

    async fn serve(
        self: &Arc<Self>,
        io: DuplexStream,
        connection: &Connection,
    ) -> Result<(), ChannelError> {
        self.serve_resources(BufStream::new(io), connection).await
    }

    async fn serve_resources(
        self: &Arc<Self>,
        io: impl AsyncRead + AsyncWrite + Unpin,
        connection: &Connection,
    ) -> Result<(), ChannelError> {
        serve_channel(
            io,
            &self.runtime,
            connection,
            &self.registry(),
            "runtime-build",
            |caller, _, entry| {
                caller.identity() == self.runtime.identity().owner() && entry.id == "served"
            },
            ChannelResources {
                signals: Some(&self.signals),
                streams: Some(self.as_ref()),
                allow_owner_devices: false,
            },
        )
        .await
    }

    fn publish(&self) {
        self.signals
            .publish(&Signal::attachments(AttachmentsInvalidation {
                project_path: self.root.to_str().unwrap().into(),
                evidence: AttachmentsInvalidationPayload {
                    space_path: self.root.to_str().unwrap().into(),
                    owner_path: String::new(),
                    generation: 1,
                    changes: Vec::new(),
                },
            }));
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
        let mut items = Vec::new();
        let generation = match branch_path.as_deref() {
            Some("large") => "a".repeat(17 * 1024),
            Some("collection") => {
                items = (0..6000).map(collection_row).collect();
                "collection".into()
            }
            Some("snapshot") => {
                let value = fs::read_to_string(self.root.join("generation"))?;
                self.read_snapshot.notify_one();
                self.return_snapshot.notified().await;
                value
            }
            Some("blocked") => {
                let _guard = CountDrop(&self.dropped_call);
                self.started_call.notify_one();
                pending().await
            }
            Some(value) => value.to_owned(),
            None => fs::read_to_string(Path::new(&project_path).join("generation"))?,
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
            items,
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
async fn owner_device_identity_is_used_for_operation_admission() {
    let fixture = Fixture::new();
    let local = fixture.runtime.embedded_connection();
    for name in ["Notebook", "Workstation"] {
        let device = DeviceIdentity {
            id: Uuid::new_v4(),
            name: name.into(),
        };
        let expected = CallerIdentity {
            device_id: device.id,
            ..local.identity()
        };
        let (server, client) = duplex(83);
        let serving = serve_channel_with_registry(
            BufStream::new(server),
            &fixture.runtime,
            &local,
            |_, owner| {
                fixture
                    .registry()
                    .with_owner_profile(fixture.runtime.clone(), owner.unwrap())
            },
            "runtime-build",
            |caller, _, entry| {
                caller.identity() == expected
                    && caller.author_source() == crate::AuthorSource::ParticipantProfile
                    && entry.id == "served"
            },
            ChannelResources {
                allow_owner_devices: true,
                ..ChannelResources::default()
            },
        );
        let (served, ()) = tokio::join!(serving, async {
            let client = ChannelClient::connect_owner(
                BufStream::new(client),
                hello(SUPPORTED_GENERATIONS),
                device,
                Some(fixture.runtime.identity().machine.id),
            )
            .await
            .unwrap();
            let response = client
                .call(fixture.target("served"), "attachments_list", Map::new())
                .await
                .unwrap();
            assert_eq!(response["generation"], "from-host");
            client.close().await.unwrap();
        });
        served.unwrap();
    }
}

#[tokio::test]
async fn owner_profile_readback_and_edits_are_host_scoped() {
    use svode_core::runtime::identity::{ParticipantProfile, ProfileMutation};

    let fixture = Fixture::new();
    let local = fixture.runtime.embedded_connection();
    assert_eq!(local.author_source(), crate::AuthorSource::GitConfig);
    let (server1, client1) = duplex(1024);
    let (server2, client2) = duplex(1024);
    let serve = |server| {
        serve_channel_with_registry(
            BufStream::new(server),
            &fixture.runtime,
            &local,
            |_, owner| {
                fixture
                    .registry()
                    .with_owner_profile(fixture.runtime.clone(), owner.unwrap())
            },
            "runtime-build",
            |_, _, _| true,
            ChannelResources {
                allow_owner_devices: true,
                ..ChannelResources::default()
            },
        )
    };
    let (a, b, ()) = tokio::join!(serve(server1), serve(server2), async {
        let machine = Some(fixture.runtime.identity().machine.id);
        let device = |name: &str| DeviceIdentity {
            id: Uuid::new_v4(),
            name: name.into(),
        };
        let first = ChannelClient::connect_owner(
            BufStream::new(client1),
            hello(SUPPORTED_GENERATIONS),
            device("first"),
            machine,
        )
        .await
        .unwrap();
        let second = ChannelClient::connect_owner(
            BufStream::new(client2),
            hello(SUPPORTED_GENERATIONS),
            device("second"),
            machine,
        )
        .await
        .unwrap();
        let initial = ParticipantProfile {
            name: "Initial".into(),
            email: "initial@example.test".into(),
        };
        first.confirm_owner_profile(&initial).await.unwrap();
        let baseline = second.read_owner_profile().await.unwrap();
        assert_eq!(baseline.profile, Some(initial.clone()));
        assert_eq!(baseline.participant_id, first.hello().caller.participant_id);
        let proposed = ParticipantProfile {
            name: "Updated".into(),
            email: "updated@example.test".into(),
        };
        let ProfileMutation::Saved { canonical } = first
            .update_owner_profile(baseline.revision, &proposed)
            .await
            .unwrap()
        else {
            panic!("expected edit")
        };
        assert_eq!(canonical.profile, Some(proposed));
        assert_eq!(second.read_owner_profile().await.unwrap(), canonical);
        assert_eq!(
            second
                .update_owner_profile(baseline.revision, &initial)
                .await
                .unwrap(),
            ProfileMutation::Conflict {
                canonical: canonical.clone()
            }
        );
        assert!(
            second
                .call(
                    RequestAddress::Host,
                    "read_owner_profile",
                    object(json!({"participantId": Uuid::new_v4()}))
                )
                .await
                .is_err()
        );
        assert!(
            second
                .call(fixture.target("served"), "read_owner_profile", Map::new())
                .await
                .is_err()
        );
        assert_eq!(fixture.runtime.caller_author_profile(&local).unwrap(), None);
        let remote = Connection::authenticated_owner_device(
            svode_protocol::Projection::Interface,
            second.caller_identity(),
        );
        assert_eq!(
            fixture.runtime.caller_author_profile(&remote).unwrap(),
            Some(canonical)
        );
        first.close().await.unwrap();
        second.close().await.unwrap();
    });
    a.unwrap();
    b.unwrap();
}

#[tokio::test]
async fn owner_device_handshake_cannot_rebind_another_authenticated_participant() {
    let fixture = Fixture::new();
    let other = Connection::authenticated(
        Projection::Interface,
        CallerIdentity {
            participant_id: Uuid::new_v4(),
            device_id: Uuid::new_v4(),
        },
    );
    let (server, client) = duplex(83);
    let serving = serve_channel_with_registry(
        BufStream::new(server),
        &fixture.runtime,
        &other,
        |_, _| -> ChannelRegistry { panic!("a rejected hello must not get a registry") },
        "runtime-build",
        |_, _, _| false,
        ChannelResources {
            allow_owner_devices: true,
            ..ChannelResources::default()
        },
    );
    let identity_file = fixture.runtime.config_dir().join("runtime-identity.json");
    let before = fs::read(&identity_file).unwrap();
    let (served, result) = tokio::join!(
        serving,
        ChannelClient::connect_owner(
            BufStream::new(client),
            hello(SUPPORTED_GENERATIONS),
            DeviceIdentity {
                id: Uuid::new_v4(),
                name: "Notebook".into()
            },
            None,
        )
    );
    served.unwrap();
    assert!(matches!(
        result,
        Err(ChannelError::Rejected(Rejection::OwnerIdentityUnavailable))
    ));
    assert_eq!(fs::read(identity_file).unwrap(), before);
}

#[tokio::test]
async fn handshake_and_registry_replies_roundtrip_on_the_same_channel() {
    let fixture = Fixture::new();
    let identity = fixture.runtime.identity();
    let connection = fixture.runtime.embedded_connection();
    let (server, client) = duplex(83);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let client = ChannelClient::connect(
            BufStream::new(client),
            hello(Generations { min: 0, max: 3 }),
        )
        .await
        .unwrap();
        let welcome = client.hello();
        assert_eq!(welcome.generation, GENERATION);
        assert_eq!(welcome.machine, super::identity::machine(&identity.machine));
        assert_eq!(welcome.instance_id, identity.instance_id);
        assert_eq!(welcome.caller, super::identity::caller(identity.owner()));
        assert_eq!(welcome.projection, Projection::Interface);
        assert_eq!(welcome.build, "runtime-build");
        assert_eq!(welcome.capabilities, [Capability::Attachments]);
        assert_eq!(client.owner_profile_at_handshake(), None);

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

        let large = client
            .call(
                address.clone(),
                "attachments_list",
                object(json!({"branchPath": "large"})),
            )
            .await
            .unwrap();
        assert_eq!(large["generation"].as_str().unwrap().len(), 17 * 1024);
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
        "capabilities": ["new_in_generation_1", "attachments", "app_manifest"],
        "projection": "interface",
        "caller": { "participantId": Uuid::new_v4(), "deviceId": Uuid::new_v4() },
    }))
    .unwrap();
    let ServerMessage::Welcome(hello) = welcome else {
        panic!("expected a runtime welcome");
    };
    assert_eq!(
        hello.capabilities,
        [Capability::Attachments, Capability::AppManifest]
    );
}

#[tokio::test]
async fn negotiated_scope_and_capabilities_cannot_be_overridden_by_requests() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let (server, client) = duplex(256);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let client = ChannelClient::connect(client, hello(SUPPORTED_GENERATIONS))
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
        let client = ChannelClient::connect_endpoint(
            client,
            hello(SUPPORTED_GENERATIONS),
            svode_client::Endpoint::Agent(None),
        )
        .await
        .unwrap();
        assert_eq!(client.hello().projection, Projection::Agent);
        assert_eq!(client.caller_identity(), caller);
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
async fn stale_instance_replies_are_discarded_and_current_replies_match_request_id() {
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
                    machine: super::identity::machine(&identity.machine),
                    instance_id: identity.instance_id,
                    build: "test-runtime".into(),
                    capabilities: vec![Capability::Attachments],
                    projection: Projection::Interface,
                    caller: super::identity::caller(identity.owner()),
                }),
            )
            .await
            .unwrap();
            let Some(ClientMessage::Request { id, .. }) = read_control(&mut server).await.unwrap()
            else {
                panic!("expected a registry request");
            };
            for (instance_id, value) in
                [(Uuid::new_v4(), "stale"), (identity.instance_id, "current")]
            {
                write_control(
                    &mut server,
                    &ServerMessage::Reply {
                        id,
                        instance_id,
                        outcome: Reply::Ok {
                            value: json!(value),
                        },
                    },
                )
                .await
                .unwrap();
            }
            let Some(ClientMessage::Request { id, .. }) = read_control(&mut server).await.unwrap()
            else {
                panic!("expected the next registry request");
            };
            write_control(
                &mut server,
                &ServerMessage::Reply {
                    id: id + 1,
                    instance_id: identity.instance_id,
                    outcome: Reply::Ok { value: Value::Null },
                },
            )
            .await
            .unwrap();
            assert!(read_frame(&mut server).await.unwrap().is_none());
        },
        async {
            let client = ChannelClient::connect(client, hello(SUPPORTED_GENERATIONS))
                .await
                .unwrap();
            let address = fixture.target("served");
            assert_eq!(
                client
                    .call(address.clone(), "attachments_list", Map::new())
                    .await
                    .unwrap(),
                "current"
            );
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

const FILE_LEN: usize = 50_000_000;
const WINDOW: usize = 1024 * 1024;
const ATTACHMENTS: Capability = Capability::Attachments;

struct CountDrop<'a>(&'a AtomicUsize);

impl Drop for CountDrop<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn collection_row(id: usize) -> AttachmentItem {
    let path = format!("Collection/Row {id}.md");
    AttachmentItem {
        key: id.to_string(),
        path: path.clone(),
        source_shape: SourceShape::File,
        kind: AttachmentKind::Page,
        content_path: Some(path.clone()),
        owner_path: Some("Collection".into()),
        source_path: path,
        has_app: false,
        has_children: false,
        icon: None,
        format: "markdown".into(),
        availability: AttachmentAvailability::Available,
        display_name: format!("Row {id}"),
        modified: "2026-11-27".into(),
        size_bytes: Some(128),
    }
}

struct FileFixture {
    offset: usize,
    length: usize,
    progress: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
    pacing: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl AsyncRead for FileFixture {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let size = buffer.remaining().min(self.length - self.offset);
        if size == 0 {
            return Poll::Ready(Ok(()));
        }
        if let Some(timer) = &mut self.pacing {
            if timer.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            let interval =
                Duration::from_nanos((size as u64 * 1_000_000_000) / (8 * WINDOW as u64));
            timer.as_mut().reset(tokio::time::Instant::now() + interval);
        }
        for (index, byte) in buffer.initialize_unfilled_to(size).iter_mut().enumerate() {
            *byte = file_byte(self.offset + index);
        }
        buffer.advance(size);
        self.offset += size;
        self.progress.store(self.offset, Ordering::Relaxed);
        Poll::Ready(Ok(()))
    }
}

impl Drop for FileFixture {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

fn file_byte(index: usize) -> u8 {
    (index % 251) as u8
}

fn item(position: u64, initial: bool) -> PositionedItem {
    let value = json!({ "text": format!("item {position}") });
    if initial {
        PositionedItem::Snapshot { position, value }
    } else {
        PositionedItem::Delta { position, value }
    }
}

impl ChannelStreamProvider for Fixture {
    fn open<'a>(
        &'a self,
        caller: &'a Connection,
        target: &'a ResolvedAddress,
        capability: Capability,
        query: &'a StreamQuery,
    ) -> Pin<Box<dyn Future<Output = Result<StreamSource, RuntimeError>> + Send + 'a>> {
        Box::pin(async move {
            assert_eq!(caller.identity(), self.runtime.identity().owner());
            assert!(matches!(target, ResolvedAddress::Project(path) if path == &self.root));
            assert_eq!(capability, ATTACHMENTS);
            match query {
                StreamQuery::Bytes { object } => {
                    let length = match object.as_str() {
                        "file" | "paced-file" | "cancelled-file" => FILE_LEN,
                        "short" => 4096,
                        _ => return Err(RuntimeError::AddressDenied),
                    };
                    let source = StreamSource::bytes(
                        FileFixture {
                            offset: 0,
                            length,
                            progress: self.progressed.clone(),
                            dropped: self.source_dropped.clone(),
                            pacing: (object == "paced-file")
                                .then(|| Box::pin(sleep(Duration::ZERO))),
                        },
                        Some(length as u64),
                    );
                    if object == "cancelled-file" {
                        let cancellation = self.cancel_source.clone();
                        Ok(source.with_cancellation(async move {
                            cancellation.notified().await;
                            StreamEnd::Cancelled
                        }))
                    } else {
                        Ok(source)
                    }
                }
                StreamQuery::ByteRange { .. } | StreamQuery::WebResource { .. } => {
                    Err(RuntimeError::AddressDenied)
                }
                StreamQuery::Positioned { object, after } => match object.as_str() {
                    "activity" => {
                        let done = self.finished_file.clone();
                        Ok(StreamSource::positioned(stream::unfold(
                            (0, done),
                            |(position, done)| async move {
                                if position > 0 {
                                    sleep(Duration::from_millis(20)).await;
                                }
                                if done.load(Ordering::Relaxed) {
                                    return None;
                                }
                                Some((item(position, position == 0), (position + 1, done)))
                            },
                        )))
                    }
                    "gap" => {
                        let items = if let Some(after) = after {
                            vec![item(after + 2, false)]
                        } else {
                            vec![item(12, true), item(13, false)]
                        };
                        Ok(StreamSource::positioned(stream::iter(items)))
                    }
                    "resume" | "another-session" => {
                        let start = after.map_or(12, |position| position + 1);
                        Ok(StreamSource::positioned(stream::iter([item(
                            start,
                            after.is_none(),
                        )])))
                    }
                    _ => Err(RuntimeError::AddressDenied),
                },
            }
        })
    }
}

async fn wait_until(condition: impl Fn() -> bool) {
    timeout(Duration::from_secs(3), async {
        while !condition() {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("expected connection resource state");
}

async fn short_call(
    client: &ChannelClient,
    address: &RequestAddress,
    text: &str,
) -> Result<Value, ChannelError> {
    client
        .call(
            address.clone(),
            "attachments_list",
            object(json!({"branchPath": text})),
        )
        .await
}

async fn workload(
    server_io: impl AsyncRead + AsyncWrite + Unpin,
    client_io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    paced: bool,
) {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let served = fixture.serve_resources(server_io, &connection);
    let interactions = async {
        let client = ChannelClient::connect(client_io, hello(SUPPORTED_GENERATIONS))
            .await
            .unwrap();
        let address = fixture.target("served");
        client
            .set_signal_interest(address.clone(), ATTACHMENTS, true)
            .await
            .unwrap();
        let file_name = if paced { "paced-file" } else { "file" };
        let mut file = client
            .open_bytes(address.clone(), ATTACHMENTS, file_name.into())
            .await
            .unwrap();
        assert_eq!(file.length(), Some(FILE_LEN as u64));
        let first = file.read_unconfirmed().await.unwrap().unwrap();
        assert!(!first.0.is_empty());
        let input_calls = AtomicUsize::new(0);
        let saves = AtomicUsize::new(0);
        let file_transfer = async {
            wait_until(|| fixture.progressed.load(Ordering::Relaxed) >= WINDOW).await;
            sleep(Duration::from_millis(500)).await;
            assert_eq!(fixture.progressed.load(Ordering::Relaxed), WINDOW);
            assert!(input_calls.load(Ordering::Relaxed) > 0);
            assert!(saves.load(Ordering::Relaxed) > 0);
            let mut offset = 0;
            let mut sha = Sha256::new();
            let mut delayed = FuturesUnordered::<BoxFuture<'_, ByteConfirmation>>::new();
            let mut pending = Some(first);
            loop {
                if let Some((data, confirmation)) = pending.take() {
                    sha.update(&data);
                    offset += data.len();
                    if paced {
                        delayed.push(Box::pin(async move {
                            sleep(Duration::from_millis(80)).await;
                            confirmation
                        }));
                    } else {
                        confirmation.confirm();
                    }
                }
                tokio::select! {
                    Some(confirmation) = delayed.next() => confirmation.confirm(),
                    block = file.read_unconfirmed() => {
                        match block.unwrap() {
                            Some(chunk) => pending = Some(chunk),
                            None => break,
                        }
                    }
                }
            }
            assert_eq!(offset, FILE_LEN);
            assert_eq!(
                format!("{:x}", sha.finalize()),
                "ac133d1cddbbf3141b9272ab8e4bd153fa3142187b11746db5df561fca4e0056"
            );
            drop(file);
            fixture.finished_file.store(true, Ordering::Relaxed);
        };
        let input = async {
            let mut clock = tokio::time::interval(Duration::from_millis(30));
            let mut timings = Vec::new();
            while !fixture.finished_file.load(Ordering::Relaxed) {
                clock.tick().await;
                let input = format!("input {}", timings.len());
                let started = Instant::now();
                assert_eq!(
                    short_call(&client, &address, &input).await.unwrap()["generation"],
                    input
                );
                timings.push(started.elapsed());
                input_calls.fetch_add(1, Ordering::Relaxed);
            }
            timings
        };
        let autosave = async {
            let mut clock = tokio::time::interval(Duration::from_millis(150));
            let mut timings = Vec::new();
            while !fixture.finished_file.load(Ordering::Relaxed) {
                clock.tick().await;
                let body = format!("save {} {}", timings.len(), "x".repeat(2 * 1024));
                let started = Instant::now();
                assert_eq!(
                    short_call(&client, &address, &body).await.unwrap()["generation"],
                    body
                );
                timings.push(started.elapsed());
                saves.fetch_add(1, Ordering::Relaxed);
            }
            timings
        };
        let collection = async {
            let started = Instant::now();
            let collection = short_call(&client, &address, "collection").await.unwrap();
            let rows = collection["items"].as_array().unwrap();
            assert_eq!(rows.len(), 6000);
            for (index, item) in rows.iter().enumerate() {
                assert_eq!(item["key"], index.to_string());
            }
            started.elapsed()
        };
        let large_roundtrip = async {
            let large = "X♥".repeat(20_000);
            assert_eq!(
                short_call(&client, &address, &large).await.unwrap()["generation"],
                large
            );
        };
        let activity = async {
            let mut stream = client
                .follow(address.clone(), ATTACHMENTS, "activity".into(), None)
                .await
                .unwrap();
            let mut expected = 0;
            while let Some(event) = stream.next().await.unwrap() {
                let position = match event {
                    PositionedItem::Snapshot { position, .. } if expected == 0 => position,
                    PositionedItem::Delta { position, .. } if expected > 0 => position,
                    event => panic!("unexpected activity {event:?}"),
                };
                assert_eq!(position, expected);
                expected += 1;
            }
            assert!(expected >= 2);
            expected
        };
        let signals = async {
            let snapshot = short_call(&client, &address, "snapshot");
            let update = async {
                fixture.read_snapshot.notified().await;
                fs::write(fixture.root.join("generation"), "changed-after-snapshot").unwrap();
                fixture.publish();
                fixture.return_snapshot.notify_one();
            };
            let (snapshot, ()) = tokio::join!(snapshot, update);
            assert_eq!(snapshot.unwrap()["generation"], "from-host");
            assert!(matches!(
                client.next_signal().await.unwrap(),
                SignalNotification::Changed {
                    address: actual,
                    name,
                    evidence,
                } if actual == address && name == "attachments:invalidated" &&
                    evidence == json!({"ownerPath":"","generation":1,"changes":[]})
            ));
            assert_eq!(
                client
                    .call(address.clone(), "attachments_list", Map::new())
                    .await
                    .unwrap()["generation"],
                "changed-after-snapshot"
            );
        };
        let started = Instant::now();
        let ((), input_times, save_times, collection, (), activity, ()) = tokio::join!(
            file_transfer,
            input,
            autosave,
            collection,
            large_roundtrip,
            activity,
            signals
        );
        let p95 = |mut timings: Vec<Duration>| {
            timings.sort();
            timings[(timings.len() * 95).div_ceil(100) - 1]
        };
        eprintln!(
            "50 MB paced={paced}, elapsed {:?}, collection {collection:?}, activity {activity}, input p95 {:?}, save p95 {:?}",
            started.elapsed(),
            p95(input_times),
            p95(save_times),
        );
        client.close().await.unwrap();
    };
    let (served, ()) = timeout(Duration::from_secs(40), async {
        tokio::join!(served, interactions)
    })
    .await
    .expect("multiplexed file and requests must finish");
    served.unwrap();
    assert_eq!(fixture.source_dropped.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.signals.connection_count(), 0);
}

#[tokio::test]
async fn paused_fifty_megabyte_transfer_does_not_delay_other_work() {
    let (server, client) = duplex(16 * 1024);
    workload(BufStream::new(server), BufStream::new(client), false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn same_load_crosses_raw_child_stdio_pipes() {
    use std::process::Stdio;
    use tokio::process::Command;

    let mut to_server = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut to_client = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let server = tokio::io::join(
        to_server.stdout.take().unwrap(),
        to_client.stdin.take().unwrap(),
    );
    let client = tokio::io::join(
        to_client.stdout.take().unwrap(),
        to_server.stdin.take().unwrap(),
    );
    workload(server, client, true).await;
    assert!(to_server.wait().await.unwrap().success());
    assert!(to_client.wait().await.unwrap().success());
}

#[tokio::test]
async fn resume_is_scoped_to_instance_and_a_position_gap_gets_a_snapshot() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let (server, io) = duplex(127);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let client = ChannelClient::connect(io, hello(SUPPORTED_GENERATIONS))
            .await
            .unwrap();
        let address = fixture.target("served");
        let saved = ResumePosition {
            instance_id: client.hello().instance_id,
            position: 8,
            address: address.clone(),
            capability: ATTACHMENTS,
            object: "resume".into(),
        };
        let mut replay = client
            .follow(
                address.clone(),
                ATTACHMENTS,
                "resume".into(),
                Some(saved.clone()),
            )
            .await
            .unwrap();
        assert!(matches!(
            replay.next().await.unwrap(),
            Some(PositionedItem::Delta { position: 9, .. })
        ));
        assert_eq!(replay.resume_position().unwrap().position, 9);
        drop(replay);
        let mut different = client
            .follow(
                address.clone(),
                ATTACHMENTS,
                "another-session".into(),
                Some(saved.clone()),
            )
            .await
            .unwrap();
        assert!(matches!(
            different.next().await.unwrap(),
            Some(PositionedItem::Snapshot { position: 12, .. })
        ));
        drop(different);
        let mut gap = client
            .follow(
                address.clone(),
                ATTACHMENTS,
                "gap".into(),
                Some(ResumePosition {
                    object: "gap".into(),
                    ..saved.clone()
                }),
            )
            .await
            .unwrap();
        assert!(matches!(
            gap.next().await.unwrap(),
            Some(PositionedItem::Snapshot { position: 12, .. })
        ));
        assert!(matches!(
            gap.next().await.unwrap(),
            Some(PositionedItem::Delta { position: 13, .. })
        ));
        drop(gap);
        let obsolete = ResumePosition {
            instance_id: Uuid::new_v4(),
            ..saved
        };
        let mut restarted = client
            .follow(address, ATTACHMENTS, "resume".into(), Some(obsolete))
            .await
            .unwrap();
        assert!(matches!(
            restarted.next().await.unwrap(),
            Some(PositionedItem::Snapshot { position: 12, .. })
        ));
        assert!(restarted.next().await.unwrap().is_none());
        drop(restarted);
        client.close().await.unwrap();
    });
    served.unwrap();
}

#[tokio::test]
async fn cancel_reports_the_request_outcome_and_retires_stream_and_interest_owners() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let (server, io) = duplex(211);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let client = ChannelClient::connect(io, hello(SUPPORTED_GENERATIONS))
            .await
            .unwrap();
        let address = fixture.target("served");
        client
            .set_signal_interest(address.clone(), ATTACHMENTS, true)
            .await
            .unwrap();
        assert_eq!(fixture.signals.connection_count(), 1);
        let cancelled = client
            .call_cancellable(
                address.clone(),
                "attachments_list",
                object(json!({"branchPath": "blocked"})),
                fixture.started_call.notified(),
            )
            .await;
        assert!(matches!(cancelled, Err(ChannelError::Cancelled)));
        assert_eq!(fixture.dropped_call.load(Ordering::Relaxed), 1);
        let mut file = client
            .open_bytes(address.clone(), ATTACHMENTS, "file".into())
            .await
            .unwrap();
        assert!(file.read().await.unwrap().is_some());
        drop(file);
        wait_until(|| fixture.source_dropped.load(Ordering::Relaxed) == 1).await;
        assert_eq!(
            short_call(&client, &address, "still-connected")
                .await
                .unwrap()["generation"],
            "still-connected"
        );
        let unconsumed = client
            .open_bytes(address, ATTACHMENTS, "file".into())
            .await
            .unwrap();
        drop(client);
        wait_until(|| fixture.source_dropped.load(Ordering::Relaxed) == 2).await;
        drop(unconsumed);
    });
    assert!(matches!(
        served,
        Ok(()) | Err(ChannelError::Frame(FrameError::Truncated))
    ));
    assert_eq!(fixture.signals.connection_count(), 0);
}

#[tokio::test]
async fn source_cancel_releases_reader_without_first_byte_credit() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let (server, io) = duplex(211);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let client = ChannelClient::connect(io, hello(SUPPORTED_GENERATIONS))
            .await
            .unwrap();
        let address = fixture.target("served");
        let mut stream = client
            .open_bytes(address.clone(), ATTACHMENTS, "cancelled-file".into())
            .await
            .unwrap();
        fixture.cancel_source.notify_one();
        // No read has granted the sender credit. The reader itself must be
        // dropped now, not after a future read or after disconnect.
        wait_until(|| fixture.source_dropped.load(Ordering::Relaxed) == 1).await;
        assert_eq!(fixture.progressed.load(Ordering::Relaxed), 0);
        assert!(matches!(
            stream.read().await,
            Err(ChannelError::StreamClosed(StreamEnd::Cancelled))
        ));
        drop(stream);
        assert_eq!(
            short_call(&client, &address, "still-connected")
                .await
                .unwrap()["generation"],
            "still-connected"
        );
        client.close().await.unwrap();
    });
    served.unwrap();
}

#[tokio::test]
async fn concurrent_stream_announcements_are_ordered_and_reusable() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let (server, io) = duplex(47);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let client = ChannelClient::connect(io, hello(SUPPORTED_GENERATIONS))
            .await
            .unwrap();
        let address = fixture.target("served");
        for _ in 0..3 {
            let read = || async {
                let mut file = client
                    .open_bytes(address.clone(), ATTACHMENTS, "short".into())
                    .await
                    .unwrap();
                let mut received = 0;
                while let Some(chunk) = file.read().await.unwrap() {
                    received += chunk.len();
                }
                assert_eq!(received, 4096);
            };
            tokio::join!(read(), read(), read());
        }
        client.close().await.unwrap();
    });
    served.unwrap();
    assert_eq!(fixture.source_dropped.load(Ordering::Relaxed), 9);
}

#[tokio::test]
async fn a_foreign_or_unserved_scope_cannot_install_interest_or_open_a_stream() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let (server, io) = duplex(89);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        let client = ChannelClient::connect(io, hello(SUPPORTED_GENERATIONS))
            .await
            .unwrap();
        for address in [
            fixture.target("other"),
            RequestAddress::Project {
                project: ProjectAddress {
                    machine_id: Uuid::new_v4(),
                    project_id: "served".into(),
                },
            },
        ] {
            assert!(matches!(
                client
                    .set_signal_interest(address.clone(), ATTACHMENTS, true)
                    .await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
            assert!(matches!(
                client.open_bytes(address, ATTACHMENTS, "file".into()).await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
        }
        assert!(matches!(
            client
                .set_signal_interest(fixture.target("served"), Capability::Pages, true)
                .await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
        ));
    });
    served.unwrap();
    assert_eq!(fixture.progressed.load(Ordering::Relaxed), 0);
    fixture.assert_no_dispatch();
}

async fn raw_hello(io: &mut DuplexStream) {
    write_control(io, &ClientMessage::Hello(hello(SUPPORTED_GENERATIONS)))
        .await
        .unwrap();
    assert!(matches!(
        read_control(io).await,
        Ok(Some(ServerMessage::Welcome(_)))
    ));
}

#[tokio::test]
async fn wrong_block_offset_fails_the_connection_without_invoking_the_owner() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let (server, mut io) = duplex(211);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        raw_hello(&mut io).await;
        write_control(
            &mut io,
            &ClientMessage::StreamedRequest {
                id: 1,
                address: fixture.target("served"),
                operation: "attachments_list".into(),
                transfer: svode_protocol::Transfer {
                    stream_id: 1,
                    length: 90,
                },
                key: None,
            },
        )
        .await
        .unwrap();
        let credit: Value = read_control(&mut io).await.unwrap().unwrap();
        assert_eq!(
            credit,
            json!({ "type": "stream_credit", "stream_id": 1, "consumed": 0 })
        );
        write_frame(
            &mut io,
            &Frame::Binary {
                stream_id: 1,
                offset: 1,
                payload: vec![255],
            },
        )
        .await
        .unwrap();
        assert!(read_frame(&mut io).await.unwrap().is_none());
    });
    assert!(matches!(served, Err(ChannelError::InvalidFlow)));
    fixture.assert_no_dispatch();
}

#[tokio::test]
async fn repeated_credit_does_not_extend_the_window_and_unsent_bytes_cannot_be_acknowledged() {
    let fixture = Fixture::new();
    let connection = fixture.runtime.embedded_connection();
    let (server, mut io) = duplex(16 * 1024);
    let (served, ()) = tokio::join!(fixture.serve(server, &connection), async {
        raw_hello(&mut io).await;
        write_control(
            &mut io,
            &ClientMessage::OpenStream {
                id: 1,
                address: fixture.target("served"),
                capability: ATTACHMENTS,
                query: StreamQuery::Bytes {
                    object: "file".into(),
                },
            },
        )
        .await
        .unwrap();
        let reply: ServerMessage = read_control(&mut io).await.unwrap().unwrap();
        let ServerMessage::Reply {
            outcome: Reply::Stream { stream_id, .. },
            ..
        } = reply
        else {
            panic!("file stream")
        };
        let credit = json!({ "type": "stream_credit", "stream_id": stream_id, "consumed": 0 });
        write_control(&mut io, &credit).await.unwrap();
        write_control(&mut io, &credit).await.unwrap();
        let mut received = 0;
        while received < WINDOW {
            let Some(Frame::Binary {
                stream_id: stream,
                offset,
                payload,
            }) = read_frame(&mut io).await.unwrap()
            else {
                panic!("binary frame");
            };
            assert_eq!(stream, stream_id);
            assert_eq!(offset, received as u64);
            received += payload.len();
        }
        assert_eq!(received, WINDOW);
        write_control(&mut io, &credit).await.unwrap();
        // An inline control can still be sent and answered with the full
        // file window withheld and the duplicate acknowledgement in flight.
        write_control(
            &mut io,
            &ClientMessage::Request {
                id: 2,
                address: fixture.target("served"),
                operation: "attachments_list".into(),
                params: Map::new(),
                key: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_control(&mut io).await.unwrap(),
            Some(ServerMessage::Reply {
                id: 2,
                outcome: Reply::Ok { .. },
                ..
            }),
        ));
        assert_eq!(fixture.progressed.load(Ordering::Relaxed), WINDOW);
        write_control(
            &mut io,
            &json!({
                "type": "stream_credit",
                "stream_id": stream_id,
                "consumed": WINDOW + 1,
            }),
        )
        .await
        .unwrap();
        assert!(read_frame(&mut io).await.unwrap().is_none());
    });
    assert!(matches!(served, Err(ChannelError::InvalidFlow)));
    assert_eq!(fixture.source_dropped.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn a_slow_signal_sink_coalesces_overflow_to_one_refresh() {
    let queue = super::events::SignalQueue::default();
    for sequence in 0..100 {
        queue.push(SignalNotification::Changed {
            address: RequestAddress::Host,
            name: "changed".into(),
            evidence: json!(sequence),
        });
    }
    assert!(matches!(queue.next().await, SignalNotification::Refresh));
    assert!(
        timeout(Duration::from_millis(20), queue.next())
            .await
            .is_err()
    );
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn invocation_context_retains_only_the_original_weak_interface_acceptance() {
    let f = Fixture::new();
    let stream = Arc::new(());
    let accepted = Connection::accepted_local_interface(&f.runtime, &stream);
    let key = OperationKey {
        instance_id: f.runtime.identity().instance_id,
        key: Uuid::new_v4(),
    };
    let context = crate::ChannelCallContext::new(&accepted, RequestAddress::Host, Some(key));
    assert_eq!(context.key(), Some(key));
    assert!(matches!(context.target(), RequestAddress::Host));
    assert_eq!(context.caller().identity(), accepted.identity());
    assert!(context.caller().is_current_local_interface(&f.runtime));
    // Taking a publisher through one snapshot consumes the very same
    // accepting stamp, not a second Arc-local permission.
    assert!(accepted.take_local_active_publisher(&f.runtime).is_some());
    assert!(
        context
            .caller()
            .take_local_active_publisher(&f.runtime)
            .is_none()
    );
    drop(stream);
    assert!(!context.caller().is_current_local_interface(&f.runtime));
    assert!(!accepted.is_current_local_interface(&f.runtime));
}
