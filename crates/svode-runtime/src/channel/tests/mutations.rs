use std::sync::atomic::Ordering::Relaxed;

use svode_core::index::state::IndexRuntimeState;
use svode_core::index::update::IndexUpdateState;
use svode_core::page::SourceVersion;
use svode_core::page::dates::SystemGitDateExecutor;
use svode_core::page::metadata::{self, PageMetadataPatch};
use svode_core::page::nonce::WriteNonceRegistry;
use svode_core::page::store::{self, WriteResult};
use svode_core::page::write::{self, PageRuntime, PageWrite};
use svode_core::routines::store_state::RoutineStoreState;
use tokio::task::JoinHandle;

use crate::lifecycle::{
    BootStart, Guarantees, HostCondition, Lifecycle, LifecycleStatus, LoginSurvival, OwnerAction,
    RuntimeMode, StopOutcome, Supervisor, Work,
};
use crate::pages::PageRead;
use crate::registry::operations;
use svode_protocol::routing::names::{STATUS_OPERATION, STOP_OPERATION};

use super::*;

const CREATE: &str = "fixture_create";
const PATCH: &str = "fixture_patch";
const READ: &str = "fixture_read_page";
const WRITE: &str = "fixture_write_body";
const PAGE: &str = "Page.md";

#[allow(non_upper_case_globals)]
mod fixtures {
    use svode_protocol::{
        Capability,
        routing::{Binding, Kind, OperationRouting, Scope, Target},
    };
    const fn fixture(name: &'static str, kind: Kind) -> OperationRouting {
        OperationRouting {
            name,
            capability: Capability::Pages,
            alternative: None,
            kind,
            scope: Scope::Project,
            target: Target::Project("project"),
            channel_fields: Some(&[("project", Binding::ProjectPath)]),
            relative_fields: &[],
            channel_stream: false,
        }
    }
    pub const fixture_create: OperationRouting = fixture(super::CREATE, Kind::Create);
    pub const fixture_patch: OperationRouting = fixture(super::PATCH, Kind::Change);
    pub const fixture_read_page: OperationRouting = fixture(super::READ, Kind::Read);
    pub const fixture_write_body: OperationRouting = fixture(super::WRITE, Kind::Change);
}

operations! {
    routes fixtures;
    trait MutationOperations {
        Create => fixture_create(project: String, content: String)
          -> String, AppError;
        Patch => fixture_patch(project: String, description: String)
          -> (), AppError;
        Read => fixture_read_page(project: String)
          -> PageRead, AppError;
        Write => fixture_write_body(project: String, content: String, source_version: Option<String>)
          -> WriteResult, AppError;
          @version "sourceVersion";
    }
}

struct Mutations {
    paths: Arc<Fixture>,
    lifecycle: Lifecycle,
    allowed: AtomicBool,
    create_count: AtomicUsize,
    create_started: Notify,
    finish_create: Notify,
    patch_applied: Notify,
    pause_read: AtomicBool,
    read_started: Notify,
    finish_read: Notify,
    index: IndexRuntimeState,
    updates: IndexUpdateState<'static>,
    nonces: WriteNonceRegistry,
}

impl Mutations {
    fn new() -> Arc<Self> {
        let paths = Fixture::new();
        for root in [&paths.root, &paths.other] {
            fs::create_dir(root.join(".git")).unwrap();
            fs::write(root.join(PAGE), "---\ntitle: Page\n---\nOriginal").unwrap();
        }
        Arc::new(Self {
            lifecycle: Lifecycle::new(
                paths.runtime.identity().instance_id,
                Guarantees {
                    mode: RuntimeMode::OnDemand,
                    supervisor: Supervisor::Detached,
                    last_logout: LoginSurvival::Unknown,
                    boot_start: BootStart::NotStarted,
                    condition: HostCondition::NoUserManager,
                    action: OwnerAction::ConfigureSupervisor,
                },
            ),
            paths,
            allowed: AtomicBool::new(true),
            create_count: AtomicUsize::new(0),
            create_started: Notify::new(),
            finish_create: Notify::new(),
            patch_applied: Notify::new(),
            pause_read: AtomicBool::new(false),
            read_started: Notify::new(),
            finish_read: Notify::new(),
            index: IndexRuntimeState::default(),
            updates: IndexUpdateState::new(Arc::new(RoutineStoreState::new())),
            nonces: WriteNonceRegistry::new(),
        })
    }

    async fn connect(
        self: &Arc<Self>,
        host: Arc<RuntimeHost>,
        projection: Projection,
        caller: CallerIdentity,
    ) -> (ChannelClient, JoinHandle<Result<(), ChannelError>>) {
        let (server, client) = duplex(211);
        assert_eq!(Operation::Create.name(), CREATE);
        assert_eq!(Operation::Create.capability(), Capability::Pages);
        let registry = ChannelRegistry::new([Operation::bind_channel(self.clone()).unwrap()])
            .with_lifecycle(self.lifecycle.clone());
        let server = tokio::spawn(async move {
            serve_channel(
                BufStream::new(server),
                &host,
                &Connection::authenticated(projection, caller),
                &registry,
                "mutation-test",
                |_, _, _| true,
                ChannelResources::default(),
            )
            .await
        });
        let endpoint = match projection {
            Projection::Agent => svode_client::Endpoint::Agent(None),
            Projection::Interface => svode_client::Endpoint::Interface,
        };
        let client = ChannelClient::connect_endpoint(
            BufStream::new(client),
            hello(SUPPORTED_GENERATIONS),
            endpoint,
        )
        .await
        .unwrap();
        (client, server)
    }

    fn page_runtime(&self) -> PageRuntime<'_, SystemGitDateExecutor> {
        PageRuntime {
            index: &self.index,
            updates: &self.updates,
            nonces: &self.nonces,
            git_dates: None,
        }
    }
}

impl AddressResolver for Mutations {
    async fn admit(&self, address: Address<'_>) -> Result<(), AppError> {
        if self.allowed.load(Relaxed)
            && matches!(address, Address::Project(path)
                if Path::new(path) == self.paths.root || Path::new(path) == self.paths.other)
        {
            Ok(())
        } else {
            Err(AppError::SpaceNotFound(
                "test project is unavailable".into(),
            ))
        }
    }
}

impl MutationOperations for Mutations {
    async fn fixture_create(&self, project: String, content: String) -> Result<String, AppError> {
        self.create_count.fetch_add(1, Relaxed);
        if content == "fail" {
            return Err(AppError::FileNotFound("creation source".into()));
        }
        self.create_started.notify_one();
        self.finish_create.notified().await;
        let path = Path::new(&project).join("created");
        let mut file = fs::File::create_new(path)?;
        std::io::Write::write_all(&mut file, content.as_bytes())?;
        Ok("created".into())
    }

    async fn fixture_patch(&self, project: String, description: String) -> Result<(), AppError> {
        metadata::patch(
            &project,
            PAGE,
            PageMetadataPatch {
                title: None,
                icon: None,
                description: Some(Some(description)),
                cover: None,
            },
            Some(&project),
            self.page_runtime(),
            |mut paths| async {
                paths.push(PathBuf::from(&project));
                Ok::<_, AppError>(paths)
            },
        )
        .await?;
        self.patch_applied.notify_one();
        pending().await
    }

    async fn fixture_read_page(&self, project: String) -> Result<PageRead, AppError> {
        if self.pause_read.load(Relaxed) {
            self.read_started.notify_one();
            self.finish_read.notified().await;
        }
        Ok(store::read(&project, PAGE)?.into())
    }

    async fn fixture_write_body(
        &self,
        project: String,
        content: String,
        source_version: Option<String>,
    ) -> Result<WriteResult, AppError> {
        let version = source_version.map(SourceVersion::from_token);
        let outcome = write::write(
            PageWrite {
                space: &project,
                path: PAGE,
                content: &content,
                title: None,
                icon: None,
                extra: None,
                metadata: None,
                field_batch: None,
                skip_rename: true,
                project: Some(&project),
                source_version: version.as_ref(),
            },
            self.page_runtime(),
            |mut paths| async {
                paths.push(PathBuf::from(&project));
                Ok::<_, AppError>(paths)
            },
        )
        .await?;
        Ok(outcome.result)
    }
}

#[tokio::test]
async fn keyed_mutation_survives_disconnect_and_reconciles_with_the_same_participant() {
    timeout(Duration::from_secs(10), async {
        let fixture = Mutations::new();
        let runtime = fixture.paths.runtime.clone();
        let owner = runtime.identity().owner();
        let address = fixture.paths.target("served");
        let params = object(json!({"content": "x".repeat(32_768)}));
        let (first, first_server) = fixture
            .connect(runtime.clone(), Projection::Interface, owner)
            .await;
        assert!(matches!(
            first.call(address.clone(), CREATE, params.clone()).await,
            Err(ChannelError::Operation(RuntimeError::OperationKeyRequired))
        ));
        let key = first.operation_key();
        let first_call = tokio::spawn({
            let address = address.clone();
            let params = params.clone();
            async move { first.call_keyed(address, CREATE, params, key).await }
        });
        fixture.create_started.notified().await;

        let (reconnected, server) = fixture
            .connect(
                runtime.clone(),
                Projection::Interface,
                CallerIdentity {
                    device_id: Uuid::new_v4(),
                    ..owner
                },
            )
            .await;
        assert!(matches!(
            reconnected
                .operation_outcome(address.clone(), CREATE, key)
                .await
                .unwrap(),
            OperationOutcome::Running
        ));
        assert!(matches!(
            reconnected
                .call_keyed(
                    address.clone(),
                    CREATE,
                    object(json!({"content": "changed"})),
                    key
                )
                .await,
            Err(ChannelError::Operation(RuntimeError::OperationKeyMismatch))
        ));
        let other = fixture.paths.target("other");
        assert!(matches!(
            reconnected
                .call_keyed(other.clone(), CREATE, params.clone(), key)
                .await,
            Err(ChannelError::Operation(RuntimeError::OperationKeyMismatch))
        ));
        assert!(matches!(
            reconnected
                .operation_outcome(other, CREATE, key)
                .await
                .unwrap(),
            OperationOutcome::Unknown
        ));
        assert!(matches!(
            reconnected
                .operation_outcome(address.clone(), READ, key)
                .await
                .unwrap(),
            OperationOutcome::Unknown
        ));
        {
            let repeat = reconnected.call_keyed(address.clone(), CREATE, params.clone(), key);
            tokio::pin!(repeat);
            assert!(
                timeout(Duration::from_millis(30), &mut repeat)
                    .await
                    .is_err()
            );

            first_call.abort();
            assert!(first_call.await.unwrap_err().is_cancelled());
            first_server.await.unwrap().unwrap();
            // Acceptance owns a lease before the job has opened its own
            // domain resources. Losing the waiting channel cannot retire it.
            assert!(!fixture.lifecycle.stop_if_idle());
            let work = fixture.lifecycle.status().work;
            assert_eq!(work.len(), 1);
            assert_eq!(
                work[0].work,
                Work::Operation {
                    operation: CREATE.into(),
                    address: address.clone()
                }
            );
            assert!(!fixture.paths.root.join("created").exists());
            assert!(matches!(
                reconnected
                    .operation_outcome(address.clone(), CREATE, key)
                    .await
                    .unwrap(),
                OperationOutcome::Running
            ));
            fixture.finish_create.notify_one();
            assert_eq!(repeat.await.unwrap(), "created");
        }
        assert!(fixture.lifecycle.status().work.is_empty());
        assert!(matches!(
            reconnected.operation_outcome(address.clone(), CREATE, key).await.unwrap(),
            OperationOutcome::Completed { value } if value == "created"
        ));
        assert_eq!(
            reconnected
                .call_keyed(address.clone(), CREATE, params.clone(), key)
                .await
                .unwrap(),
            "created"
        );
        assert_eq!(fixture.create_count.load(Relaxed), 1);
        assert_eq!(
            fs::read_to_string(fixture.paths.root.join("created")).unwrap(),
            params["content"].as_str().unwrap()
        );

        let (other_participant, other_server) = fixture
            .connect(
                runtime.clone(),
                Projection::Interface,
                CallerIdentity {
                    participant_id: Uuid::new_v4(),
                    ..owner
                },
            )
            .await;
        assert!(matches!(
            other_participant
                .operation_outcome(address.clone(), CREATE, key)
                .await
                .unwrap(),
            OperationOutcome::Unknown
        ));
        other_participant.close().await.unwrap();
        other_server.await.unwrap().unwrap();
        let (agent, agent_server) = fixture
            .connect(runtime.clone(), Projection::Agent, owner)
            .await;
        assert!(matches!(
            agent.operation_outcome(address.clone(), CREATE, key).await,
            Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
        ));
        agent.close().await.unwrap();
        agent_server.await.unwrap().unwrap();
        fixture.allowed.store(false, Relaxed);
        assert!(matches!(
            reconnected
                .operation_outcome(address.clone(), CREATE, key)
                .await,
            Err(ChannelError::Operation(RuntimeError::Operation { .. }))
        ));
        fixture.allowed.store(true, Relaxed);
        drop(reconnected);
        server.await.unwrap().unwrap();

        let restarted = Arc::new(RuntimeHost::open(runtime.config_dir()).unwrap());
        let (client, restarted_server) = fixture
            .connect(restarted, Projection::Interface, owner)
            .await;
        assert_ne!(client.hello().instance_id, key.instance_id);
        assert!(matches!(
            client
                .operation_outcome(address.clone(), CREATE, key)
                .await
                .unwrap(),
            OperationOutcome::Unknown
        ));
        assert!(matches!(
            client.call_keyed(address, CREATE, params, key).await,
            Err(ChannelError::Operation(
                RuntimeError::OperationInstanceChanged
            ))
        ));
        assert_eq!(fixture.create_count.load(Relaxed), 1);
        client.close().await.unwrap();
        restarted_server.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failed_keyed_mutations_are_retained_and_ordinary_mutations_are_reread() {
    timeout(Duration::from_secs(10), async {
        let fixture = Mutations::new();
        let runtime = fixture.paths.runtime.clone();
        let owner = runtime.identity().owner();
        let address = fixture.paths.target("served");
        let (client, server) = fixture.connect(runtime.clone(), Projection::Interface, owner).await;
        let key = client.operation_key();
        let params = object(json!({"content": "fail"}));
        let expected = serde_json::to_value(AppError::FileNotFound("creation source".into())).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                client.call_keyed(address.clone(), CREATE, params.clone(), key).await,
                Err(ChannelError::Operation(RuntimeError::Operation { code, evidence })) if code == "file_not_found" && evidence == expected
            ));
        }
        assert!(matches!(
            client.operation_outcome(address.clone(), CREATE, key).await.unwrap(),
            OperationOutcome::Failed { error: RuntimeError::Operation { code, evidence } } if code == "file_not_found" && evidence == expected
        ));
        assert_eq!(fixture.create_count.load(Relaxed), 1);

        let patch = tokio::spawn({
            let address = address.clone();
            async move {
                client.call(address, PATCH, object(json!({"description": "Applied before disconnect"}))).await
            }
        });
        fixture.patch_applied.notified().await;
        patch.abort();
        assert!(patch.await.unwrap_err().is_cancelled());
        server.await.unwrap().unwrap();

        let path = fixture.paths.root.join(PAGE);
        let applied = fs::read_to_string(&path).unwrap();
        assert!(applied.contains("description: Applied before disconnect"));
        fs::write(path, applied.replace("Original", "External body")).unwrap();
        let (client, server) = fixture.connect(runtime.clone(), Projection::Interface, owner).await;
        let current = client.call(address, READ, Map::new()).await.unwrap();
        assert_eq!(current["meta"]["description"], "Applied before disconnect");
        assert_eq!(current["body"], "External body");
        client.close().await.unwrap();
        server.await.unwrap().unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn body_replacements_require_the_loaded_version_and_use_core_compare_and_swap() {
    timeout(Duration::from_secs(10), async {
        let fixture = Mutations::new();
        let host = fixture.paths.runtime.clone();
        let owner = host.identity().owner();
        let target = fixture.paths.target("served");
        let path = fixture.paths.root.join(PAGE);
        let (client, server) = fixture.connect(host, Projection::Interface, owner).await;
        let first = client.call(target.clone(), READ, Map::new()).await.unwrap();
        assert_eq!(first["body"], "Original");
        assert!(matches!(
            client.call(target.clone(), WRITE, object(json!({"content": "Blind replacement"}))).await,
            Err(ChannelError::Operation(RuntimeError::InvalidParameters { message })) if message.contains("sourceVersion")
        ));
        let original = "---\ntitle: Page\n---\nExternal";
        fs::write(&path, original).unwrap();
        assert!(matches!(
            client.call(target.clone(), WRITE, object(json!({"content": "Stale", "sourceVersion": first["source_version"]}))).await,
            Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "source_stale"
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        let current = client.call(target.clone(), READ, Map::new()).await.unwrap();
        let written = client.call(target.clone(), WRITE, object(json!({"content": "Fresh", "sourceVersion": current["source_version"]}))).await.unwrap();
        assert_ne!(written["source_version"], current["source_version"]);
        let reloaded = client.call(target, READ, Map::new()).await.unwrap();
        assert_eq!(reloaded["body"], "Fresh");
        assert_eq!(reloaded["source_version"], written["source_version"]);
        client.close().await.unwrap();
        server.await.unwrap().unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn stop_confirmation_survives_ordinary_project_readback_during_an_agent_turn() {
    timeout(Duration::from_secs(10), async {
        let fixture = Mutations::new();
        let host = fixture.paths.runtime.clone();
        let owner = host.identity().owner();
        let target = fixture.paths.target("served");
        let RequestAddress::Project { project } = &target else {
            unreachable!()
        };
        let _turn = fixture
            .lifecycle
            .admit_in_project(
                Work::AgentTurn {
                    agent: "fixture".into(),
                    session: None,
                    cwd: fixture.paths.root.clone(),
                },
                Some(project.clone()),
            )
            .unwrap();
        let (client, server) = fixture.connect(host, Projection::Interface, owner).await;
        let (reading_client, reading_server) = fixture
            .connect(fixture.paths.runtime.clone(), Projection::Interface, owner)
            .await;
        let stop = client
            .call(RequestAddress::Host, STOP_OPERATION, Map::new())
            .await
            .unwrap();
        let StopOutcome::NeedsConfirmation { status } = serde_json::from_value(stop).unwrap()
        else {
            panic!("live turn requires confirmation")
        };
        assert_eq!(status.work.len(), 1);
        for _ in 0..3 {
            let page = reading_client
                .call(target.clone(), READ, Map::new())
                .await
                .unwrap();
            assert_eq!(page["body"], "Original");
            let current: LifecycleStatus = serde_json::from_value(
                client
                    .call(RequestAddress::Host, STATUS_OPERATION, Map::new())
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(current.work, status.work);
            assert_eq!(current.confirmation, status.confirmation);
        }
        fixture.pause_read.store(true, Relaxed);
        let read = tokio::spawn({
            let target = target.clone();
            async move { reading_client.call(target, READ, Map::new()).await }
        });
        fixture.read_started.notified().await;
        assert_eq!(fixture.lifecycle.status(), status);
        read.abort();
        assert!(read.await.unwrap_err().is_cancelled());
        reading_server.await.unwrap().unwrap();
        assert_eq!(fixture.lifecycle.status(), status);

        let result = client
            .call(
                RequestAddress::Host,
                STOP_OPERATION,
                object(json!({"confirmation": status.confirmation})),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_value::<StopOutcome>(result).unwrap(),
            StopOutcome::Stopping
        );
        fixture.lifecycle.until_shutdown().await;
        assert!(matches!(
            client.call(target, READ, Map::new()).await,
            Err(ChannelError::Operation(RuntimeError::RuntimeUnavailable))
        ));
        let draining = fixture.lifecycle.drain_observations();
        tokio::pin!(draining);
        assert!(futures_util::poll!(&mut draining).is_pending());
        fixture.finish_read.notify_one();
        draining.await;
        client.close().await.unwrap();
        server.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}
