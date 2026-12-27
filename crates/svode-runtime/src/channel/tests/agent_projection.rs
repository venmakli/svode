//! Prepared projection admission only. The fixture binds the real served
//! catalog filter, but its invocation seam cannot run a tool or open stores.

use super::*;
use crate::{
    ChannelCapability,
    lifecycle::{
        BootStart, Guarantees, HostCondition, Lifecycle, LoginSurvival, OwnerAction, RuntimeMode,
        Supervisor,
    },
};
use sqlx::SqlitePool;
use svode_core::{
    attachments::import::{LfsReadiness, ManagedImportDelivery},
    git::{
        access::RepositoryAccessSnapshot,
        state::GitRuntime,
        version_context::{VersionWork, project_contains},
    },
    index::IndexKey,
    routines::model::ResolvedRoutineOwner,
    space_config::{self, SpaceConfig},
};
use svode_protocol::routing::{Kind, Scope, names::STATUS_OPERATION};
use svode_tools::{
    catalog::{definitions, is_mutating_tool},
    dispatch::{requires_project, served_definitions},
    error::ToolError,
    host::{MutationRuntime, ReadRuntime, RoutineRunner, RoutineRuntime, ToolHost},
};

const DECLARED: &[&str] = &[
    "get_svode_guide",
    "list_spaces",
    "write_page",
    // The actual shared served filter rejects these without their required
    // host capabilities, even though serves_tool declares them.
    "create_project",
    "run_routine",
    "get_app_status",
    "not_an_actual_catalog_tool",
];

struct CatalogOnlyHost(&'static [&'static str]);

impl ToolHost for CatalogOnlyHost {
    fn version(&self) -> &str {
        "fixture"
    }

    fn serves_tool(&self, name: &str) -> bool {
        self.0.contains(&name)
    }

    async fn index_pool(&self, _: &IndexKey, _: &Path) -> Option<SqlitePool> {
        panic!("no index owner")
    }

    async fn repository_access(&self, _: &Path) -> Result<RepositoryAccessSnapshot, ToolError> {
        panic!("no repository owner")
    }

    async fn require_mutation_access(&self, _: &Path) -> Result<(), ToolError> {
        panic!("no mutation owner")
    }

    fn mutation_runtime(&self) -> MutationRuntime<'_> {
        panic!("no mutation owner")
    }

    fn read_runtime(&self) -> ReadRuntime<'_> {
        panic!("no read owner")
    }

    fn lfs_readiness(&self) -> Option<&dyn LfsReadiness> {
        None
    }

    fn deliver_managed_import(&self, _: &ManagedImportDelivery) {
        panic!("no import owner")
    }

    fn routine_runtime(&self) -> Result<RoutineRuntime<'_>, ToolError> {
        panic!("no Routine owner")
    }

    fn deliver_routine_invalidation(&self, _: &ResolvedRoutineOwner) {
        panic!("no Routine owner")
    }

    fn routine_runner(&self) -> Option<&dyn RoutineRunner> {
        None
    }
}

struct ForbiddenUploads;

impl ChannelUploadProvider for ForbiddenUploads {
    fn receive<'a>(
        &'a self,
        _: &'a Connection,
        _: &'a ResolvedAddress,
        _: Capability,
        _: &'a str,
        _: ByteStream,
    ) -> Pin<Box<dyn Future<Output = Result<(), RuntimeError>> + Send + 'a>> {
        panic!("no upload admission in the Agent projection")
    }
}

#[test]
fn exact_served_catalog_membership_is_projection_owned() {
    let fixture = Fixture::new();
    let agent = Connection::authenticated(Projection::Agent, fixture.runtime.identity().owner());
    let interface = fixture.runtime.embedded_connection();
    for declared in [&[][..], &["run_routine"][..]] {
        let none = ChannelCapability::bind_agent_tools(
            Arc::new(CatalogOnlyHost(declared)),
            |_, _, _, _| async { panic!("empty served tool catalog must not dispatch") },
        );
        assert!(none.is_none());
        assert!(ChannelRegistry::new(none).capabilities(&agent).is_empty());
    }

    let host = Arc::new(CatalogOnlyHost(DECLARED));
    let bound =
        ChannelCapability::bind_agent_tools(host.clone(), |_, _, _, _| async { Ok(Value::Null) })
            .unwrap();
    let registry = ChannelRegistry::new([
        crate::project_details::Operation::bind_channel(fixture.clone()).unwrap(),
        bound,
    ]);
    assert_eq!(registry.capabilities(&agent), [Capability::AgentTools]);
    assert_eq!(
        registry.capabilities(&interface),
        [Capability::ProjectDetails]
    );

    let served = served_definitions(host.as_ref());
    let mut served_names: Vec<_> = served.iter().map(|definition| definition.name).collect();
    served_names.sort_unstable();
    assert_eq!(
        served_names,
        ["get_svode_guide", "list_spaces", "write_page"]
    );
    for definition in definitions() {
        let name = definition.name;
        if served_names.contains(&name) {
            let (scope, kind, group) = registry.admit(&agent, name).unwrap();
            assert_eq!(group.capability, Capability::AgentTools);
            assert_eq!(
                scope,
                if requires_project(name) {
                    Scope::Project
                } else {
                    Scope::Host
                }
            );
            assert_eq!(
                kind,
                if is_mutating_tool(name).unwrap() {
                    Kind::Change
                } else {
                    Kind::Read
                }
            );
        } else {
            assert!(registry.admit(&agent, name).is_err(), "unbound {name}");
        }
    }
    assert!(matches!(
        registry.admit(&agent, "not_an_actual_catalog_tool"),
        Err(RuntimeError::CapabilityUnavailable)
    ));
    let (scope, kind, group) = registry.admit(&interface, "list_spaces").unwrap();
    assert_eq!(
        (scope, kind, group.capability),
        (Scope::Project, Kind::Read, Capability::ProjectDetails)
    );
    assert!(matches!(
        registry.admit(&agent, "get_space_config"),
        Err(RuntimeError::ProjectionDenied)
    ));
    assert!(matches!(
        registry.admit(&interface, "write_page"),
        Err(RuntimeError::ProjectionDenied)
    ));
}

#[tokio::test]
async fn prepared_agent_r2_calls_cannot_cross_projection_or_acquire_ui_controls() {
    let fixture = Fixture::new();
    space_config::write(&fixture.root, &SpaceConfig::named("Fixture")).unwrap();
    let lifecycle = Lifecycle::new(
        fixture.runtime.identity().instance_id,
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Detached,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::NoUserManager,
            action: OwnerAction::ConfigureSupervisor,
        },
    );
    let lifecycle_at_dispatch = lifecycle.clone();
    let agent_calls = Arc::new(AtomicUsize::new(0));
    let calls = agent_calls.clone();
    let root = fixture.root.clone();
    let other = fixture.other.clone();
    let bound = ChannelCapability::bind_agent_tools(
        Arc::new(CatalogOnlyHost(DECLARED)),
        move |host, name, params, address| {
            let calls = calls.clone();
            let root = root.clone();
            let other = other.clone();
            let lifecycle = lifecycle_at_dispatch.clone();
            async move {
                assert!(!lifecycle.has_pending_work());
                assert!(VersionWork::current().is_none());
                // No Interface task-local project boundary was inferred.
                assert!(project_contains(&other));
                assert!(host.serves_tool(&name));
                calls.fetch_add(1, Ordering::Relaxed);
                if requires_project(&name) {
                    assert!(matches!(address, ResolvedAddress::Project(path) if path == root));
                } else {
                    assert!(matches!(address, ResolvedAddress::Host));
                }
                // No tool execution or request target; only observe the selected
                // name and its exact received parameters at the shared dispatcher.
                Ok(json!({"selectedAgentTool": name, "params": params}))
            }
        },
    )
    .unwrap();
    let registry = ChannelRegistry::new([
        attachments::Operation::bind_channel(fixture.clone()).unwrap(),
        crate::project_details::Operation::bind_channel(fixture.clone()).unwrap(),
        bound,
    ])
    .with_agent_project(fixture.runtime.local_project_address("served".into()))
    .with_local_registered_metadata()
    .with_git_runtime(Arc::new(GitRuntime::without_cli()))
    .with_lifecycle(lifecycle.clone())
    .with_owner_profile(fixture.runtime.clone(), fixture.runtime.identity().owner())
    .with_streams(fixture.clone())
    .with_uploads(Arc::new(ForbiddenUploads));
    let owner = fixture.runtime.identity().owner();
    let target = fixture.target("served");

    for class in [ClientClass::Desktop, ClientClass::AgentBridge] {
        let agent = Connection::authenticated(Projection::Agent, owner);
        let (server, client) = duplex(128);
        let (served, ()) = tokio::join!(
            serve_channel(
                BufStream::new(server),
                &fixture.runtime,
                &agent,
                &registry,
                "prepared",
                |caller, _, entry| caller.identity() == owner && entry.id == "served",
                ChannelResources {
                    signals: Some(&fixture.signals),
                    streams: Some(fixture.as_ref()),
                    allow_owner_devices: true,
                },
            ),
            async {
                let client = ChannelClient::connect_endpoint(
                    client,
                    ClientHello {
                        client_class: class,
                        ..hello(SUPPORTED_GENERATIONS)
                    },
                    svode_client::Endpoint::Agent(None),
                )
                .await
                .unwrap();
                assert_eq!(client.hello().projection, Projection::Agent);
                assert_eq!(client.caller_identity(), owner);
                assert_eq!(client.hello().capabilities, [Capability::AgentTools]);
                let catalogue = client.agent_catalogue().await.unwrap();
                assert_eq!(catalogue.len(), 3);
                for entry in catalogue {
                    let name = entry.definition["name"].as_str().unwrap();
                    let expected = definitions().into_iter().find(|d| d.name == name).unwrap();
                    assert_eq!(entry.definition, serde_json::to_value(expected).unwrap());
                    assert_eq!(
                        entry.address,
                        if requires_project(name) {
                            target.clone()
                        } else {
                            RequestAddress::Host
                        }
                    );
                }
                for (address, operation, params) in [
                    (RequestAddress::Host, "get_svode_guide", Map::new()),
                    (target.clone(), "list_spaces", Map::new()),
                    // Streaming JSON parameters is ordinary call transport,
                    // not a grant of UI byte/upload/subscription authority.
                    (
                        target.clone(),
                        "write_page",
                        object(json!({"body": "x".repeat(32 * 1024)})),
                    ),
                ] {
                    let result = client
                        .call(address, operation, params.clone())
                        .await
                        .unwrap();
                    assert_eq!(
                        result,
                        json!({"selectedAgentTool": operation, "params": params})
                    );
                }

                for op in [
                    "attachments_list",
                    "get_space_config",
                    READ_OWNER_PROFILE,
                    STATUS_OPERATION,
                ] {
                    assert!(matches!(
                        client.call(RequestAddress::Host, op, Map::new()).await,
                        Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
                    ));
                }
                for op in [
                    "get_project_info",
                    "run_routine",
                    "create_project",
                    "get_app_status",
                    "not_an_actual_catalog_tool",
                ] {
                    assert!(matches!(
                        client.call(RequestAddress::Host, op, Map::new()).await,
                        Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
                    ));
                }
                for (address, op) in [
                    (RequestAddress::Host, "list_spaces"),
                    (target.clone(), "get_svode_guide"),
                    // list_spaces is also an Interface registered-metadata
                    // read. Its spelling must never bypass Agent serving.
                    (fixture.target("other"), "list_spaces"),
                ] {
                    assert!(matches!(
                        client.call(address, op, Map::new()).await,
                        Err(ChannelError::Operation(RuntimeError::AddressDenied))
                    ));
                }
                for cap in [
                    Capability::Attachments,
                    Capability::AgentTools,
                    Capability::OwnerIdentity,
                ] {
                    assert!(matches!(
                        client.set_signal_interest(target.clone(), cap, true).await,
                        Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
                    ));
                    assert!(matches!(
                        client.open_bytes(target.clone(), cap, "short".into()).await,
                        Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
                    ));
                    assert!(matches!(
                        client
                            .upload_bytes(
                                target.clone(),
                                cap,
                                "fixture".into(),
                                std::io::Cursor::new(vec![1u8]),
                                1,
                                pending()
                            )
                            .await,
                        Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
                    ));
                }
                assert!(matches!(
                    client
                        .call_keyed(
                            target.clone(),
                            "write_page",
                            Map::new(),
                            client.operation_key()
                        )
                        .await,
                    Err(ChannelError::Operation(
                        RuntimeError::InvalidParameters { .. }
                    ))
                ));
                assert!(matches!(
                    client
                        .operation_outcome(target.clone(), "write_page", client.operation_key())
                        .await,
                    Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
                ));
                client.close().await.unwrap();
            }
        );
        served.unwrap();
    }
    assert_eq!(agent_calls.load(Ordering::Relaxed), 6);
    fixture.assert_no_dispatch();

    // The same mixed registry still dispatches the typed Interface operation
    // with identical spelling, even when its hello declares AgentBridge.
    let interface = fixture.runtime.embedded_connection();
    let (server, client) = duplex(128);
    let (served, ()) = tokio::join!(
        serve_channel(
            BufStream::new(server),
            &fixture.runtime,
            &interface,
            &registry,
            "prepared",
            |caller, _, entry| caller.identity() == owner && entry.id == "served",
            ChannelResources {
                signals: Some(&fixture.signals),
                streams: Some(fixture.as_ref()),
                allow_owner_devices: true,
            },
        ),
        async {
            let client = ChannelClient::connect(
                client,
                ClientHello {
                    client_class: ClientClass::AgentBridge,
                    ..hello(SUPPORTED_GENERATIONS)
                },
            )
            .await
            .unwrap();
            assert_eq!(client.hello().projection, Projection::Interface);
            assert_eq!(
                client.hello().capabilities,
                [
                    Capability::Attachments,
                    Capability::ProjectDetails,
                    Capability::Lifecycle,
                    Capability::OwnerIdentity
                ]
            );
            assert!(matches!(
                client.agent_catalogue().await,
                Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
            ));
            assert_eq!(
                client
                    .call(target.clone(), "list_spaces", Map::new())
                    .await
                    .unwrap(),
                json!([])
            );
            assert_eq!(
                client
                    .call(target.clone(), "attachments_list", Map::new())
                    .await
                    .unwrap()["generation"],
                "from-host"
            );
            assert!(matches!(
                client
                    .call(RequestAddress::Host, "get_svode_guide", Map::new())
                    .await,
                Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
            ));
            assert!(matches!(
                client
                    .set_signal_interest(target.clone(), Capability::AgentTools, true)
                    .await,
                Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
            ));
            client.close().await.unwrap();
        }
    );
    served.unwrap();
    assert_eq!(agent_calls.load(Ordering::Relaxed), 6);
    assert_eq!(fixture.calls.load(Ordering::Relaxed), 1);
    assert_eq!(fixture.admissions.load(Ordering::Relaxed), 2);
    assert!(!lifecycle.has_pending_work());
}

#[tokio::test]
async fn prepared_agent_owner_hello_rejected_before_registry_binding() {
    let fixture = Fixture::new();
    let connection =
        Connection::authenticated(Projection::Agent, fixture.runtime.identity().owner());
    let path = fixture.runtime.config_dir().join("runtime-identity.json");
    let before = fs::read(&path).unwrap();
    let (server, client) = duplex(128);
    let (served, result) = tokio::join!(
        serve_channel_with_registry(
            BufStream::new(server),
            &fixture.runtime,
            &connection,
            |_, _| -> ChannelRegistry {
                panic!("Agent owner registration must not build a registry")
            },
            "prepared",
            |_, _, _| false,
            ChannelResources {
                allow_owner_devices: true,
                ..ChannelResources::default()
            },
        ),
        ChannelClient::connect_owner(
            BufStream::new(client),
            hello(SUPPORTED_GENERATIONS),
            DeviceIdentity {
                id: Uuid::new_v4(),
                name: "Notebook".into()
            },
            None
        )
    );
    served.unwrap();
    assert!(matches!(
        result,
        Err(ChannelError::Rejected(Rejection::OwnerIdentityUnavailable))
    ));
    assert_eq!(fs::read(&path).unwrap(), before);
}
