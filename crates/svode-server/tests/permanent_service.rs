#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "fixtures/acp.rs"]
mod acp;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_core::project::{registry, scaffold};
use svode_core::runtime::device;
use svode_core::runtime::identity::DeviceIdentity;
use svode_install::{Layout, RuntimeKind, RuntimeRecord, SERVER_BINARY};
use svode_protocol::{
    Capability, ClientClass, ClientHello, ProjectAddress, RequestAddress, RuntimeError,
    SUPPORTED_GENERATIONS,
    routing::names::{LIST_OPERATION, SELECT_OPERATION, STATUS_OPERATION},
};
use svode_runtime::channel::{ChannelClient, ChannelError};
use svode_runtime::identity::RuntimeHost;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LifecycleStatus, LoginSurvival, OwnerAction, RuntimeMode,
    Supervisor,
};
use svode_runtime::local::{self, LocalOwner, Placement};
use svode_runtime::project_open::{KnownProject, ProjectSelection};
use svode_runtime::ssh_bridge::wait_for_ready;
use tokio::io::{BufReader, join};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const IDENTIFIER: &str = "svode-service-test";
const BINARY: &str = env!("CARGO_BIN_EXE_svode-server");

struct Installation {
    home: tempfile::TempDir,
    config: PathBuf,
    runtime: RuntimeHost,
    binary: PathBuf,
}

impl Installation {
    fn isolated(kind: RuntimeKind) -> Self {
        let home = tempfile::Builder::new()
            .prefix("svs-")
            .tempdir_in("/tmp")
            .unwrap();
        #[cfg(target_os = "macos")]
        let config = home
            .path()
            .join("Library/Application Support")
            .join(IDENTIFIER);
        #[cfg(target_os = "linux")]
        let config = home.path().join("config").join(IDENTIFIER);
        device::create_config_dir(&config).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let runtime = RuntimeHost::open(&config).unwrap();
        let layout = Layout::at(home.path().join(".svode"));
        let name = match kind {
            RuntimeKind::Desktop => "desktop-0.0.11",
            RuntimeKind::Standalone => "standalone-0.0.11",
        };
        let version = layout.root().join("runtimes").join(name);
        let binaries = version.join("bin");
        fs::create_dir_all(&binaries).unwrap();
        fs::write(
            version.join("runtime.json"),
            serde_json::to_vec(&RuntimeRecord {
                kind,
                version: "0.0.11".into(),
                binaries: None,
                ssh_bridge: false,
            })
            .unwrap(),
        )
        .unwrap();
        let fixture = std::env::var_os("SVODE_TEST_SERVER").unwrap_or_else(|| BINARY.into());
        // Keep subprocesses isolated from sidecar copies made by the Desktop build.
        let binary = binaries.join(SERVER_BINARY);
        fs::copy(fixture, &binary).unwrap();
        // On macOS concurrent first launches of fresh debug copies can
        // spend the entire connection budget in dyld before main runs.
        // Check the copied executable during setup, before timing readiness.
        #[cfg(target_os = "macos")]
        {
            let probe = std::process::Command::new(&binary)
                .env("HOME", home.path())
                .env(device::PRODUCT_IDENTIFIER_ENV, IDENTIFIER)
                .arg("--version")
                .output()
                .unwrap();
            assert!(probe.status.success(), "{probe:?}");
        }
        if kind == RuntimeKind::Desktop {
            symlink(SERVER_BINARY, binaries.join("svode")).unwrap();
        }
        symlink(format!("runtimes/{name}"), layout.root().join("current")).unwrap();
        Self {
            home,
            config,
            runtime,
            binary,
        }
    }

    // Only this test's private installation is made inspectable. Stub links
    // are never executed by the fixture; the server binary is real.
    fn inspectable(kind: RuntimeKind) -> Self {
        let mut fixture = Self::isolated(kind);
        let root = fixture.home.path().join(".svode");
        let name = if kind == RuntimeKind::Desktop {
            "desktop-0.0.11"
        } else {
            "standalone-0.0.11"
        };
        let version = root.join("runtimes").join(name);
        if kind == RuntimeKind::Standalone {
            symlink(format!("runtimes/{name}"), root.join("standalone")).unwrap();
        }
        let binaries = version.join("bin");
        for binary in ["svode", "svode-mcp"] {
            let path = binaries.join(binary);
            if !path.exists() {
                symlink(SERVER_BINARY, path).unwrap();
            }
        }
        let payload = version.join(svode_install::PAYLOAD).join(".claude-plugin");
        fs::create_dir_all(&payload).unwrap();
        fs::write(payload.join("plugin.json"), "{}").unwrap();
        fs::write(
            version.join("runtime.json"),
            serde_json::to_vec(&RuntimeRecord {
                kind,
                version: "0.0.11".into(),
                binaries: (kind == RuntimeKind::Desktop).then_some(binaries.clone()),
                ssh_bridge: true,
            })
            .unwrap(),
        )
        .unwrap();
        fixture.binary = binaries.join(SERVER_BINARY);
        fixture
    }

    fn project_folder(&self, name: &str) -> PathBuf {
        let project = self.home.path().join(name);
        scaffold::scaffold(&project, name, "", "", scaffold::Storage::Own).unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&project)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        seed_routine_store(&project);
        project
    }

    fn project(&self, name: &str) -> (PathBuf, ProjectAddress) {
        let project = self.project_folder(name);
        registry::add(&self.config, name, project.to_str().unwrap()).unwrap();
        (project, self.runtime.local_project_address(name.to_owned()))
    }

    fn ensure_server_profile(&self) {
        if !registry::file(&self.config).exists() {
            registry::initialize_new_registry(&self.config).unwrap();
        }
        seed_registered_routine_stores(&self.config);
        if self.config.join(".rt/d").exists() {
            return;
        }
        let host = RuntimeHost::open(&self.config).unwrap();
        LocalOwner::elect_for_test(&host).unwrap();
    }

    async fn seed(&self, projects: &[&ProjectAddress]) {
        self.ensure_server_profile();
        #[cfg(target_os = "macos")]
        let supervisor = Supervisor::LaunchdBackground;
        #[cfg(target_os = "linux")]
        let supervisor = Supervisor::Detached;
        let lock = local::lock_startup(&self.config).await.unwrap();
        fs::write(
            lock.directory().join("service.json"),
            serde_json::to_vec(&json!({
                "enabled": true,
                "supervisor": supervisor,
                "projects": projects.iter().map(|project| &project.project_id).collect::<Vec<_>>(),
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.binary);
        command.env("HOME", self.home.path());
        command.env("XDG_CONFIG_HOME", self.home.path().join("config"));
        command.env("XDG_DATA_HOME", self.home.path().join("data"));
        command.env(device::PRODUCT_IDENTIFIER_ENV, IDENTIFIER);
        command.kill_on_drop(true);
        command
    }

    async fn control(&self, arguments: &[&str]) -> Value {
        let output = self.command().args(arguments).output().await.unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn serve(&self) -> Child {
        self.ensure_server_profile();
        self.command()
            .arg("--serve-permanent")
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    async fn serve_on_demand(&self) -> Child {
        self.ensure_server_profile();
        // Start the same runtime used by supervised demand launches.
        let launch = local::lock_startup(&self.config).await.unwrap();
        fs::write(
            launch.directory().join("demand.json"),
            serde_json::to_vec(&json!({
                "paths": [],
                "guarantees": Guarantees {
                    mode: RuntimeMode::OnDemand,
                    supervisor: Supervisor::Detached,
                    last_logout: LoginSurvival::Unknown,
                    boot_start: BootStart::NotStarted,
                    condition: HostCondition::NoUserManager,
                    action: OwnerAction::ConfigureSupervisor,
                }
            }))
            .unwrap(),
        )
        .unwrap();
        drop(launch);
        self.command()
            .arg("--serve-on-demand")
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    async fn connect_owner(&self) -> (ChannelClient, Child) {
        let mut bridge = self
            .command()
            .args(["stdio-bridge", "--join-only"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(bridge.stdout.take().unwrap());
        wait_for_ready(&mut output, Duration::from_secs(4))
            .await
            .unwrap();
        let client_config = tempfile::tempdir().unwrap();
        let client = RuntimeHost::open(client_config.path()).unwrap();
        let owner = ChannelClient::connect_owner(
            join(output, bridge.stdin.take().unwrap()),
            ClientHello {
                generations: SUPPORTED_GENERATIONS,
                client_class: ClientClass::Desktop,
                build: "project-selection-test".into(),
            },
            DeviceIdentity {
                id: client.identity().owner().device_id,
                name: "Owner device".into(),
            },
            Some(self.runtime.identity().machine.id),
        )
        .await
        .unwrap();
        assert!(
            owner
                .hello()
                .capabilities
                .contains(&Capability::ProjectSelection)
        );
        (owner, bridge)
    }

    async fn connect(&self) -> ChannelClient {
        timeout(Duration::from_secs(12), async {
            loop {
                if let Ok(io) = local::connect(&self.config).await
                    && let Ok(client) = ChannelClient::connect(
                        io,
                        ClientHello {
                            generations: SUPPORTED_GENERATIONS,
                            client_class: ClientClass::Desktop,
                            build: "integration-test".into(),
                        },
                    )
                    .await
                {
                    return client;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("service accepted a local connection")
    }

    fn project_placement(&self, path: &Path) -> Option<Placement> {
        LocalOwner::embedded(&self.runtime)
            .unwrap()
            .project_owner(path)
            .unwrap()
            .map(|owner| owner.placement)
    }
}

fn seed_routine_store(dir: &Path) {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    if svode_core::routines::storage::database_path(&dir).exists() {
        return;
    }
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let store = svode_core::routines::store_state::RoutineStoreState::new();
            store
                .get_or_create(&svode_core::index::IndexKey::Root(dir.clone()), &dir)
                .await
                .unwrap();
            store.close_all().await;
        });
    })
    .join()
    .unwrap();
}

async fn recheck_startup(local: &ChannelClient) {
    local
        .call(
            RequestAddress::Host,
            svode_protocol::routing::names::LOCAL_RECHECK_OPERATION,
            Map::new(),
        )
        .await
        .unwrap();
}

fn seed_registered_routine_stores(config: &Path) {
    let Ok(registered) = registry::read_existing(config) else {
        return;
    };
    let mut missing = Vec::new();
    for entry in registered.spaces {
        let Ok(root) = Path::new(&entry.path).canonicalize() else {
            continue;
        };
        if svode_core::space_config::read(&root).is_err() {
            continue;
        }
        if !svode_core::routines::storage::database_path(&root).exists() {
            missing.push((
                svode_core::index::IndexKey::Root(root.clone()),
                root.clone(),
            ));
        }
        if let Ok(spaces) = svode_core::page::registered_spaces(&root) {
            for space in spaces {
                if svode_core::page::space_reference_status(
                    &root,
                    &space.path,
                    space.repo.as_deref(),
                ) == svode_core::page::SpaceReadiness::Ready
                {
                    let dir = root.join(&space.path);
                    if !svode_core::routines::storage::database_path(&dir).exists() {
                        missing.push((
                            svode_core::index::IndexKey::Space {
                                project: root.clone(),
                                space_id: space.id,
                            },
                            dir,
                        ));
                    }
                }
            }
        }
    }
    if missing.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let store = svode_core::routines::store_state::RoutineStoreState::new();
            for (key, dir) in missing {
                store.get_or_create(&key, &dir).await.unwrap();
            }
            store.close_all().await;
        });
    })
    .join()
    .unwrap();
}

async fn project_name(
    client: &ChannelClient,
    project: &ProjectAddress,
) -> Result<Value, ChannelError> {
    let address = RequestAddress::Space {
        project: project.clone(),
        space_id: None,
    };
    client
        .call(address, "get_space_config", Map::new())
        .await
        .map(|value| value["name"].clone())
}

async fn lifecycle(client: &ChannelClient) -> LifecycleStatus {
    let status = client
        .call(RequestAddress::Host, STATUS_OPERATION, Map::new())
        .await
        .unwrap();
    serde_json::from_value(status).unwrap()
}

async fn known_projects(owner: &ChannelClient) -> Vec<KnownProject> {
    let records = owner
        .call(RequestAddress::Host, LIST_OPERATION, Map::new())
        .await
        .unwrap();
    serde_json::from_value(records).unwrap()
}

async fn select(
    owner: &ChannelClient,
    selection: ProjectSelection,
) -> Result<ProjectAddress, ChannelError> {
    let params = serde_json::to_value(selection).unwrap();
    owner
        .call_keyed(
            RequestAddress::Host,
            SELECT_OPERATION,
            params.as_object().unwrap().clone(),
            owner.operation_key(),
        )
        .await
        .map(|address| serde_json::from_value(address).unwrap())
}

#[tokio::test]
async fn guarded_machine_service_controls_are_read_only_until_explicit_authorized_change() {
    timeout(Duration::from_secs(45), async {
        let installation = Installation::inspectable(RuntimeKind::Standalone);
        let machine = installation.runtime.identity().machine.id.to_string();
        let identity_file = installation.config.join("runtime-identity.json");
        let identity_bytes = fs::read(&identity_file).unwrap();
        let mut stopped = installation
            .control(&["service", "--expected-machine", &machine, "status"])
            .await;
        assert_eq!(stopped["machine"]["id"], machine);
        assert_eq!(stopped["runtime"], Value::Null);
        assert_eq!(stopped["enabled"], false);
        assert_eq!(stopped["installation"]["active"]["version"], "0.0.11");
        assert!(!installation.config.join(".rt").exists());
        assert_eq!(fs::read(&identity_file).unwrap(), identity_bytes);
        for action in ["status", "enable", "disable"] {
            let refused = installation
                .command()
                .args([
                    "service",
                    "--expected-machine",
                    "00000000-0000-0000-0000-000000000000",
                    action,
                ])
                .output()
                .await
                .unwrap();
            assert!(!refused.status.success(), "{refused:?}");
            assert!(!installation.config.join(".rt").exists());
        }
        let desktop = Installation::inspectable(RuntimeKind::Desktop);
        let desktop_id = desktop.runtime.identity().machine.id.to_string();
        let rejected = desktop
            .command()
            .args(["service", "--expected-machine", &desktop_id, "enable"])
            .output()
            .await
            .unwrap();
        assert!(!rejected.status.success(), "{rejected:?}");
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("standalone installation"));
        assert!(!desktop.config.join(".rt").exists());

        let (path, project) = installation.project("active");
        let release = installation.home.path().join("finish-turn");
        #[cfg(target_os = "macos")]
        let data = installation.config.clone();
        #[cfg(target_os = "linux")]
        let data = installation.home.path().join("data").join(IDENTIFIER);
        fs::create_dir_all(&data).unwrap();
        let agent = acp::install(
            &data,
            &installation.config,
            installation.home.path(),
            &release,
        );
        let mut process = installation.serve_on_demand().await;
        let ready = installation.connect().await;
        drop(ready);
        let (client, _bridge) = installation.connect_owner().await;
        select(
            &client,
            ProjectSelection::Registered {
                address: project.clone(),
            },
        )
        .await
        .unwrap();
        let running = installation
            .control(&["service", "--expected-machine", &machine, "status"])
            .await;
        assert_eq!(
            running["runtime"]["instanceId"],
            client.hello().instance_id.to_string()
        );
        assert_eq!(running["runtimeBuild"], client.hello().build);
        assert_eq!(running["guarantees"]["bootStart"], "not_started");
        let accepted = client
            .call_keyed(
                RequestAddress::Space {
                    project: project.clone(),
                    space_id: None,
                },
                "agent_runtime_start_session",
                Map::from_iter([
                    ("agent".into(), json!(agent)),
                    ("settings".into(), json!([])),
                    (
                        "prompt".into(),
                        json!([{ "type": "text", "text": "hold for mode switch" }]),
                    ),
                ]),
                client.operation_key(),
            )
            .await
            .unwrap();
        assert_eq!(accepted["outcome"], "started");
        timeout(Duration::from_secs(10), async {
            while !release.with_extension("entered").exists() {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let service_file = installation.config.join(".rt/service.json");
        let service_bytes = fs::read(&service_file).ok();
        let exact = lifecycle(&client).await;
        assert_eq!(exact.work.len(), 1);
        // A second connected window may keep reading the project while the
        // owner is reviewing Stop. None of those reads is a new live turn.
        let observer = installation.connect().await;
        observer
            .call(
                RequestAddress::Space {
                    project: project.clone(),
                    space_id: None,
                },
                "watch_space",
                Map::new(),
            )
            .await
            .unwrap();
        assert_eq!(lifecycle(&client).await, exact);
        for _ in 0..3 {
            assert_eq!(project_name(&observer, &project).await.unwrap(), "active");
            assert_eq!(lifecycle(&client).await, exact);
        }
        // No service-manager registration or actual mode change: unconfirmed
        // and stale confirmations must stop at the existing live-work fence.
        for token in [None, Some("stale")] {
            let mut command = installation.command();
            command.args(["service", "--expected-machine", &machine, "enable"]);
            if let Some(token) = token {
                command.args(["--confirm", token]);
            }
            let refusal = command.output().await.unwrap();
            assert_eq!(refusal.status.code(), Some(2), "{refusal:?}");
            let reply: Value = serde_json::from_slice(&refusal.stdout).unwrap();
            assert_eq!(reply["outcome"], "needs_confirmation");
            assert_eq!(
                reply["status"]["instanceId"],
                client.hello().instance_id.to_string()
            );
            assert_eq!(reply["status"]["work"], json!(exact.work));
            assert_eq!(reply["status"]["confirmation"], exact.confirmation);
            assert_eq!(fs::read(&service_file).ok(), service_bytes);
            assert!(process.try_wait().unwrap().is_none());
        }
        // Existing Lifecycle Stop is exercised against this isolated process;
        // the exact, current inventory is the sole confirmation.
        let stop_reply = client
            .call(
                RequestAddress::Host,
                svode_protocol::routing::names::STOP_OPERATION,
                Map::from_iter([("confirmation".into(), json!(exact.confirmation))]),
            )
            .await
            .unwrap();
        assert_eq!(stop_reply["outcome"], "stopping");
        assert!(process.wait().await.unwrap().success());
        stopped = installation
            .control(&["service", "--expected-machine", &machine, "status"])
            .await;
        assert_eq!(stopped["runtime"], Value::Null);
        assert!(path.exists());
        assert!(local::connect(&installation.config).await.is_err());
    })
    .await
    .expect("guarded lifecycle control completed within process budget");
}

#[tokio::test]
async fn owner_selects_existing_projects_in_an_empty_on_demand_runtime() {
    timeout(Duration::from_secs(35), async {
        let installation = Installation::isolated(RuntimeKind::Standalone);
        let mut process = installation.serve_on_demand().await;
        let local = installation.connect().await;
        let (owner, _bridge) = installation.connect_owner().await;
        assert_eq!(lifecycle(&owner).await.guarantees.mode, RuntimeMode::OnDemand);
        assert!(!local.hello().capabilities.contains(&Capability::ProjectSelection));
        assert!(local.hello().capabilities.contains(&Capability::ProjectCatalogue));
        assert!(!owner.hello().capabilities.contains(&Capability::ProjectCatalogue));
        assert!(!owner.hello().capabilities.contains(&Capability::LocalProjectOpen));
        assert!(known_projects(&local).await.is_empty());
        assert!(known_projects(&owner).await.is_empty());
        assert!(
            registry::read_existing(&installation.config)
                .unwrap()
                .spaces
                .is_empty()
        );
        installation.control(&["stop"]).await;
        assert!(process.wait().await.unwrap().success());
        drop((local, owner, _bridge));

        let (closed_path, closed) = installation.project("closed");
        let (removed_path, removed) = installation.project("removed");
        let (busy_path, busy_project) = installation.project("desktop-owned");
        let (_, provisional) = installation.project("provisional");
        let mut process = installation.serve_on_demand().await;
        let local = installation.connect().await;
        let (owner, _bridge) = installation.connect_owner().await;
        let records = known_projects(&owner).await;
        assert_eq!(records.len(), 4);
        assert_eq!(known_projects(&local).await, records);
        let closed_record = records
            .iter()
            .find(|record| record.address == closed)
            .unwrap();
        assert!(matches!(
            select(&local, ProjectSelection::Registered { address: closed.clone() }).await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
        ));
        assert_eq!(
            Path::new(&closed_record.path).canonicalize().unwrap(),
            closed_path.canonicalize().unwrap()
        );
        assert!(matches!(
            project_name(&owner, &closed).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        let mut wrong_machine = closed.clone();
        wrong_machine.machine_id = owner.hello().instance_id;
        assert!(matches!(
            select(&owner, ProjectSelection::Registered { address: wrong_machine }).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        assert!(matches!(
            select(&owner, ProjectSelection::Path { path: PathBuf::from("relative") }).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        assert!(matches!(
            owner.call(RequestAddress::Host, SELECT_OPERATION, Map::from_iter([
                ("kind".into(), json!("registered")),
                ("address".into(), json!(closed)),
            ])).await,
            Err(ChannelError::Operation(RuntimeError::OperationKeyRequired))
        ));

        let startup = local::lock_startup(&installation.config).await.unwrap();
        let busy = timeout(Duration::from_secs(2), select(&owner, ProjectSelection::Registered { address: closed.clone() }))
            .await
            .expect("a remote open must release accepted work while startup is held");
        assert!(matches!(
            busy,
            Err(ChannelError::Operation(RuntimeError::Operation { code, .. }))
                if code == "project_runtime_ownership_unavailable"
        ));
        drop(startup);
        assert_eq!(
            select(&owner, ProjectSelection::Registered { address: closed.clone() }).await.unwrap(),
            closed
        );
        assert_eq!(project_name(&local, &closed).await.unwrap(), "closed");

        assert!(known_projects(&owner).await.iter().any(|record| record.address == removed));
        owner
            .call(
                RequestAddress::Host,
                "delete_project",
                json!({"id": removed.project_id, "hostAddress": removed, "deleteFiles": false})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .await
            .unwrap();
        assert!(matches!(
            select(&owner, ProjectSelection::Registered { address: removed }).await,
            Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "space_not_found"
        ));
        assert!(matches!(
            registry::find_by_path(&installation.config, &removed_path),
            Err(registry::RegistryError::NotRegistered)
        ));
        assert_eq!(installation.project_placement(&removed_path), None);

        let service_file = installation.config.join(".rt/service.json");
        let before = fs::read(&service_file).unwrap();
        fs::write(&service_file, "corrupt service configuration").unwrap();
        assert!(matches!(
            select(&owner, ProjectSelection::Registered { address: provisional.clone() }).await,
            Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "storage"
        ));
        assert!(matches!(
            project_name(&owner, &provisional).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        fs::write(service_file, before).unwrap();

        let folder = installation.project_folder("new-to-registry");
        let opened = select(&owner, ProjectSelection::Path { path: folder.clone() }).await.unwrap();
        assert_eq!(opened.machine_id, closed.machine_id);
        assert_eq!(registry::find_by_path(&installation.config, &folder).unwrap().id, opened.project_id);
        assert_eq!(project_name(&owner, &opened).await.unwrap(), "new-to-registry");
        let service = installation.control(&["service", "status"]).await;
        assert_eq!(service["enabled"], false);
        assert_eq!(service["projects"], json!([closed.project_id, opened.project_id]));

        installation.control(&["stop"]).await;
        assert!(process.wait().await.unwrap().success());
        drop((local, owner, _bridge));

        // While another owner holds `desktop-owned`, protected startup refuses selection.
        let embedded = LocalOwner::embedded(&installation.runtime).unwrap();
        let _lease = embedded.claim_project(&busy_path).unwrap();
        let mut process = installation.serve_on_demand().await;
        let ready = installation.connect().await;
        let (owner, _bridge) = installation.connect_owner().await;
        assert!(matches!(
            select(&owner, ProjectSelection::Registered { address: busy_project }).await,
            Err(ChannelError::Operation(RuntimeError::Operation { code, .. }))
                if code == "project_runtime_owned" || code == "project_startup_unverified"
        ));
        drop((_lease, embedded));
        recheck_startup(&ready).await;
        installation.control(&["stop"]).await;
        assert!(process.wait().await.unwrap().success());
    })
    .await
    .expect("owner selection completed within the test budget");
}

#[tokio::test]
async fn owner_selection_persists_standalone_approvals_across_service_restart() {
    timeout(Duration::from_secs(35), async {
        let installation = Installation::isolated(RuntimeKind::Standalone);
        let (_, registered) = installation.project("registered");
        let path = installation.project_folder("from-path");
        installation.seed(&[]).await;
        let mut first = installation.serve();
        let local = installation.connect().await;
        let (owner, _bridge) = installation.connect_owner().await;
        assert_eq!(
            lifecycle(&owner).await.guarantees.mode,
            RuntimeMode::Permanent
        );
        assert!(
            local
                .hello()
                .capabilities
                .contains(&Capability::LocalProjectOpen)
        );
        assert!(
            !owner
                .hello()
                .capabilities
                .contains(&Capability::LocalProjectOpen)
        );
        assert_eq!(known_projects(&owner).await[0].address, registered);
        assert_eq!(
            select(
                &owner,
                ProjectSelection::Registered {
                    address: registered.clone()
                }
            )
            .await
            .unwrap(),
            registered
        );
        let opened = select(&owner, ProjectSelection::Path { path: path.clone() })
            .await
            .unwrap();
        assert_eq!(
            select(&owner, ProjectSelection::Path { path })
                .await
                .unwrap(),
            opened
        );
        let service = installation.control(&["service", "status"]).await;
        assert_eq!(service["enabled"], true);
        assert_eq!(
            service["projects"],
            json!([registered.project_id, opened.project_id])
        );
        installation.control(&["stop"]).await;
        assert!(first.wait().await.unwrap().success());

        let mut restarted = installation.serve();
        let client = installation.connect().await;
        assert_ne!(client.hello().instance_id, local.hello().instance_id);
        assert_eq!(
            project_name(&client, &registered).await.unwrap(),
            "registered"
        );
        assert_eq!(project_name(&client, &opened).await.unwrap(), "from-path");
        installation.control(&["stop"]).await;
        assert!(restarted.wait().await.unwrap().success());
    })
    .await
    .expect("persistent owner selection completed within the test budget");
}

#[tokio::test]
async fn owner_selection_on_desktop_installation_releases_only_transient_projects() {
    timeout(Duration::from_secs(35), async {
        let installation = Installation::isolated(RuntimeKind::Desktop);
        let (approved_path, approved) = installation.project("approved");
        let temporary_path = installation.project_folder("temporary");
        installation.seed(&[&approved]).await;
        let mut process = installation.serve();
        let local = installation.connect().await;
        let (owner, bridge) = installation.connect_owner().await;
        assert_eq!(
            select(
                &owner,
                ProjectSelection::Registered {
                    address: approved.clone()
                }
            )
            .await
            .unwrap(),
            approved
        );
        let temporary = select(
            &owner,
            ProjectSelection::Path {
                path: temporary_path.clone(),
            },
        )
        .await
        .unwrap();
        assert_eq!(project_name(&local, &temporary).await.unwrap(), "temporary");
        assert_eq!(
            installation.control(&["service", "status"]).await["projects"],
            json!([approved.project_id])
        );
        drop(local);
        drop(owner);
        drop(bridge);
        sleep(Duration::from_millis(3800)).await;
        let check = installation.connect().await;
        assert!(matches!(
            project_name(&check, &temporary).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        assert_eq!(project_name(&check, &approved).await.unwrap(), "approved");
        drop(check);
        assert_eq!(
            installation.project_placement(&approved_path),
            Some(Placement::Standalone)
        );
        assert!(registry::resolve_id(&installation.config, &temporary.project_id).is_ok());
        installation.control(&["stop"]).await;
        assert!(process.wait().await.unwrap().success());
    })
    .await
    .expect("transient owner selection completed within the test budget");
}

#[tokio::test]
async fn desktop_registry_entry_requires_explicit_open_and_does_not_stay_approved() {
    let installation = Installation::isolated(RuntimeKind::Desktop);
    let (approved_path, approved) = installation.project("approved");
    let (local_path, local) = installation.project("local");
    installation.seed(&[&approved]).await;
    let mut process = installation.serve();
    let client = installation.connect().await;
    let instance = client.hello().instance_id;
    let status = lifecycle(&client).await;
    assert_eq!(status.guarantees.mode, RuntimeMode::Permanent);
    #[cfg(target_os = "macos")]
    assert_eq!(status.guarantees.boot_start, BootStart::Unknown);
    #[cfg(target_os = "linux")]
    assert_eq!(status.guarantees.boot_start, BootStart::NotStarted);
    assert_eq!(project_name(&client, &approved).await.unwrap(), "approved");
    assert!(matches!(
        project_name(&client, &local).await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    drop(client);

    installation
        .control(&["start", "--project", local_path.to_str().unwrap()])
        .await;
    let client = installation.connect().await;
    assert_eq!(project_name(&client, &local).await.unwrap(), "local");
    drop(client);
    sleep(Duration::from_millis(3800)).await;
    assert_eq!(
        installation.project_placement(&approved_path),
        Some(Placement::Standalone)
    );
    let service = installation.control(&["service", "status"]).await;
    assert_eq!(service["projects"], json!(["approved"]));
    let client = installation.connect().await;
    assert_eq!(client.hello().instance_id, instance);
    assert_eq!(project_name(&client, &approved).await.unwrap(), "approved");
    assert!(matches!(
        project_name(&client, &local).await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    installation.control(&["stop"]).await;
    assert!(process.wait().await.unwrap().success());
}

#[tokio::test]
async fn standalone_explicit_open_survives_service_restart() {
    let installation = Installation::isolated(RuntimeKind::Standalone);
    let (path, project) = installation.project("opened");
    let (local_path, local) = installation.project("client-only");
    let (owned, _) = installation.project("desktop-owned");
    installation.ensure_server_profile();
    let owner = LocalOwner::embedded(&installation.runtime).unwrap();
    let _lease = owner.claim_project(&owned).unwrap();
    installation.seed(&[]).await;
    let mut process = installation.serve();
    let first = installation.connect().await;
    // New explicit OS-local Client Only selection serves the project but is
    // not the old CLI command that explicitly approves service startup.
    let selected = first
        .call_keyed(
            RequestAddress::Host,
            svode_protocol::routing::names::LOCAL_SELECT_OPERATION,
            json!({"address":local,"expectedPath":local_path,"recordOpen":true})
                .as_object()
                .unwrap()
                .clone(),
            first.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(selected, json!({"outcome":"opened","address":local}));
    assert_eq!(project_name(&first, &local).await.unwrap(), "client-only");
    assert_eq!(
        installation.control(&["service", "status"]).await["projects"],
        json!([])
    );
    let output = installation
        .command()
        .args(["start", "--project"])
        .arg(owned)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("project_runtime_owned") || stderr.contains("project_startup_unverified"),
        "{stderr}"
    );
    assert_eq!(
        installation.control(&["service", "status"]).await["projects"],
        json!([])
    );
    drop((_lease, owner));
    recheck_startup(&first).await;
    installation
        .control(&["start", "--project", path.to_str().unwrap()])
        .await;
    assert_eq!(project_name(&first, &project).await.unwrap(), "opened");
    assert_eq!(
        installation.control(&["service", "status"]).await["projects"],
        json!(["opened"])
    );
    installation.control(&["stop"]).await;
    assert!(process.wait().await.unwrap().success());

    let mut restarted = installation.serve();
    let second = installation.connect().await;
    assert_eq!(first.hello().machine, second.hello().machine);
    assert_ne!(first.hello().instance_id, second.hello().instance_id);
    assert_eq!(project_name(&second, &project).await.unwrap(), "opened");
    assert!(matches!(
        project_name(&second, &local).await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    installation.control(&["stop"]).await;
    assert!(restarted.wait().await.unwrap().success());
}

#[cfg(target_os = "macos")]
struct TestJob(String);

#[cfg(target_os = "macos")]
impl TestJob {
    fn launchctl(&self, arguments: &[&str]) -> std::process::Output {
        std::process::Command::new("/bin/launchctl")
            .args(arguments)
            .arg(&self.0)
            .output()
            .unwrap()
    }
}

#[cfg(target_os = "macos")]
impl Drop for TestJob {
    fn drop(&mut self) {
        self.launchctl(&["bootout"]);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires a macOS user launchd session and a temporary fixture job"]
async fn launchd_service_restarts_after_crash_and_can_be_unregistered() {
    let installation = Installation::isolated(RuntimeKind::Desktop);
    let (path, project) = installation.project("approved");
    let label = format!(
        "app.svode.runtime.{}",
        installation.runtime.identity().machine.id
    );
    // SAFETY: geteuid has no preconditions.
    let job = TestJob(format!("gui/{}/{label}", unsafe { libc::geteuid() }));
    let plist = installation
        .home
        .path()
        .join("Library/LaunchAgents")
        .join(format!("{label}.plist"));
    assert!(!job.launchctl(&["print"]).status.success());
    assert!(
        !installation.control(&["service", "status"]).await["enabled"]
            .as_bool()
            .unwrap()
    );
    let finished = installation.home.path().join("finish-turn");
    let agent = acp::install(
        &installation.config,
        &installation.config,
        installation.home.path(),
        &finished,
    );
    let enabled = installation
        .control(&["service", "enable", "--project", path.to_str().unwrap()])
        .await;
    assert_eq!(enabled["projects"], json!(["approved"]));
    assert_eq!(enabled["guarantees"]["supervisor"], "launchd_aqua");
    assert_eq!(enabled["guarantees"]["bootStart"], "after_login");
    assert!(job.launchctl(&["print"]).status.success());
    assert!(plist.is_file());
    let client = installation.connect().await;
    let initial = client.hello().instance_id;
    let machine = client.hello().machine.clone();
    assert_eq!(project_name(&client, &project).await.unwrap(), "approved");
    drop(client);
    sleep(Duration::from_millis(3200)).await;
    assert_eq!(installation.connect().await.hello().instance_id, initial);
    let killed = job.launchctl(&["kill", "SIGKILL"]);
    assert!(killed.status.success(), "{killed:?}");
    let restarted = timeout(Duration::from_secs(14), async {
        loop {
            let client = installation.connect().await;
            if client.hello().instance_id != initial {
                return client;
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("launchd restarted the exact fixture job after a crash");
    assert_eq!(restarted.hello().machine, machine);
    assert_eq!(
        project_name(&restarted, &project).await.unwrap(),
        "approved"
    );

    installation.control(&["stop"]).await;
    timeout(Duration::from_secs(5), async {
        while installation.project_placement(&path).is_some() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    sleep(Duration::from_millis(5500)).await;
    assert_eq!(installation.project_placement(&path), None);
    let started = installation.control(&["start"]).await;
    assert_eq!(started["outcome"], "started");
    assert_ne!(
        installation.connect().await.hello().instance_id,
        restarted.hello().instance_id
    );
    let client = installation.connect().await;
    let address = RequestAddress::Space {
        project,
        space_id: None,
    };
    let accepted = client
        .call_keyed(
            address,
            "agent_runtime_start_session",
            Map::from_iter([
                ("agent".into(), json!(agent)),
                ("settings".into(), json!([])),
                (
                    "prompt".into(),
                    json!([{ "type": "text", "text": "hold for service disable" }]),
                ),
            ]),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(accepted["outcome"], "started");
    timeout(Duration::from_secs(8), async {
        while !finished.with_extension("entered").exists() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let attempt = installation
        .command()
        .args(["service", "disable"])
        .output()
        .await
        .unwrap();
    assert_eq!(attempt.status.code(), Some(2), "{attempt:?}");
    let reply: Value = serde_json::from_slice(&attempt.stdout).unwrap();
    assert_eq!(reply["outcome"], "needs_confirmation");
    assert!(
        reply["status"]["work"]
            .as_array()
            .unwrap()
            .iter()
            .any(|work| { work["kind"] == "agent_turn" && work["agent"] == agent })
    );
    assert!(job.launchctl(&["print"]).status.success());
    assert!(plist.is_file());
    let token = reply["status"]["confirmation"].as_str().unwrap();
    assert_eq!(
        installation
            .control(&["service", "disable", "--confirm", token])
            .await["outcome"],
        "disabled"
    );
    assert!(!plist.exists());
    assert!(!job.launchctl(&["print"]).status.success());
    let disabled = installation.control(&["service", "status"]).await;
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["cleanupPending"], false);
    assert_eq!(disabled["projects"], json!([]));
    assert_eq!(disabled["runtime"], Value::Null);
}
