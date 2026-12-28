#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "fixtures/acp.rs"]
mod acp;
#[cfg(target_os = "macos")]
#[path = "fixtures/observation.rs"]
mod observation;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_agents::activity::{SessionDelta, SessionSnapshot, TurnPhase};
use svode_agents::identity::SessionKey;
use svode_core::project::{registry, scaffold};
use svode_core::runtime::device;
use svode_core::runtime::identity::{DeviceIdentity, ParticipantProfile};
use svode_install::{
    LEGACY_SERVER_BINARY, Layout, PAYLOAD, RUNTIME_BINARIES, SERVER_BINARY, StandaloneInstall,
    install_standalone,
};
use svode_protocol::{
    Capability, ClientClass, ClientHello, Generations, ProjectAddress, Rejection, RequestAddress,
    RuntimeError, SUPPORTED_GENERATIONS, SignalNotification,
    framing::Frame,
    routing::names::{STATUS_OPERATION, STOP_OPERATION},
    stream::PositionedItem,
};
use svode_runtime::channel::{ChannelClient, ChannelError, PositionedStream};
use svode_runtime::framing::{FrameError, read_frame, write_frame};
use svode_runtime::identity::RuntimeHost;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LifecycleStatus, LoginSurvival, OwnerAction, RuntimeMode,
    StopOutcome, Supervisor, Work,
};
use svode_runtime::local::control::{LocalControl, status};
use svode_runtime::local::{self, LocalError, LocalOwner, LocalStart, Placement};
use svode_runtime::ssh_bridge::wait_for_ready;
use svode_runtime::{agent_sessions, pages, project_details};
use tokio::io::{BufReader, join};
use tokio::process::{Child, Command as AsyncCommand};
use tokio::time::timeout;

const BINARY: &str = env!("CARGO_BIN_EXE_svode-server");

fn runtime_binary() -> PathBuf {
    std::env::var_os("SVODE_TEST_SERVER").map_or_else(|| BINARY.into(), PathBuf::from)
}

struct Installation {
    config: tempfile::TempDir,
    _home: Option<tempfile::TempDir>,
    data: PathBuf,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl Installation {
    fn isolated() -> Self {
        // A product identifier isolates config, but the installation lock and
        // active bundle are scoped to HOME. Keep Unix socket paths short.
        let home = tempfile::Builder::new()
            .prefix("sv-")
            .tempdir_in("/tmp")
            .unwrap();
        let mut installation = Self::isolated_in(home.path());
        installation._home = Some(home);
        installation
    }

    fn isolated_in(home: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let config_base = if cfg!(target_os = "macos") {
            home.join("Library/Application Support")
        } else {
            home.join("config")
        };
        device::create_config_dir(&config_base).unwrap();
        let config = tempfile::Builder::new()
            .prefix("qa-")
            .tempdir_in(&config_base)
            .unwrap();
        fs::set_permissions(config.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let data = if cfg!(target_os = "macos") {
            config.path().to_owned()
        } else {
            home.join("data").join(config.path().file_name().unwrap())
        };
        fs::create_dir_all(&data).unwrap();
        Self {
            _home: None,
            config,
            data,
            environment: vec![
                ("HOME".into(), home.as_os_str().into()),
                (
                    "XDG_CONFIG_HOME".into(),
                    home.join("config").into_os_string(),
                ),
                ("XDG_DATA_HOME".into(), home.join("data").into_os_string()),
            ],
        }
    }

    fn config(&self) -> &Path {
        self.config.path()
    }

    fn id(&self) -> &std::ffi::OsStr {
        self.config().file_name().unwrap()
    }

    fn ensure_server_profile(&self) {
        use std::os::unix::fs::PermissionsExt;
        if !registry::file(self.config()).exists() {
            registry::initialize_new_registry(self.config()).unwrap();
        }
        seed_registered_routine_stores(self.config());
        if self.config().join(".rt/d").exists() {
            return;
        }
        fs::set_permissions(self.config(), fs::Permissions::from_mode(0o700)).unwrap();
        let host = RuntimeHost::open(self.config()).unwrap();
        LocalOwner::elect_for_test(&host).unwrap();
    }

    fn command(&self, projects: &[&Path]) -> AsyncCommand {
        if !projects.is_empty() {
            self.ensure_server_profile();
        }
        let mut command =
            if let Some((_, limit)) = self.environment.iter().find(|(k, _)| k == "DF423_LIMIT") {
                let mut command = AsyncCommand::new("/bin/bash");
                command
                    .arg("-c")
                    .arg(r#"ulimit -Sn "$1" && exec "$2" "${@:3}""#)
                    .arg("server")
                    .arg(limit)
                    .arg(runtime_binary());
                command
            } else {
                AsyncCommand::new(runtime_binary())
            };
        if self.environment.iter().any(|(k, _)| k == "DF423_LOG") {
            command.stderr(fs::File::create(self.config().join("probe.log")).unwrap());
        }
        command.env(device::PRODUCT_IDENTIFIER_ENV, self.id());
        command.envs(self.environment.iter().cloned());
        for project in projects {
            command.arg("--project").arg(project);
        }
        command.kill_on_drop(true);
        command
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

impl Drop for Installation {
    fn drop(&mut self) {
        if self.data != self.config.path() {
            let _ = fs::remove_dir_all(&self.data);
        }
    }
}

#[test]
fn stopped_join_only_diagnostic_remains_compatible_through_the_legacy_alias() {
    let home = tempfile::Builder::new()
        .prefix("svode-join-")
        .tempdir_in("/tmp")
        .unwrap();
    let binaries = home.path().join("bin");
    fs::create_dir(&binaries).unwrap();
    std::os::unix::fs::symlink(
        runtime_binary().canonicalize().unwrap(),
        binaries.join(SERVER_BINARY),
    )
    .unwrap();
    std::os::unix::fs::symlink(SERVER_BINARY, binaries.join(LEGACY_SERVER_BINARY)).unwrap();
    for name in [SERVER_BINARY, LEGACY_SERVER_BINARY] {
        let output = Command::new(binaries.join(name))
            .args(["stdio-bridge", "--join-only"])
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env(device::PRODUCT_IDENTIFIER_ENV, "join-only-test")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("{name}: Svode runtime is not running. Connect explicitly to start it.\n")
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_bridge_relays_two_clients_before_a_project_is_open() {
    timeout(Duration::from_secs(20), exercise_stdio_bridge())
        .await
        .expect("bridges finish within the test budget");
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_bridge_delivers_a_short_binary_frame_without_eof() {
    let installation = Installation::isolated();
    let host = Arc::new(RuntimeHost::open(installation.config()).unwrap());
    let LocalStart::Serve(listener) = local::start_or_connect(host).await.unwrap() else {
        panic!("isolated installation should have its own socket");
    };
    let mut bridge = spawn_bridge(&installation, &["--join-only"]);
    let mut output = BufReader::new(bridge.stdout.take().unwrap());
    let deadline = Duration::from_secs(4);
    wait_for_ready(&mut output, deadline).await.unwrap();
    let (mut runtime, _) = timeout(deadline, listener.accept()).await.unwrap().unwrap();
    // The framing header and payload contain no LF, and neither peer closes.
    let frame = Frame::Binary {
        stream_id: 1,
        offset: 0,
        payload: vec![0, 255, 128, 1],
    };
    write_frame(&mut runtime, &frame).await.unwrap();
    assert_eq!(
        timeout(deadline, read_frame(&mut output))
            .await
            .unwrap()
            .unwrap(),
        Some(frame)
    );
    assert!(bridge.try_wait().unwrap().is_none());
    drop(bridge.stdin.take());
    assert!(
        timeout(deadline, bridge.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn exercise_stdio_bridge() {
    let installation = Installation::isolated();
    let dormant = installation
        .command(&[])
        .args(["stdio-bridge", "--join-only"])
        .output()
        .await
        .unwrap();
    assert!(!dormant.status.success());
    assert!(dormant.stdout.is_empty());
    assert!(String::from_utf8_lossy(&dormant.stderr).contains("runtime is not running"));
    assert_eq!(fs::read_dir(installation.config()).unwrap().count(), 0);
    assert!(
        registry::read(installation.config())
            .unwrap()
            .spaces
            .is_empty()
    );

    let (mut runtime, direct) = start_empty_demand(&installation).await;

    let ((first, mut first_bridge), (second, mut second_bridge)) = tokio::join!(
        connect_bridge(&installation, &[]),
        connect_bridge(&installation, &["--join-only"])
    );
    assert_eq!(first.hello().instance_id, direct.hello().instance_id);
    assert_eq!(second.hello().instance_id, first.hello().instance_id);
    assert_eq!(second.hello().machine, first.hello().machine);
    assert_eq!(second.hello().caller, first.hello().caller);
    assert!(
        registry::read(installation.config())
            .unwrap()
            .spaces
            .is_empty()
    );
    drop(direct);

    drop(first);
    assert!(first_bridge.wait().await.unwrap().success());
    let reply = call(&second, RequestAddress::Host, STATUS_OPERATION, json!({})).await;
    assert!(reply["work"].as_array().unwrap().is_empty());

    // The bridge must exit even if its client's stdin pipe is still open.
    let stopped = call(&second, RequestAddress::Host, STOP_OPERATION, json!({})).await;
    assert_eq!(stopped, json!({"outcome": "stopping"}));
    assert!(runtime.wait().await.unwrap().success());
    assert!(second_bridge.wait().await.unwrap().success());
}

#[tokio::test(flavor = "multi_thread")]
async fn local_control_join_only_holds_the_host_and_never_restarts_it() {
    timeout(Duration::from_secs(25), async {
        let installation = Installation::isolated();
        let control = LocalControl::new(installation.config(), "local-control-test");
        assert!(control.join_only().await.unwrap().is_none());
        assert!(control.status().await.unwrap().is_none());
        assert!(control.stop(None).await.unwrap().is_none());
        assert!(!installation.config().join(".rt").exists());
        assert!(!installation.config().join("runtime-identity.json").exists());

        let (mut process, startup) = start_empty_demand(&installation).await;
        let instance = startup.hello().instance_id;
        let machine = startup.hello().machine.id;
        let caller = startup.hello().caller;
        let (first, second) = tokio::join!(control.join_only(), control.join_only());
        let first = first.unwrap().unwrap();
        let second = second.unwrap().unwrap();
        for client in [&first, &second] {
            assert_eq!(
                client.hello().projection,
                svode_protocol::Projection::Interface
            );
            assert_eq!(client.hello().instance_id, instance);
            assert_eq!(client.hello().caller, caller);
            assert_eq!(client.hello().machine.id, machine);
        }
        drop(startup);
        drop(first);

        // Even before any project is opened or host action made, the
        // authenticated connection retains the on-demand instance.
        tokio::time::sleep(Duration::from_millis(3400)).await;
        assert!(process.try_wait().unwrap().is_none());
        assert_eq!(status(&second).await.unwrap().instance_id, instance);
        assert_eq!(
            control.status().await.unwrap().unwrap().instance_id,
            instance
        );
        assert!(
            registry::read(installation.config())
                .unwrap()
                .spaces
                .is_empty()
        );
        assert!(!installation.config().join(".rt/service.json").exists());
        drop(second);

        assert!(
            timeout(Duration::from_secs(8), process.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(control.join_only().await.unwrap().is_none());
        assert!(control.status().await.unwrap().is_none());
        assert!(control.stop(None).await.unwrap().is_none());

        let (mut process, startup) = start_empty_demand(&installation).await;
        let next = control.join_only().await.unwrap().unwrap();
        assert_ne!(next.hello().instance_id, instance);
        assert_eq!(next.hello().machine.id, machine);
        assert_eq!(next.hello().caller, caller);
        drop(startup);
        assert_eq!(
            control.stop(None).await.unwrap(),
            Some(StopOutcome::Stopping)
        );
        assert!(
            timeout(Duration::from_secs(8), process.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(control.join_only().await.unwrap().is_none());
    })
    .await
    .unwrap();
}

async fn open_local_project(
    client: &ChannelClient,
    path: &Path,
) -> Result<ProjectAddress, ChannelError> {
    let value = client
        .call_keyed(
            RequestAddress::Host,
            svode_protocol::routing::names::OPEN_OPERATION,
            object(json!({"path":path})),
            client.operation_key(),
        )
        .await?;
    Ok(serde_json::from_value(value).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn local_control_admits_distinct_existing_projects_after_host_only_handshake() {
    timeout(Duration::from_secs(35), async {
        use svode_protocol::routing::names::{LIST_OPERATION,OPEN_OPERATION};

        let fixture = tempfile::Builder::new()
            .prefix("sv-open-")
            .tempdir_in("/tmp")
            .unwrap();
        let installation = Installation::isolated_in(fixture.path());
        let a = fixture.path().join("a");
        let b = fixture.path().join("b");
        let alias = fixture.path().join("alias");
        make_project(&a, "Same name", None);
        make_project(&b, "Same name", None);
        std::os::unix::fs::symlink(&a, &alias).unwrap();
        fs::write(a.join("README.md"), "First copy body").unwrap();
        fs::write(b.join("README.md"), "Second copy body").unwrap();
        let host = RuntimeHost::open(installation.config()).unwrap();
        let first = register(&installation, &a, "first-copy", &host);
        let second = register(&installation, &b, "second-copy", &host);
        let registry_file = registry::file(installation.config());
        let before = fs::read(&registry_file).unwrap();

        let (mut server, startup) = start_empty_demand(&installation).await;
        let control = LocalControl::new(installation.config(), "local-open-test");
        let client = control.join_only().await.unwrap().unwrap();
        assert_eq!(client.hello().instance_id, startup.hello().instance_id);
        assert_eq!(client.caller_identity(), host.identity().owner());
        drop(startup);
        assert_eq!(status(&client).await.unwrap().guarantees.mode, RuntimeMode::OnDemand);
        let capabilities = &client.hello().capabilities;
        assert!(capabilities.contains(&Capability::LocalProjectOpen));
        assert!(!capabilities.contains(&Capability::ProjectSelection));
        assert!(capabilities.contains(&Capability::ProjectRemoval));
        assert!(capabilities.contains(&Capability::ProjectProvisioning));
        let observer = LocalOwner::embedded(&host).unwrap();
        // The registered copies remain unopened after the host handshake:
        // protected startup retains recovery claims without opening operational
        // index stores or admitting project requests until explicit open.
        for (path, address) in [(&a, &first), (&b, &second)] {
            assert!(!path.join(".svode/index.db").exists());
            assert!(path.join(".svode/routines.db").exists());
            assert!(matches!(
                observer.claim_project(path),
                Err(LocalError::ProjectOwned(owner)) if owner.instance_id == client.hello().instance_id
            ));
            assert!(matches!(
                client.set_signal_interest(space_scope(address, None), Capability::Pages, true).await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
            assert!(matches!(
                client.call(space_scope(address, None), "read_page", object(json!({"path":"README.md"}))).await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
        }
        assert_eq!(fs::read(&registry_file).unwrap(), before);
        assert!(!installation.config().join(".rt/service.json").exists());

        // Reuse the existing local admission operation, including its key
        // requirement. A path alias must keep the issued registry address.
        assert!(matches!(
            client.call(RequestAddress::Host, OPEN_OPERATION, object(json!({"path":alias}))).await,
            Err(ChannelError::Operation(RuntimeError::OperationKeyRequired))
        ));
        assert_eq!(open_local_project(&client, &alias).await.unwrap(), first);
        assert_eq!(
            call(&client, space_scope(&first, None), "read_page", json!({"path":"README.md"})).await["body"],
            "First copy body"
        );
        assert!(matches!(
            client.call(space_scope(&second, None), "read_page", object(json!({"path":"README.md"}))).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        assert!(!b.join(".svode/index.db").exists());
        assert_eq!(open_local_project(&client, &b).await.unwrap(), second);
        assert_eq!(open_local_project(&client, &a).await.unwrap(), first);
        for (path, address, body) in [(&a, &first, "First copy body"), (&b, &second, "Second copy body")] {
            assert_eq!(
                call(&client, space_scope(address, None), "read_page", json!({"path":"README.md"})).await["body"],
                body
            );
            assert!(path.join(".svode/index.db").exists());
            assert!(path.join(".svode/routines.db").exists());
            assert!(matches!(
                observer.claim_project(path),
                Err(LocalError::ProjectOwned(owner)) if owner.instance_id == client.hello().instance_id
            ));
        }
        assert_eq!(fs::read(&registry_file).unwrap(), before);
        assert!(!installation.config().join(".rt/service.json").exists());

        // The old raw SSH bridge and direct socket share the OS-account
        // Interface role. The paired Desktop OwnerHello still uses only
        // its existing owner-device registry and never gets local opening.
        let (bare, _bare_bridge) = connect_bridge(&installation, &["--join-only"]).await;
        assert_eq!(bare.hello().caller, client.hello().caller);
        assert!(bare.hello().capabilities.contains(&Capability::LocalProjectOpen));
        let device = RuntimeHost::open(fixture.path().join("device").as_path()).unwrap();
        let (paired, _paired_bridge) = open_owner_bridge(
            &installation,
            &DeviceIdentity {
                id: device.identity().owner().device_id,
                name: "SSH fixture".into(),
            },
            Some(&client.hello().machine),
            SUPPORTED_GENERATIONS,
        ).await;
        let paired = paired.unwrap();
        assert_ne!(paired.hello().caller.device_id, client.hello().caller.device_id);
        assert!(paired.hello().capabilities.contains(&Capability::ProjectSelection));
        assert!(paired.hello().capabilities.contains(&Capability::ProjectProvisioning));
        assert!(paired.hello().capabilities.contains(&Capability::ProjectRemoval));
        assert!(!paired.hello().capabilities.contains(&Capability::LocalProjectOpen));
        assert!(matches!(
            open_local_project(&paired, &a).await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
        ));
        assert_eq!(
            call(&paired, RequestAddress::Host, LIST_OPERATION, json!({})).await.as_array().unwrap().len(),
            2
        );
        assert_eq!(fs::read(&registry_file).unwrap(), before);
        assert!(!installation.config().join(".rt/service.json").exists());
        server.kill().await.unwrap();
    }).await.expect("bounded native local admission fixture");
}

#[tokio::test(flavor = "multi_thread")]
async fn local_control_exact_project_open_refuses_missing_alias_conflict_and_unknown_owner() {
    timeout(Duration::from_secs(35), async {
        use std::os::unix::fs::MetadataExt;

        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let fixture_root = fixture.path().canonicalize().unwrap();
        let busy = fixture_root.join("busy");
        let ambiguous = fixture_root.join("ambiguous");
        let ambiguous_alias = fixture_root.join("ambiguous-alias");
        let absent = fixture_root.join("missing");
        let discovered = fixture_root.join("not-yet-registered");
        make_project(&busy, "Busy", None);
        make_project(&ambiguous, "Ambiguous", None);
        make_project(&discovered, "New to registry", None);
        seed_routine_store(&discovered);
        std::os::unix::fs::symlink(&ambiguous, &ambiguous_alias).unwrap();
        let host = RuntimeHost::open(installation.config()).unwrap();
        let existing = register(&installation, &busy, "busy", &host);
        register(&installation, &ambiguous, "ambiguous", &host);
        let registry_file = registry::file(installation.config());
        let before = fs::read(&registry_file).unwrap();

        let (mut server, startup) = start_empty_demand(&installation).await;
        let control = LocalControl::new(installation.config(), "local-open-test");
        let client = control.join_only().await.unwrap().unwrap();
        drop(startup);

        assert!(matches!(
            open_local_project(&client, Path::new("relative")).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        assert!(matches!(
            open_local_project(&client, &absent).await,
            Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "io"
        ));
        assert!(!ambiguous.join(".svode/index.db").exists());
        assert_eq!(fs::read(&registry_file).unwrap(), before);
        assert!(!absent.exists());
        assert_eq!(
            call(&client, RequestAddress::Host, STOP_OPERATION, json!({})).await,
            json!({"outcome": "stopping"})
        );
        assert!(server.wait().await.unwrap().success());
        drop(client);

        let before_clean = fs::read(&registry_file).unwrap();
        let owner = LocalOwner::embedded(&host).unwrap();
        let hold = owner.claim_project(&busy).unwrap();
        let (mut server, startup) = start_empty_demand(&installation).await;
        let client = control.join_only().await.unwrap().unwrap();
        drop(startup);
        assert!(matches!(
            open_local_project(&client, &busy).await,
            Err(ChannelError::Operation(RuntimeError::Operation { code, .. }))
                if code == "project_runtime_owned" || code == "project_startup_unverified"
        ));
        // Simulate incomplete ownership evidence in *this isolated fixture*
        // while the physical claim remains live. Missing evidence is never
        // proof that a live claim can be taken over.
        let metadata = fs::metadata(&busy).unwrap();
        let record = installation.config().join(".rt").join(format!("p-{:x}-{:x}", metadata.dev(), metadata.ino()));
        fs::write(record, b"").unwrap();
        assert!(matches!(
            open_local_project(&client, &busy).await,
            Err(ChannelError::Operation(RuntimeError::Operation { code, .. }))
                if code == "project_runtime_ownership_unavailable" || code == "project_startup_unverified"
        ));
        assert!(!busy.join(".svode/index.db").exists());
        assert_eq!(fs::read(&registry_file).unwrap(), before_clean);

        // A new explicit open may proceed when the actual lease releases and
        // protected startup rescans, retaining the same ID.
        drop((hold, owner));
        call(
            &client,
            RequestAddress::Host,
            svode_protocol::routing::names::LOCAL_RECHECK_OPERATION,
            json!({}),
        )
        .await;
        assert_eq!(open_local_project(&client, &busy).await.unwrap(), existing);
        assert_eq!(fs::read(&registry_file).unwrap(), before_clean);
        // Preserve existing explicit opening of an existing, valid folder
        // outside the registry. Nothing was registered by passive startup.
        assert!(matches!(registry::find_by_path(installation.config(), &discovered), Err(registry::RegistryError::NotRegistered)));
        assert!(!discovered.join(".svode/index.db").exists());
        let address = open_local_project(&client, &discovered).await.unwrap();
        assert_eq!(registry::find_by_path(installation.config(), &discovered).unwrap().id, address.project_id);
        assert_eq!(open_local_project(&client, &discovered).await.unwrap(), address);
        assert_eq!(registry::read(installation.config()).unwrap().spaces.len(), 3);
        // A duplicate alias registration fences protected startup without
        // opening the ambiguous copy.
        assert_eq!(
            call(&client, RequestAddress::Host, STOP_OPERATION, json!({})).await,
            json!({"outcome": "stopping"})
        );
        assert!(server.wait().await.unwrap().success());
        drop(client);
        register(&installation, &ambiguous_alias, "ambiguous-alias", &host);
        let (mut server, client) = start_empty_demand(&installation).await;
        assert!(open_local_project(&client, &ambiguous_alias).await.is_err());
        assert!(!ambiguous.join(".svode/index.db").exists());
        assert!(!installation.config().join(".rt/service.json").exists());
        server.kill().await.unwrap();
    }).await.expect("bounded local project admission failure/recovery fixture");
}

#[tokio::test(flavor = "multi_thread")]
async fn local_catalogue_lists_and_peeks_registered_projects_without_opening_them() {
    timeout(Duration::from_secs(35), async {
        use svode_protocol::routing::names::{
            LIST_LOCAL_PROJECTS_OPERATION, LIST_OPERATION, SELECT_OPERATION, SNAPSHOT_OPERATION,
        };

        let fixture = tempfile::Builder::new()
            .prefix("sv-cat-")
            .tempdir_in("/tmp")
            .unwrap();
        let fixture_root = fixture.path().canonicalize().unwrap();
        let installation = Installation::isolated_in(&fixture_root);
        let root = fixture_root.join("projects");
        let ready = root.join("first");
        let distinct = root.join("second");
        let alias = root.join("alias");
        let missing = root.join("missing");
        let broken = root.join("broken");
        let unreadable = root.join("unreadable");
        make_project(&ready, "Same name", None);
        make_project(&distinct, "Same name", None);
        std::os::unix::fs::symlink(&ready, &alias).unwrap();
        fs::create_dir_all(&broken).unwrap();
        fs::create_dir_all(unreadable.join(".svode")).unwrap();
        fs::write(unreadable.join(".svode/config.json"), "{").unwrap();
        let host = RuntimeHost::open(installation.config()).unwrap();
        let addresses = [
            (&ready, "first"),
            (&distinct, "second"),
            (&alias, "alias"),
            (&missing, "missing"),
            (&broken, "broken"),
            (&unreadable, "unreadable"),
        ]
        .map(|(path, id)| register(&installation, path, id, &host));
        registry::touch_last_opened(installation.config(), "first").unwrap();
        let registry_file = registry::file(installation.config());
        let before = fs::read(&registry_file).unwrap();

        let (mut server, first) = start_empty_demand(&installation).await;
        let control = LocalControl::new(installation.config(), "catalogue-test");
        let second = control.join_only().await.unwrap().unwrap();
        assert_eq!(first.hello().instance_id, second.hello().instance_id);
        for client in [&first, &second] {
            assert!(
                client
                    .hello()
                    .capabilities
                    .contains(&Capability::ProjectCatalogue)
            );
            assert!(
                !client
                    .hello()
                    .capabilities
                    .contains(&Capability::ProjectSelection)
            );
            assert!(
                client
                    .hello()
                    .capabilities
                    .contains(&Capability::ProjectProvisioning)
            );
            assert!(
                client
                    .hello()
                    .capabilities
                    .contains(&Capability::ProjectRemoval)
            );
            client
                .set_signal_interest(RequestAddress::Host, Capability::ProjectCatalogue, true)
                .await
                .unwrap();
        }
        let list = call(
            &first,
            RequestAddress::Host,
            LIST_LOCAL_PROJECTS_OPERATION,
            json!({}),
        )
        .await;
        let list = list.as_array().unwrap();
        assert_eq!(list.len(), 6);
        for address in &addresses {
            let row = list
                .iter()
                .find(|row| row["id"] == address.project_id)
                .unwrap();
            assert_eq!(
                call(
                    &second,
                    RequestAddress::Host,
                    SNAPSHOT_OPERATION,
                    json!({"address":address})
                )
                .await,
                *row,
            );
            assert!(row["machineName"].is_null());
            assert!(row["machineAddress"].is_null());
        }
        let row = |id| list.iter().find(|row| row["id"] == id).unwrap();
        // With an unverified duplicate alias in the registry, protected
        // startup withholds config reads and exposes diagnostic status rows.
        assert_ne!(row("first")["path"], row("second")["path"]);
        assert_ne!(row("alias")["path"], row("first")["path"]);
        assert!(row("first")["lastOpened"].is_string());
        assert!(row("alias")["lastOpened"].is_null());
        assert_eq!(row("missing")["status"], "missing");
        assert_eq!(row("broken")["status"], "broken");
        assert_eq!(row("unreadable")["status"], "broken");
        assert_eq!(row("first")["projectRestriction"], "unverified");
        assert_eq!(row("missing")["projectRestriction"], "missingFolder");
        let records = call(&second, RequestAddress::Host, LIST_OPERATION, json!({})).await;
        for (record, address) in records.as_array().unwrap().iter().zip(&addresses) {
            assert_eq!(record["address"], json!(address));
            assert_eq!(record["path"], row(address.project_id.as_str())["path"]);
        }

        let foreign = ProjectAddress {
            machine_id: "00000000-0000-0000-0000-000000000000".parse().unwrap(),
            project_id: "first".into(),
        };
        let unknown = host.local_project_address("not-registered".into());
        for address in [foreign, unknown] {
            assert!(matches!(
                first
                    .call(
                        RequestAddress::Host,
                        SNAPSHOT_OPERATION,
                        object(json!({"address":address}))
                    )
                    .await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
        }
        assert!(matches!(
            first
                .call(
                    RequestAddress::Host,
                    SNAPSHOT_OPERATION,
                    object(json!({"address":addresses[0],"path":distinct}))
                )
                .await,
            Err(ChannelError::Operation(
                RuntimeError::InvalidParameters { .. }
            ))
        ));
        assert!(matches!(
            first
                .call_keyed(
                    RequestAddress::Host,
                    SELECT_OPERATION,
                    object(json!({"kind":"registered","address":addresses[0]})),
                    first.operation_key()
                )
                .await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
        ));

        // Paired SSH keeps its exact original capability and read semantics,
        // not the new bare local catalogue or its Home projection.
        let device = RuntimeHost::open(&fixture.path().join("client")).unwrap();
        let (paired, _bridge) = open_owner_bridge(
            &installation,
            &DeviceIdentity {
                id: device.identity().owner().device_id,
                name: "SSH fixture".into(),
            },
            Some(&first.hello().machine),
            SUPPORTED_GENERATIONS,
        )
        .await;
        let paired = paired.unwrap();
        assert!(
            paired
                .hello()
                .capabilities
                .contains(&Capability::ProjectSelection)
        );
        assert!(
            !paired
                .hello()
                .capabilities
                .contains(&Capability::ProjectCatalogue)
        );
        assert!(matches!(
            paired
                .set_signal_interest(RequestAddress::Host, Capability::ProjectCatalogue, true)
                .await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
        ));
        assert_eq!(
            call(&paired, RequestAddress::Host, LIST_OPERATION, json!({})).await,
            records
        );
        assert_eq!(
            call(
                &paired,
                RequestAddress::Host,
                SNAPSHOT_OPERATION,
                json!({"address":addresses[0]})
            )
            .await,
            *row("first")
        );
        assert!(matches!(
            paired
                .call(
                    RequestAddress::Host,
                    LIST_LOCAL_PROJECTS_OPERATION,
                    Map::new()
                )
                .await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
        ));

        // Registered metadata opens no operational index or watcher; the
        // unverified duplicate-alias catalogue remains passive.
        for (path, address) in [(&ready, &addresses[0]), (&distinct, &addresses[1])] {
            assert!(!path.join(".svode/index.db").exists());
            assert!(matches!(
                first
                    .set_signal_interest(space_scope(address, None), Capability::Pages, true)
                    .await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
        }
        assert_eq!(fs::read(&registry_file).unwrap(), before);
        assert!(!installation.config().join(".rt/service.json").exists());
        assert!(!missing.exists());

        // A write by another registry consumer is observed by both local
        // channels once, with the existing Home invalidation event and no data.
        // Protected startup refuses to adopt external registry edits without restart.
        registry::remove(installation.config(), "missing").unwrap();
        for client in [&first, &second] {
            assert!(matches!(
                timeout(Duration::from_secs(5), client.next_signal()).await.unwrap().unwrap(),
                SignalNotification::Changed {address: RequestAddress::Host, name, evidence}
                    if name == "projects:changed" && evidence.is_null()
            ));
            assert!(matches!(
                client
                    .call(
                        RequestAddress::Host,
                        SNAPSHOT_OPERATION,
                        object(json!({"address":addresses[3]}))
                    )
                    .await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
        }
        assert!(
            first
                .call(
                    RequestAddress::Host,
                    LIST_LOCAL_PROJECTS_OPERATION,
                    Map::new(),
                )
                .await
                .is_err()
        );
        assert!(
            timeout(Duration::from_millis(700), second.next_signal())
                .await
                .is_err()
        );
        // Restart on a clean registry (without the unverified duplicate alias
        // and external mutation) to verify that an explicit owning open updates
        // the registry and emits the same host invalidation to other clients.
        server.kill().await.unwrap();
        let _ = server.wait().await;
        drop((first, second, paired, _bridge));
        registry::remove(installation.config(), "alias").unwrap();
        registry::remove(installation.config(), "broken").unwrap();
        registry::remove(installation.config(), "unreadable").unwrap();
        let (mut server, first) = start_empty_demand(&installation).await;
        let second = control.join_only().await.unwrap().unwrap();
        second
            .set_signal_interest(RequestAddress::Host, Capability::ProjectCatalogue, true)
            .await
            .unwrap();
        let newly_opened = root.join("new");
        make_project(&newly_opened, "New", None);
        seed_routine_store(&newly_opened);
        let address = open_local_project(&first, &newly_opened).await.unwrap();
        assert!(matches!(
            timeout(Duration::from_secs(5), second.next_signal()).await.unwrap().unwrap(),
            SignalNotification::Changed { address: RequestAddress::Host, name, evidence}
                if name == "projects:changed" && evidence.is_null()
        ));
        assert_eq!(
            call(
                &second,
                RequestAddress::Host,
                SNAPSHOT_OPERATION,
                json!({"address":address})
            )
            .await["name"],
            "New"
        );
        assert!(!installation.config().join(".rt/service.json").exists());

        // A duplicate ID is never a selection rule, and unreadable registry
        // contents refuse catalogue reads rather than become empty.
        registry::mutate(installation.config(), |list| {
            list.spaces.push(list.spaces[0].clone());
        })
        .unwrap();
        assert!(matches!(
            first
                .call(
                    RequestAddress::Host,
                    SNAPSHOT_OPERATION,
                    object(json!({"address":addresses[0]}))
                )
                .await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        fs::write(&registry_file, "broken catalogue").unwrap();
        assert!(matches!(
            first
                .call(
                    RequestAddress::Host,
                    LIST_LOCAL_PROJECTS_OPERATION,
                    Map::new()
                )
                .await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        assert_eq!(
            fs::read_to_string(&registry_file).unwrap(),
            "broken catalogue"
        );
        server.kill().await.unwrap();
    })
    .await
    .expect("bounded native catalogue fixture");
}

#[tokio::test(flavor = "multi_thread")]
async fn local_home_automation_holds_follow_admitted_connections_and_not_work() {
    use svode_protocol::routing::names::{
        LIST_LOCAL_PROJECTS_OPERATION, LOCAL_AUTOMATION_CONTEXT, SET_LOCAL_AUTOMATION_HOLD,
    };
    use svode_runtime::lifecycle::local_automation::LocalAutomationContext;

    async fn set_hold(client: &ChannelClient, enabled: bool) {
        assert_eq!(
            call(
                client,
                RequestAddress::Host,
                SET_LOCAL_AUTOMATION_HOLD,
                json!({"enabled": enabled})
            )
            .await,
            Value::Null
        );
    }
    async fn context(client: &ChannelClient) -> LocalAutomationContext {
        serde_json::from_value(
            call(
                client,
                RequestAddress::Host,
                LOCAL_AUTOMATION_CONTEXT,
                json!({}),
            )
            .await,
        )
        .unwrap()
    }
    async fn set_and_context(client: &ChannelClient, enabled: bool) -> LocalAutomationContext {
        set_hold(client, enabled).await;
        context(client).await
    }
    async fn expect_connections(client: &ChannelClient, count: usize) -> LocalAutomationContext {
        timeout(Duration::from_secs(5), async {
            loop {
                let current = context(client).await;
                if current.active_connections == count {
                    return current;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("server releases the individual connection hold")
    }

    timeout(Duration::from_secs(35), async {
        let fixture = tempfile::Builder::new()
            .prefix("sv-hold-")
            .tempdir_in("/tmp")
            .unwrap();
        let fixture_root = fixture.path().canonicalize().unwrap();
        let installation = Installation::isolated_in(&fixture_root);
        let ready = fixture_root.join("registered");
        let distinct = fixture_root.join("other");
        let missing = fixture_root.join("missing");
        let not_registered = fixture_root.join("discovered");
        make_project(&ready, "Registered", None);
        make_project(&distinct, "Other copy", None);
        make_project(&not_registered, "Not registered", None);
        let host = RuntimeHost::open(installation.config()).unwrap();
        let first_address = register(&installation, &ready, "registered", &host);
        let second_address = register(&installation, &distinct, "other", &host);
        let missing_address = register(&installation, &missing, "missing", &host);
        let registry_file = registry::file(installation.config());
        let before = fs::read(&registry_file).unwrap();
        let (mut server, first) = start_empty_demand(&installation).await;
        let control = LocalControl::new(installation.config(), "home-automation-test");
        let second = control.join_only().await.unwrap().unwrap();
        let observer = ChannelClient::connect(
            local::connect(installation.config()).await.unwrap(),
            ClientHello {
                generations: SUPPORTED_GENERATIONS,
                client_class: ClientClass::Cli,
                build: "short-cli-test".into(),
            },
        )
        .await
        .unwrap();
        for client in [&first, &second, &observer] {
            assert_eq!(client.hello().instance_id, first.hello().instance_id);
            assert!(
                client
                    .hello()
                    .capabilities
                    .contains(&Capability::LocalAutomationHold)
            );
        }
        assert_eq!(
            context(&observer).await,
            LocalAutomationContext {
                active_connections: 0,
                candidates: vec![]
            }
        );
        // Passive catalogue/signals, not even a Desktop-class Hello, enrols no hold.
        call(
            &first,
            RequestAddress::Host,
            LIST_LOCAL_PROJECTS_OPERATION,
            json!({}),
        )
        .await;
        first
            .set_signal_interest(RequestAddress::Host, Capability::ProjectCatalogue, true)
            .await
            .unwrap();
        assert_eq!(context(&observer).await.active_connections, 0);
        let device_host = RuntimeHost::open(fixture.path().join("device").as_path()).unwrap();
        let (paired, bridge) = open_owner_bridge(
            &installation,
            &DeviceIdentity {
                id: device_host.identity().owner().device_id,
                name: "SSH fixture".into(),
            },
            Some(&first.hello().machine),
            SUPPORTED_GENERATIONS,
        )
        .await;
        let paired = paired.unwrap();
        assert!(
            !paired
                .hello()
                .capabilities
                .contains(&Capability::LocalAutomationHold)
        );
        assert!(matches!(
            paired
                .call(
                    RequestAddress::Host,
                    SET_LOCAL_AUTOMATION_HOLD,
                    object(json!({"enabled":true}))
                )
                .await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
        ));
        assert_eq!(context(&observer).await.active_connections, 0);

        let held = set_and_context(&first, true).await;
        assert_eq!(held.active_connections, 1);
        let expected = [
            first_address.clone(),
            second_address.clone(),
            missing_address.clone(),
        ];
        assert_eq!(
            held.candidates
                .iter()
                .map(|record| record.address.clone())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            held.candidates[0].path,
            svode_core::system_path::user_facing_path(&ready)
        );
        // A broken catalogue does not prevent the admitted client's hold.
        fs::write(&registry_file, "{").unwrap();
        set_hold(&first, true).await;
        set_hold(&second, true).await;
        assert!(matches!(
            observer.call(RequestAddress::Host, LOCAL_AUTOMATION_CONTEXT, Map::new()).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));
        set_hold(&second, false).await;
        fs::write(&registry_file, &before).unwrap();
        assert_eq!(context(&observer).await, held);
        assert_eq!(
            set_and_context(&first, true).await,
            held,
            "a connection owns at most one hold"
        );
        assert_eq!(set_and_context(&second, true).await.active_connections, 2);
        assert_eq!(context(&observer).await.active_connections, 2);
        assert!(
            status(&observer).await.unwrap().work.is_empty(),
            "client interest is not accepted work"
        );

        // Holding the Home context does not open any project and
        // does not change the independent permanent-service policy.
        assert_eq!(fs::read(&registry_file).unwrap(), before);
        assert!(!installation.config().join(".rt/service.json").exists());
        for (path, address) in [(&ready, &first_address), (&distinct, &second_address)] {
            assert!(!path.join(".svode/index.db").exists());
            // Explicit Home Search can read saved Space metadata without
            // admitting an operational route. Interest still requires one;
            // paired callers cannot use the local registered-source exception.
            assert_eq!(
                observer
                    .call(project_scope(address), "list_spaces", Map::new())
                    .await
                    .unwrap(),
                json!([])
            );
            assert!(matches!(
                observer
                    .set_signal_interest(project_scope(address), Capability::ProjectDetails, true)
                    .await,
                Err(ChannelError::Operation(RuntimeError::AddressDenied))
            ));
            for (operation, params) in [
                ("list_spaces", Map::new()),
                ("get_knowledge_documents", Map::new()),
                ("reindex_project", Map::new()),
                ("project_path_exists", object(json!({"path":"."}))),
            ] {
                assert!(matches!(
                    paired.call(project_scope(address), operation, params).await,
                    Err(ChannelError::Operation(RuntimeError::AddressDenied))
                ));
            }
            assert!(!path.join(".svode/index.db").exists());
            let probe = LocalOwner::embedded(&host).unwrap();
            assert!(matches!(
                probe.claim_project(path),
                Err(LocalError::ProjectOwned(owner)) if owner.instance_id == first.hello().instance_id
            ));
        }

        // Restarting after removing the missing entry and adding a verified
        // project updates the scheduler seam cleanly.
        server.kill().await.unwrap();
        let _ = server.wait().await;
        drop((first, second, observer, paired, bridge));
        seed_routine_store(&not_registered);
        registry::remove(installation.config(), "missing").unwrap();
        let explicit = register(&installation, &not_registered, "newly-listed", &host);
        let (mut server, first) = start_empty_demand(&installation).await;
        let second = control.join_only().await.unwrap().unwrap();
        let observer = ChannelClient::connect(
            local::connect(installation.config()).await.unwrap(),
            ClientHello {
                generations: SUPPORTED_GENERATIONS,
                client_class: ClientClass::Cli,
                build: "short-cli-test".into(),
            },
        )
        .await
        .unwrap();
        set_hold(&first, true).await;
        set_hold(&second, true).await;
        let after = context(&observer).await;
        let _ = missing_address;
        assert_eq!(after.active_connections, 2);
        assert_eq!(
            after
                .candidates
                .iter()
                .map(|record| record.address.clone())
                .collect::<Vec<_>>(),
            [first_address.clone(), second_address.clone(), explicit]
        );
        let updated_registry = fs::read(&registry_file).unwrap();

        // Drop one client; the other continues to hold this context beyond
        // idle grace without claiming a project window or accepting work.
        drop(first);
        assert_eq!(expect_connections(&observer, 1).await.candidates.len(), 3);
        drop(observer);
        tokio::time::sleep(Duration::from_millis(3400)).await;
        assert!(server.try_wait().unwrap().is_none());
        let observer = control.join_only().await.unwrap().unwrap();
        assert_eq!(context(&observer).await.active_connections, 1);
        assert_eq!(set_and_context(&second, false).await.active_connections, 0);
        assert!(context(&observer).await.candidates.is_empty());
        assert!(status(&observer).await.unwrap().work.is_empty());
        // Re-enrol then simulate abrupt disconnect of the final local
        // Desktop. Paired/short observer connections are not eligibility.
        assert_eq!(set_and_context(&second, true).await.active_connections, 1);
        drop(second);
        assert!(expect_connections(&observer, 0).await.candidates.is_empty());
        assert_eq!(fs::read(&registry_file).unwrap(), updated_registry);
        assert!(!installation.config().join(".rt/service.json").exists());
        drop(observer);
        assert!(
            timeout(Duration::from_secs(8), server.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(control.join_only().await.unwrap().is_none());

        let (mut next, client) = start_empty_demand(&installation).await;
        assert_eq!(set_and_context(&client, true).await.active_connections, 1);
        let report = status(&client).await.unwrap();
        assert!(report.work.is_empty());
        // Deliberate Stop remains independent of client interest.
        assert_eq!(
            control.stop(None).await.unwrap(),
            Some(StopOutcome::Stopping)
        );
        assert!(
            timeout(Duration::from_secs(8), next.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        timeout(Duration::from_secs(2), client.closed())
            .await
            .unwrap();
        assert!(control.join_only().await.unwrap().is_none());
        assert_eq!(fs::read(&registry_file).unwrap(), updated_registry);
    })
    .await
    .expect("bounded native Home automation fixture");
}

async fn start_empty_demand(installation: &Installation) -> (Child, ChannelClient) {
    installation.ensure_server_profile();
    // Use Phase 2's supervised server entrypoint without installing an OS job in CI.
    let launch = local::lock_startup(installation.config()).await.unwrap();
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
    let mut runtime = installation
        .command(&[])
        .arg("--serve-on-demand")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let direct = connect(installation, &mut runtime).await;
    (runtime, direct)
}

async fn connect_bridge(installation: &Installation, flags: &[&str]) -> (ChannelClient, Child) {
    let mut process = spawn_bridge(installation, flags);
    let mut output = BufReader::new(process.stdout.take().unwrap());
    wait_for_ready(&mut output, Duration::from_secs(4))
        .await
        .unwrap();
    let input = process.stdin.take().unwrap();
    let client = ChannelClient::connect(
        join(output, input),
        ClientHello {
            generations: SUPPORTED_GENERATIONS,
            client_class: ClientClass::Desktop,
            build: "stdio-bridge-test".into(),
        },
    )
    .await
    .unwrap();
    (client, process)
}

fn spawn_bridge(installation: &Installation, flags: &[&str]) -> Child {
    installation
        .command(&[])
        .arg("stdio-bridge")
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_owner_devices_share_one_profile_across_runtime_instances() {
    timeout(Duration::from_secs(35), exercise_owner_devices())
        .await
        .expect("owner handshakes finish within the test budget");
}

async fn exercise_owner_devices() {
    let installation = Installation::isolated();
    let (mut runtime, direct) = start_empty_demand(&installation).await;
    let machine = direct.hello().machine.clone();
    let instance = direct.hello().instance_id;
    let local = direct.hello().caller;
    let local_capabilities = [
        Capability::Pages,
        Capability::ProjectDetails,
        Capability::Spaces,
        Capability::Index,
        Capability::Git,
        Capability::RepositoryAccess,
        Capability::Collections,
        Capability::Attachments,
        Capability::ContentSource,
        Capability::AttachmentImport,
        Capability::SessionAttachments,
        Capability::AppManifest,
        Capability::AppProcess,
        Capability::DeviceAgents,
        Capability::AgentContext,
        Capability::Actors,
        Capability::RoutineDefinitions,
        Capability::Mcp,
        Capability::Storage,
        Capability::Variables,
        Capability::Navigation,
        Capability::PersonalViewQuery,
        Capability::Terminals,
        Capability::AgentSessions,
        Capability::Routines,
        Capability::NavigationExpansion,
        Capability::ProjectProvisioning,
        Capability::ProjectRemoval,
        Capability::LocalProjectOpen,
        Capability::Lifecycle,
        Capability::LocalAgentSignIn,
        Capability::ProjectCatalogue,
        Capability::LocalAutomationHold,
        Capability::LocalMcpActiveContext,
        Capability::RoutineRestartConfirmation,
        Capability::AgentDelegation,
        Capability::AgentDelegationActivation,
    ];
    assert_eq!(direct.hello().capabilities, local_capabilities);
    assert_eq!(direct.owner_profile_at_handshake(), None);

    let devices = ["Notebook", "Workstation"].map(|name| {
        let client_config = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(client_config.path()).unwrap();
        DeviceIdentity {
            id: host.identity().owner().device_id,
            name: name.into(),
        }
    });
    let ((first, _first_bridge), (second, _second_bridge)) = tokio::join!(
        open_owner_bridge(&installation, &devices[0], None, SUPPORTED_GENERATIONS),
        open_owner_bridge(
            &installation,
            &devices[1],
            Some(&machine),
            SUPPORTED_GENERATIONS
        )
    );
    let first = first.unwrap();
    let second = second.unwrap();
    for (client, device) in [(&first, &devices[0]), (&second, &devices[1])] {
        assert_eq!(client.hello().caller.participant_id, local.participant_id);
        assert_eq!(client.hello().caller.device_id, device.id);
        assert_ne!(client.hello().caller.device_id, local.device_id);
        assert_eq!(client.hello().instance_id, instance);
        assert_eq!(client.owner_profile_at_handshake(), None);
        assert!(
            !client
                .hello()
                .capabilities
                .contains(&Capability::RoutineRestartConfirmation)
        );
        // Private native sign-in belongs only to the authenticated local OS client.
        assert!(
            !client
                .hello()
                .capabilities
                .contains(&Capability::LocalAgentSignIn)
        );
        assert!(
            !client
                .hello()
                .capabilities
                .contains(&Capability::NavigationExpansion)
        );
    }

    let profile = ParticipantProfile {
        name: "Confirmed author".into(),
        email: "author@example.test".into(),
    };
    assert!(matches!(
        direct
            .call(
                RequestAddress::Host,
                "confirm_owner_profile",
                object(json!({"profile": profile})),
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
    ));
    let claimed_identity = Map::from_iter([
        ("profile".into(), json!(profile)),
        ("deviceId".into(), json!(devices[0].id)),
    ]);
    assert!(matches!(
        second
            .call(
                RequestAddress::Host,
                "confirm_owner_profile",
                claimed_identity
            )
            .await,
        Err(ChannelError::Operation(
            RuntimeError::InvalidParameters { .. }
        ))
    ));
    assert_eq!(
        first.confirm_owner_profile(&profile).await.unwrap(),
        profile
    );
    assert_eq!(
        second.confirm_owner_profile(&profile).await.unwrap(),
        profile
    );

    let incompatible = Generations { min: 2, max: 3 };
    let identity_file = installation.config().join("runtime-identity.json");
    let saved = fs::read(&identity_file).unwrap();
    let unused = DeviceIdentity {
        id: local.device_id,
        name: "Never registered".into(),
    };
    let (rejected, _bridge) = open_owner_bridge(&installation, &unused, None, incompatible).await;
    assert!(matches!(
        rejected,
        Err(ChannelError::Rejected(Rejection::IncompatibleGenerations { client, runtime }))
            if client == incompatible && runtime == SUPPORTED_GENERATIONS
    ));
    assert_eq!(fs::read(&identity_file).unwrap(), saved);

    let stopped = call(&direct, RequestAddress::Host, STOP_OPERATION, json!({})).await;
    assert_eq!(stopped, json!({"outcome": "stopping"}));
    assert!(runtime.wait().await.unwrap().success());
    let (mut runtime, direct) = start_empty_demand(&installation).await;
    let (returning, _bridge) = open_owner_bridge(
        &installation,
        &devices[1],
        Some(&machine),
        SUPPORTED_GENERATIONS,
    )
    .await;
    let returning = returning.unwrap();
    assert_eq!(direct.hello().caller, local);
    assert_eq!(direct.hello().capabilities, local_capabilities);
    assert_eq!(direct.owner_profile_at_handshake(), None);
    assert_eq!(returning.hello().machine, machine);
    assert_ne!(returning.hello().instance_id, instance);
    assert_eq!(returning.hello().caller, second.hello().caller);
    assert_eq!(returning.owner_profile_at_handshake(), Some(&profile));

    let other = Installation::isolated();
    let (mut other_runtime, other_local) = start_empty_demand(&other).await;
    let other_machine = other_local.hello().machine.id;
    let other_identity = other.config().join("runtime-identity.json");
    let before = fs::read(&other_identity).unwrap();
    let (rejected, _bridge) =
        open_owner_bridge(&other, &devices[1], Some(&machine), SUPPORTED_GENERATIONS).await;
    assert!(matches!(
        rejected,
        Err(ChannelError::Rejected(Rejection::MachineChanged { expected, actual }))
            if expected == machine.id && actual == other_machine
    ));
    assert_eq!(fs::read(other_identity).unwrap(), before);
    for (client, runtime) in [(&direct, &mut runtime), (&other_local, &mut other_runtime)] {
        let stopped = call(client, RequestAddress::Host, STOP_OPERATION, json!({})).await;
        assert_eq!(stopped, json!({"outcome": "stopping"}));
        assert!(runtime.wait().await.unwrap().success());
    }
}

async fn open_owner_bridge(
    installation: &Installation,
    device: &DeviceIdentity,
    expected_machine: Option<&svode_protocol::MachineIdentity>,
    generations: Generations,
) -> (Result<ChannelClient, ChannelError>, Child) {
    let mut process = spawn_bridge(installation, &["--join-only"]);
    let mut output = BufReader::new(process.stdout.take().unwrap());
    wait_for_ready(&mut output, Duration::from_secs(4))
        .await
        .unwrap();
    let result = ChannelClient::connect_owner(
        join(output, process.stdin.take().unwrap()),
        ClientHello {
            generations,
            client_class: ClientClass::Desktop,
            build: "owner-device-bridge-test".into(),
        },
        device.clone(),
        expected_machine.map(|machine| machine.id),
    )
    .await;
    (result, process)
}

#[tokio::test(flavor = "multi_thread")]
async fn two_byte_clients_share_real_project_and_session_owners() {
    timeout(Duration::from_secs(55), exercise_process())
        .await
        .expect("process scenarios finish within their retry budget");
}

async fn exercise_process() {
    let installation = Installation::isolated();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("primary");
    let other = fixture.path().join("other");
    let unserved = fixture.path().join("unserved");
    let origin = make_project(&project, "Primary", Some("notes"));
    make_project(&other, "Other", None);
    make_project(&unserved, "Unserved", None);
    let notes = project.join("notes");
    let file = notes.join("Diary.md");
    fs::write(&file, "Initial body\n").unwrap();

    let embedded = RuntimeHost::open(installation.config()).unwrap();
    let primary = register(&installation, &project, "primary", &embedded);
    let alias = fixture.path().join("registered-alias");
    std::os::unix::fs::symlink(&other, &alias).unwrap();
    let other_address = register(&installation, &alias, "other", &embedded);
    let denied = register(&installation, &unserved, "unserved", &embedded);
    let release_turn = fixture.path().join("finish-turn");
    let agent = acp::install(
        &installation.data,
        installation.config(),
        fixture.path(),
        &release_turn,
    );

    let projects = [project.as_path(), other.as_path()];
    let mut process = installation
        .command(&projects)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let first = connect(&installation, &mut process).await;
    let second = connect(&installation, &mut process).await;
    assert_eq!(first.hello().instance_id, second.hello().instance_id);
    assert_ne!(first.hello().instance_id, embedded.identity().instance_id);
    assert_eq!(first.hello().machine.id, embedded.identity().machine.id);
    assert_eq!(first.caller_identity(), embedded.identity().owner());
    assert_eq!(
        first.hello().capabilities,
        [
            Capability::Pages,
            Capability::ProjectDetails,
            Capability::Spaces,
            Capability::Index,
            Capability::Git,
            Capability::RepositoryAccess,
            Capability::Collections,
            Capability::Attachments,
            Capability::ContentSource,
            Capability::AttachmentImport,
            Capability::SessionAttachments,
            Capability::AppManifest,
            Capability::AppProcess,
            Capability::DeviceAgents,
            Capability::AgentContext,
            Capability::Actors,
            Capability::RoutineDefinitions,
            Capability::Mcp,
            Capability::Storage,
            Capability::Variables,
            Capability::Navigation,
            Capability::PersonalViewQuery,
            Capability::Terminals,
            Capability::AgentSessions,
            Capability::Routines,
            Capability::NavigationExpansion,
            Capability::ProjectProvisioning,
            Capability::ProjectRemoval,
            Capability::LocalProjectOpen,
            Capability::Lifecycle,
            Capability::LocalAgentSignIn,
            Capability::ProjectCatalogue,
            Capability::LocalAutomationHold,
            Capability::LocalMcpActiveContext,
            Capability::RoutineRestartConfirmation,
            Capability::AgentDelegation,
            Capability::AgentDelegationActivation,
        ]
    );

    let joined = installation.command(&projects).output().await.unwrap();
    assert!(joined.status.success(), "{joined:?}");
    assert!(
        String::from_utf8_lossy(&joined.stdout).contains(&first.hello().instance_id.to_string())
    );
    let embedded_claim = LocalOwner::embedded(&embedded).unwrap();
    assert!(matches!(
        embedded_claim.claim_project(&project),
        Err(LocalError::ProjectOwned(owner))
        if owner.placement == Placement::Standalone && owner.instance_id == first.hello().instance_id
    ));

    let project_target = project_scope(&primary);
    let other_target = project_scope(&other_address);
    let space = space_scope(&primary, origin.clone());
    let other_root = space_scope(&other_address, None);
    let listed = call(&first, project_target.clone(), "list_spaces", json!({})).await;
    assert_eq!(listed[0]["id"], origin.as_deref().unwrap());
    let config = call(&first, other_root, "get_space_config", json!({})).await;
    assert_eq!(config["name"], "Other");

    assert!(matches!(
        first
            .call(
                space_scope(&denied, None),
                "read_page",
                object(json!({"path": "README.md"}))
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    assert!(matches!(
        first
            .call(project_target.clone(), "search_index", Map::new())
            .await,
        Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
    ));
    for operation in pages::Operation::ALL {
        assert_eq!(operation.capability(), Capability::Pages);
        assert!(!operation.uses_channel_stream(), "{operation:?}");
    }
    for operation in project_details::Operation::ALL {
        assert_eq!(operation.capability(), Capability::ProjectDetails);
    }
    let activity_adapters: Vec<_> = agent_sessions::Operation::ALL
        .iter()
        .filter(|operation| operation.uses_channel_stream())
        .map(|operation| operation.name())
        .collect();
    assert_eq!(
        activity_adapters,
        ["agent_runtime_subscribe", "agent_runtime_unsubscribe"]
    );

    assert_structural_operations(&first, &project_target, &space, &notes).await;

    for client in [&first, &second] {
        client
            .set_signal_interest(space.clone(), Capability::Pages, true)
            .await
            .unwrap();
        call(client, space.clone(), "watch_space", json!({})).await;
    }
    let tree = call(&first, space.clone(), "list_tree_children", json!({})).await;
    assert!(
        tree.as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["path"] == "Diary.md")
    );
    let page = call(
        &first,
        space.clone(),
        "read_page",
        json!({"path": "Diary.md"}),
    )
    .await;
    assert_eq!(
        page,
        call(
            &second,
            space.clone(),
            "read_page",
            json!({"path": "Diary.md"})
        )
        .await
    );
    let version = page["source_version"].as_str().unwrap();
    let large = "shared source ".repeat(3500);
    let saved = call(
        &first,
        space.clone(),
        "write_page_body",
        json!({"path": "Diary.md", "content": large, "sourceVersion": version}),
    )
    .await;
    let nonce = saved["writeNonce"]
        .as_str()
        .or_else(|| saved["write_nonce"].as_str())
        .unwrap();
    let internal = file_signal(&second, &space, "Diary.md", Some(nonce)).await;
    assert_eq!(internal["writeNonce"], nonce);
    let saved_body = call(
        &second,
        space.clone(),
        "read_page",
        json!({"path": "Diary.md"}),
    )
    .await;
    assert_eq!(saved_body["body"], large);

    assert!(matches!(
        second.call(space.clone(), "write_page_body", object(json!({
            "path": "Diary.md", "content": "would overwrite", "sourceVersion": version,
        }))).await,
        Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "source_stale"
    ));
    let link = notes.join("escape");
    std::os::unix::fs::symlink(&unserved, link).unwrap();
    assert!(matches!(
        first
            .call(
                space.clone(),
                "get_scope_owner_facts",
                object(json!({"path": "escape/README.md"}))
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));

    // An external process replaces the source after both subscriptions'
    // initial reads. Both clients must see the same invalidation.
    let _ = file_signal(&first, &space, "Diary.md", Some(nonce)).await;
    // Keep only the first client's watch lease. The second still receives
    // invalidations through a passive Pages subscription.
    call(&second, space.clone(), "unwatch_space", json!({})).await;
    call(
        &second,
        space.clone(),
        "watch_space",
        json!({"watchFiles":false}),
    )
    .await;
    Command::new("/bin/sh")
        .args([
            "-c",
            "printf '%s\\n' 'External body' > \"$1\"; mv \"$1\" \"$2\"",
            "replace",
        ])
        .arg(notes.join("replacement.tmp"))
        .arg(&file)
        .status()
        .map(|status| assert!(status.success()))
        .unwrap();
    let (a, b) = tokio::join!(
        file_signal(&first, &space, "Diary.md", None),
        file_signal(&second, &space, "Diary.md", None)
    );
    assert_eq!(a["writeNonce"], Value::Null);
    assert_eq!(b["writeNonce"], Value::Null);
    let page = call(
        &second,
        space.clone(),
        "read_page",
        json!({"path": "Diary.md"}),
    )
    .await;
    assert_eq!(page["body"].as_str().unwrap().trim(), "External body");

    let draft = call(
        &first,
        space.clone(),
        "agent_runtime_hold_draft",
        json!({"agent": agent}),
    )
    .await;
    let hold = draft["hold"]
        .as_u64()
        .expect("connection held by the draft");
    // An OS-local caller can explicitly link to an existing absolute file
    // on its own machine. A portable project address still cannot escape
    // the selected source; the separate prepared import fixture checks the
    // local link and paired denial paths.
    let bad_prompt = json!({
        "agent": agent, "settings": [], "hold": hold,
        "prompt": [{"type": "file", "path": "../unserved/README.md", "name": "Other"}]
    });
    assert!(matches!(
        first.call_keyed(space.clone(), "agent_runtime_start_session", object(bad_prompt), first.operation_key()).await,
        Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "path_not_accessible"
    ));
    let key = first.operation_key();
    let request = object(json!({
        "agent": agent, "settings": [], "hold": hold,
        "prompt": [{"type": "text", "text": "One turn"}]
    }));
    let started = first
        .call_keyed(
            space.clone(),
            "agent_runtime_start_session",
            request.clone(),
            key.clone(),
        )
        .await
        .unwrap();
    assert_eq!(started["outcome"], "started", "{started:?}");
    let repeated = second
        .call_keyed(space, "agent_runtime_start_session", request, key)
        .await
        .unwrap();
    assert_eq!(started, repeated);
    let session: SessionKey = serde_json::from_value(started["session"].clone()).unwrap();
    wait_for_file(&release_turn.with_extension("entered")).await;
    assert_eq!(
        fs::read_to_string(release_turn.with_extension("entered")).unwrap(),
        "One turn"
    );

    let device = DeviceIdentity {
        id: RuntimeHost::open(tempfile::tempdir().unwrap().path())
            .unwrap()
            .identity()
            .owner()
            .device_id,
        name: "Removal client".into(),
    };
    let (remover, _removal_bridge) = open_owner_bridge(
        &installation,
        &device,
        Some(&first.hello().machine),
        SUPPORTED_GENERATIONS,
    )
    .await;
    let remover = remover.unwrap();
    remover
        .confirm_owner_profile(&ParticipantProfile {
            name: "Owner".into(),
            email: "owner@example.test".into(),
        })
        .await
        .unwrap();
    let removing = object(json!({"id": "primary", "hostAddress": primary, "deleteFiles": false}));
    let registry_before = fs::read(registry::file(installation.config())).unwrap();
    let denied_removal = remover
        .call(RequestAddress::Host, "delete_project", removing.clone())
        .await;
    let Err(ChannelError::Operation(RuntimeError::Operation { code, evidence })) = denied_removal
    else {
        panic!("live turn must refuse removal: {denied_removal:?}");
    };
    assert_eq!(code, "project_live_work");
    assert!(
        evidence["work"]
            .as_array()
            .unwrap()
            .iter()
            .any(|work| work["kind"] == "agent_turn")
    );
    assert_eq!(
        fs::read(registry::file(installation.config())).unwrap(),
        registry_before
    );
    assert!(notes.join("Diary.md").exists());
    assert!(matches!(
        first
            .call(RequestAddress::Host, "delete_project", removing.clone())
            .await,
        Err(ChannelError::Operation(RuntimeError::Operation {code,..})) if code == "project_live_work"
    ));

    assert!(matches!(
        second
            .follow(
                other_target.clone(),
                Capability::AgentSessions,
                session.origin_storage_key(),
                None
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::Operation { .. }))
    ));
    assert!(matches!(
        second
            .call(
                other_target,
                "agent_runtime_cancel",
                object(json!({"session": session}))
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::Operation { .. }))
    ));
    let catalog = call(
        &second,
        project_target.clone(),
        "agent_sessions_list",
        json!({}),
    )
    .await;
    let rows = catalog["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{catalog:?}");
    assert_eq!(rows[0]["id"], started["sessionId"]);
    assert_eq!(rows[0]["spaceId"].as_str(), origin.as_deref());
    assert_eq!(rows[0]["owner"], catalog["owner"]);
    assert_eq!(
        catalog["owner"]["machineId"],
        json!(second.hello().machine.id)
    );
    assert_eq!(
        catalog["owner"]["participantId"],
        json!(second.hello().caller.participant_id)
    );

    let stream_object = session.origin_storage_key();
    // Wait for the first ACP update to be folded into the owner before
    // comparing the two snapshots of its paused turn.
    let mut before = second
        .follow(
            project_target.clone(),
            Capability::AgentSessions,
            stream_object.clone(),
            None,
        )
        .await
        .unwrap();
    loop {
        let item = before.next().await.unwrap().unwrap();
        let value = match item {
            PositionedItem::Snapshot { value, .. } | PositionedItem::Delta { value, .. } => value,
            PositionedItem::Gap => continue,
        };
        if value.to_string().contains("Before disconnect.") {
            break;
        }
    }
    drop(before);
    let mut left = first
        .follow(
            project_target.clone(),
            Capability::AgentSessions,
            stream_object.clone(),
            None,
        )
        .await
        .unwrap();
    let mut right = second
        .follow(
            project_target.clone(),
            Capability::AgentSessions,
            stream_object.clone(),
            None,
        )
        .await
        .unwrap();
    let left_snapshot = snapshot(left.next().await.unwrap().unwrap());
    let mut snapshot_after = snapshot(right.next().await.unwrap().unwrap());
    assert_eq!(left_snapshot, snapshot_after);
    assert_eq!(snapshot_after.turn.phase, TurnPhase::Running);
    drop(left);
    drop(first);
    fs::write(&release_turn, []).unwrap();
    while snapshot_after.turn.phase != TurnPhase::None {
        let PositionedItem::Delta { position, value } = right.next().await.unwrap().unwrap() else {
            panic!("the connected second client receives consecutive live deltas");
        };
        let delta: SessionDelta = serde_json::from_value(value).unwrap();
        assert_eq!(delta.seq, position);
        assert!(snapshot_after.apply(&delta));
    }
    assert!(
        serde_json::to_string(&snapshot_after)
            .unwrap()
            .contains("After disconnect.")
    );
    assert_eq!(snapshot_after.session, session);
    let resume = right.resume_position();
    let returned = connect(&installation, &mut process).await;
    let mut resumed = returned
        .follow(
            project_target.clone(),
            Capability::AgentSessions,
            stream_object,
            resume,
        )
        .await
        .unwrap();
    assert_eq!(
        snapshot(resumed.next().await.unwrap().unwrap()),
        snapshot_after
    );

    // A fresh client opens the same session and sends a second prompt;
    // another client can follow and answer the provider's pending request.
    let opened = call(
        &returned,
        project_target.clone(),
        "agent_runtime_open_session",
        json!({"sessionId": started["sessionId"], "intent":"read","settings":[]}),
    )
    .await;
    assert_eq!(opened["outcome"], "opened");
    let continuation = returned.call_keyed(project_target.clone(), "agent_runtime_prompt",
        object(json!({"session": opened["session"], "prompt":[{"type":"text","text":"Ask for permission"}]})),
        returned.operation_key()).await.unwrap();
    assert!(continuation.is_string(), "{continuation:?}");
    while snapshot_after.pending.is_none() {
        let item = right.next().await.unwrap().unwrap();
        if let PositionedItem::Delta { position, value } = item {
            let delta: SessionDelta = serde_json::from_value(value).unwrap();
            assert_eq!(delta.seq, position);
            assert!(snapshot_after.apply(&delta));
        }
    }
    let pending = snapshot_after.pending.as_ref().unwrap().id.clone();
    let answered = call(&second, project_target.clone(), "agent_runtime_answer",
        json!({"session":session,"interaction":pending,"answer":{"type":"option","optionId":"allow"}})).await;
    assert_eq!(answered["outcome"], "accepted");
    while snapshot_after.turn.phase != TurnPhase::None {
        let item = right.next().await.unwrap().unwrap();
        if let PositionedItem::Delta { position, value } = item {
            let delta: SessionDelta = serde_json::from_value(value).unwrap();
            assert_eq!(delta.seq, position);
            assert!(snapshot_after.apply(&delta));
        }
    }
    assert!(
        serde_json::to_string(&snapshot_after)
            .unwrap()
            .contains("Permission answered.")
    );
    drop(resumed);
    drop(right);
    assert_project_signals(&second, &primary, &project).await;
    timeout(Duration::from_secs(10), async {
        loop {
            match remover
                .call(RequestAddress::Host, "delete_project", removing.clone())
                .await
            {
                Ok(_) => break,
                Err(ChannelError::Operation(RuntimeError::Operation { code, .. }))
                    if code == "project_live_work" =>
                {
                    // A continuing background Git operation is a live refusal too.
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                result => panic!("confirmed removal: {result:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(
        registry::find(installation.config(), "primary")
            .unwrap()
            .is_none()
    );
    assert!(project.join("notes/Diary.md").exists());
    assert!(
        registry::find(installation.config(), "other")
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        returned
            .call(project_target.clone(), "list_spaces", Map::new())
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    assert!(embedded_claim.claim_project(&project).is_ok());
    timeout(Duration::from_secs(5), async {
        loop {
            if let SignalNotification::Changed { address, name, .. } =
                second.next_signal().await.unwrap()
                && name == "project:retired"
            {
                assert_eq!(address, project_target);
                break;
            }
        }
    })
    .await
    .unwrap();
    drop(remover);
    drop(returned);
    drop(second);
    let pid = process.id().unwrap().to_string();
    assert!(
        Command::new("/bin/kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    assert!(process.wait().await.unwrap().success());
    assert!(embedded_claim.claim_project(&project).is_ok());
}

async fn assert_structural_operations(
    client: &ChannelClient,
    project: &RequestAddress,
    space: &RequestAddress,
    directory: &Path,
) {
    let created = client
        .call_keyed(
            space.clone(),
            "create_page",
            object(json!({ "title": "Created" })),
            client.operation_key(),
        )
        .await
        .unwrap();
    let path = created["path"].as_str().unwrap();
    assert!(directory.join(path).is_file());
    let target = "Renamed.md";
    assert!(matches!(
        client.call(space.clone(), "rename_content", object(json!({ "from": path, "to": target }))).await,
        Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "title_rename_required"
    ));
    call(
        client,
        space.clone(),
        "update_page_field",
        json!({ "filePath": path, "field": "title", "value": "Renamed" }),
    )
    .await;
    assert!(!directory.join(path).exists());
    assert!(directory.join(target).is_file());
    let link = call(
        client,
        project.clone(),
        "make_relative_link",
        json!({
            "sourceDocPath": "notes/Diary.md", "targetDocPath": "notes/Renamed.md",
        }),
    )
    .await;
    assert_eq!(link, target);
}

async fn assert_project_signals(
    client: &ChannelClient,
    project: &ProjectAddress,
    _directory: &Path,
) {
    let target = project_scope(project);
    client
        .set_signal_interest(target.clone(), Capability::ProjectDetails, true)
        .await
        .unwrap();
    call(client, space_scope(project, None), "watch_space", json!({})).await;
    let added = client
        .call_keyed(
            target.clone(),
            "create_space",
            object(json!({
                "name": "Extra",
                "icon": "",
                "folderName": "extra",
                "gitType": "inline",
            })),
            client.operation_key(),
        )
        .await
        .unwrap();
    let added_id = added["id"].as_str().unwrap().to_owned();
    timeout(Duration::from_secs(10), async {
        loop {
            if let SignalNotification::Changed {
                address,
                name,
                evidence,
            } = client.next_signal().await.unwrap()
                && address == target
                && name == "space:added"
            {
                assert_eq!(evidence["spaceId"], added_id);
                break;
            }
        }
    })
    .await
    .expect("metadata subscribers receive a new Space");
    let listed = call(client, target, "list_spaces", json!({})).await;
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|space| space["id"] == added_id)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_spaces_search_and_project_removal_use_the_host_copy() {
    timeout(Duration::from_secs(45), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("primary");
        let other = fixture.path().join("other");
        let child = make_project(&project, "Primary", Some("notes")).unwrap();
        make_project(&other, "Other", None);
        let host = RuntimeHost::open(installation.config()).unwrap();
        let primary = register(&installation, &project, "primary", &host);
        let other_address = register(&installation, &other, "other", &host);
        let notes = project.join("notes");
        let origin = fixture.path().join("origin");
        make_project(&origin, "Clone source", None);
        fs::write(origin.join("Origin.md"), "A host repository source.").unwrap();
        assert!(Command::new("git").arg("-C").arg(&origin)
            .args(["add", "."]).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&origin)
            .args(["-c","user.name=Fixture","-c","user.email=fixture@example.test","commit","-qm","Fixture"]).status().unwrap().success());
        let url = "https://example.invalid/svode-local-fixture";
        let rewrite = format!("url.file://{}.insteadOf", origin.display());
        let mut process = installation
            .command(&[project.as_path()])
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", rewrite)
            .env("GIT_CONFIG_VALUE_0", url)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let local = connect(&installation, &mut process).await;
        let device = DeviceIdentity {
            id: RuntimeHost::open(tempfile::tempdir().unwrap().path())
                .unwrap()
                .identity()
                .owner()
                .device_id,
            name: "Structure client".into(),
        };
        let (remote, _bridge) = open_owner_bridge(
            &installation,
            &device,
            Some(&local.hello().machine),
            SUPPORTED_GENERATIONS,
        )
        .await;
        let remote = remote.unwrap();
        remote
            .confirm_owner_profile(&ParticipantProfile {
                name: "Author".into(),
                email: "author@example.test".into(),
            })
            .await
            .unwrap();
        let target = project_scope(&primary);
        let space = space_scope(&primary, Some(child.clone()));
        assert!(remote.hello().capabilities.contains(&Capability::Index));
        assert!(remote.hello().capabilities.contains(&Capability::Spaces));
        assert!(
            remote
                .hello()
                .capabilities
                .contains(&Capability::ProjectRemoval)
        );
        let listed = call(&remote, target.clone(), "list_spaces", json!({})).await;
        assert_eq!(listed[0]["relativePath"], "notes");
        call(&remote, space.clone(), "ensure_space_scaffold", json!({})).await;
        call(&remote, space.clone(), "watch_space", json!({})).await;
        let created = remote
            .call_keyed(
                target.clone(),
                "create_space",
                object(json!({
                    "name": "Fresh", "icon": "", "folderName":"fresh", "gitType":"inline"
                })),
                remote.operation_key(),
            )
            .await
            .unwrap();
        let fresh = created["id"].as_str().unwrap();
        assert!(project.join("fresh").join(".svode").is_dir());
        local.set_signal_interest(target.clone(), Capability::ProjectDetails, true).await.unwrap();
        let reordered = call(
            &remote,
            target.clone(),
            "reorder_spaces",
            json!({"orderedSpaceIds":[fresh, child]}),
        )
        .await;
        assert_eq!(reordered[0]["id"], fresh);
        timeout(Duration::from_secs(5), async {
            loop {
                if let SignalNotification::Changed { address, name, .. } = local.next_signal().await.unwrap()
                    && name == "spaces:list_changed" {
                    assert_eq!(address, target);
                    break;
                }
            }
        }).await.unwrap();

        fs::write(
            notes.join("ExternalUnique.md"),
            "External content for Knowledge.",
        )
        .unwrap();
        std::fs::create_dir(notes.join("Folder")).unwrap();
        assert!(
            call(
                &remote,
                target.clone(),
                "project_path_exists",
                json!({"path":"notes/ExternalUnique.md"})
            )
            .await
            .as_bool()
            .unwrap()
        );
        let moved = call(
            &remote,
            space.clone(),
            "move_content",
            json!({"from":"ExternalUnique.md","toParent":"Folder"}),
        )
        .await;
        assert_eq!(moved["newPath"], "Folder/ExternalUnique.md");
        assert!(notes.join("Folder/ExternalUnique.md").is_file());
        let link = call(
            &remote,
            target.clone(),
            "make_relative_link",
            json!({
                "sourceDocPath":"fresh/README.md","targetDocPath":"notes/Folder/ExternalUnique.md"
            }),
        )
        .await;
        let resolved = call(
            &remote,
            target.clone(),
            "resolve_doc_link",
            json!({
                "sourceSpaceId":fresh,"sourcePath":"README.md","url":link
            }),
        )
        .await;
        assert_eq!(resolved["targetSpaceId"], child);
        assert_eq!(resolved["targetPath"], "Folder/ExternalUnique.md");
        call(
            &remote,
            target.clone(),
            "reindex_space",
            json!({"spaceId":child}),
        )
        .await;
        call(&remote, target.clone(), "reindex_project", json!({})).await;
        let found = call(
            &remote,
            target.clone(),
            "search_project_pages_by_title",
            json!({
                "query":"ExternalUnique", "scope":{"kind":"space","spaceId":child}
            }),
        )
        .await;
        assert!(
            found["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["path"] == "Folder/ExternalUnique.md")
        );
        fs::write(notes.join("Folder/ExternalUnique.pdf"), b"search fixture").unwrap();
        let files = call(
            &remote,
            target.clone(),
            "search_project_files",
            json!({"query":"ExternalUnique","limit":10}),
        )
        .await;
        assert!(
            files
                .as_array()
                .unwrap()
                .contains(&json!("notes/Folder/ExternalUnique.pdf"))
        );
        let knowledge = call(
            &remote,
            target.clone(),
            "get_knowledge_documents",
            json!({
                "query":"ExternalUnique","scope":{"kind":"space","spaceId":child}
            }),
        )
        .await;
        assert!(
            knowledge["searchItems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["source"]["spaceId"] == child)
        );
        assert!(
            call(&remote, target.clone(), "count_broken_links", json!({}))
                .await
                .is_number()
        );
        assert!(matches!(
            remote
                .call(
                    project_scope(&other_address),
                    "search_project_files",
                    object(json!({"query":"Unique","limit":10}))
                )
                .await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ));

        // The host clones from a local fixture using a URL rewrite. No
        // external Git network is contacted; the real process emits progress.
        let progress_id = "00000000-0000-4000-8000-000000000001";
        let mut progress = remote.follow(target.clone(), Capability::Spaces, progress_id.into(), None).await.unwrap();
        let request = object(json!({
            "url":url,"targetPath":"cloned","gitType":"independent","progressId":progress_id
        }));
        let (done, seen) = tokio::join!(
            remote.call_keyed(target.clone(), "git_clone_space", request, remote.operation_key()),
            async {
                loop {
                    match progress.next().await.unwrap() {
                        Some(PositionedItem::Snapshot { value, .. }) if value.is_object() => break true,
                        Some(_) => continue,
                        None => break false,
                    }
                }
            }
        );
        done.unwrap();
        assert!(seen, "clone progress travels over the positioned stream");
        let cloned = remote.call_keyed(
            target.clone(), "register_cloned_space", object(json!({
                "folderName":"cloned","fallbackName":"Cloned","fallbackIcon":"","url":url,"gitType":"independent"
            })), remote.operation_key()
        ).await.unwrap();
        assert_eq!(cloned["relativePath"], "cloned");
        assert!(project.join("cloned/Origin.md").exists());

        let cloned_id = cloned["id"].as_str().unwrap().to_owned();
        let inline_scope = space_scope(&primary, Some(fresh.to_owned()));
        let mut config = call(&remote, inline_scope.clone(), "get_space_config", json!({})).await;
        config["name"] = json!("Renamed inline Space");
        call(&remote, inline_scope, "save_space_config", json!({"configData": config})).await;
        let names = call(&local, target.clone(), "list_spaces", json!({})).await;
        assert!(names.as_array().unwrap().iter().any(|space| space["id"] == fresh && space["name"] == "Renamed inline Space"));
        assert_eq!(
            call(&remote, target.clone(), "project_path_kind", json!({"path":"notes/Folder/ExternalUnique.pdf"})).await,
            json!({"kind":"file","readable":true})
        );
        // A missing registration uses the same host clone owner, not a local
        // folder or a new registration.
        let root_scope = space_scope(&primary, None);
        let mut root_config = call(&remote, root_scope.clone(), "get_space_config", json!({})).await;
        root_config["spaces"].as_array_mut().unwrap().push(json!({
            "id": "missing-clone",
            "path": "missing-clone",
            "repo": url,
        }));
        root_config["spaces"].as_array_mut().unwrap().push(json!({
            "id": "missing-remove",
            "path": "missing-remove",
            "repo": url,
        }));
        call(&remote, root_scope, "save_space_config", json!({"configData": root_config})).await;
        remote.call_keyed(target.clone(), "clone_missing_space", object(json!({"spaceId":"missing-clone"})), remote.operation_key()).await.unwrap();
        assert!(project.join("missing-clone/Origin.md").exists());
        call(&remote, target.clone(), "remove_missing_space", json!({"spaceId":"missing-remove"})).await;
        let listed = call(&local, target.clone(), "list_spaces", json!({})).await;
        assert!(!listed.as_array().unwrap().iter().any(|space| space["id"] == "missing-remove"));
        let _ = cloned_id;

        // Removal operates on the exact host registry; the other project has
        // never been served/opened or added to the service by this client.
        call(
            &remote,
            RequestAddress::Host,
            "delete_project",
            json!({
                "id":"other","hostAddress":other_address,"deleteFiles":true
            }),
        )
        .await;
        assert!(!other.exists());
        assert!(
            registry::find(installation.config(), "other")
                .unwrap()
                .is_none()
        );
        assert!(
            registry::find(installation.config(), "primary")
                .unwrap()
                .is_some()
        );
        assert!(notes.join("Folder/ExternalUnique.md").exists());
        call(
            &remote,
            target.clone(),
            "delete_space",
            json!({"spaceId":fresh,"deleteFiles":true}),
        )
        .await;
        assert!(!project.join("fresh").exists());
        drop(remote);
        drop(local);
        let pid = process.id().unwrap().to_string();
        assert!(
            Command::new("/bin/kill")
                .args(["-TERM", &pid])
                .status()
                .unwrap()
                .success()
        );
        assert!(process.wait().await.unwrap().success());
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn collections_attachments_and_app_metadata_are_project_host_projections() {
    async fn call(
        client: &ChannelClient,
        address: RequestAddress,
        operation: &str,
        args: Value,
    ) -> Value {
        timeout(
            Duration::from_secs(15),
            client.call(address, operation, object(args)),
        )
        .await
        .unwrap_or_else(|_| panic!("{operation}: request did not finish"))
        .unwrap_or_else(|error| panic!("{operation}: {error:?}"))
    }
    let installation = Installation::isolated();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("primary");
    let other = fixture.path().join("other");
    let child_id = make_project(&project, "Primary", Some("notes")).unwrap();
    make_project(&other, "Other", None);
    let host = RuntimeHost::open(installation.config()).unwrap();
    let address = register(&installation, &project, "primary", &host);
    let denied = register(&installation, &other, "other", &host);
    let notes = project.join("notes");
    fs::write(notes.join("Brief.pdf"), b"remote fixture").unwrap();
    fs::write(notes.join("app.yaml"), "runtime:\n  type: process\n  start:\n    argv: [svode-no-such-app-executable]\n  url: http://127.0.0.1:3210\n").unwrap();
    let mut process = installation
        .command(&[project.as_path()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let client = connect(&installation, &mut process).await;
    let second = connect(&installation, &mut process).await;
    let target = space_scope(&address, Some(child_id.clone()));
    let project_target = project_scope(&address);
    for capability in [
        Capability::Collections,
        Capability::Attachments,
        Capability::ContentSource,
        Capability::AppManifest,
        Capability::AppProcess,
    ] {
        assert!(client.hello().capabilities.contains(&capability));
    }
    call(&client, target.clone(), "watch_space", json!({})).await;
    for capability in [Capability::Pages, Capability::Attachments] {
        client
            .set_signal_interest(target.clone(), capability, true)
            .await
            .unwrap();
    }
    let metadata = call(
        &client,
        project_target.clone(),
        "app_manifest_metadata",
        json!({
            "spaceId": child_id, "ownerPath": "."
        }),
    )
    .await;
    assert_eq!(metadata["status"], "metadata");
    assert_eq!(metadata["runtimeType"], "process");
    assert!(metadata.get("process").is_none());
    assert!(metadata.get("viewportUrl").is_none());
    let list = call(
        &client,
        project_target.clone(),
        "attachments_list",
        json!({
            "spaceId": child_id, "ownerPath": "."
        }),
    )
    .await;
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["path"] == "Brief.pdf" && row["sizeBytes"] == 14)
    );
    assert_eq!(list["owner"]["spaceId"], child_id);
    assert!(matches!(
        client
            .call(
                project_scope(&denied),
                "attachments_list",
                object(json!({}))
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    assert!(matches!(
        client
            .call(
                target.clone(),
                "get_collection_schema",
                object(json!({"space": other, "collectionPath": "."}))
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    client
        .call_keyed(
            target.clone(),
            "create_collection",
            object(json!({"title": "Tasks"})),
            client.operation_key(),
        )
        .await
        .unwrap();
    call(
        &client,
        target.clone(),
        "add_schema_column",
        json!({
            "collectionPath": "Tasks", "column": {"name":"Notes", "type":"text"}
        }),
    )
    .await;
    let key = client.operation_key();
    let template_params = object(json!({"collectionPath":"Tasks","title":"Preset","kind":"leaf"}));
    let template = client
        .call_keyed(
            target.clone(),
            "create_template",
            template_params.clone(),
            key,
        )
        .await
        .unwrap();
    let same = client
        .call_keyed(target.clone(), "create_template", template_params, key)
        .await
        .unwrap();
    assert_eq!(template, same);
    let templates = call(
        &second,
        target.clone(),
        "list_templates",
        json!({"collectionPath":"Tasks"}),
    )
    .await;
    assert_eq!(templates.as_array().unwrap().len(), 1);
    let slug = templates[0]["slug"].as_str().unwrap();
    let item = client
        .call_keyed(
            target.clone(),
            "instantiate_template",
            object(json!({
                "collectionPath":"Tasks", "templateSlug":slug, "parentDir":"Tasks",
                "initialTitle":"Entry", "forceFolder":false,
            })),
            client.operation_key(),
        )
        .await
        .unwrap();
    let item_path = item["path"].as_str().unwrap();
    assert!(notes.join(item_path).is_file());
    call(
        &client,
        target.clone(),
        "update_page_field",
        json!({
            "filePath": item_path, "field":"Notes", "value":"Saved on host"
        }),
    )
    .await;
    let items = call(
        &second,
        target.clone(),
        "query_collection_items",
        json!({"collectionPath":"Tasks"}),
    )
    .await;
    assert_eq!(items.as_array().unwrap().len(), 1);
    assert_eq!(items[0]["path"], item_path);
    assert!(items.to_string().contains("Saved on host"));
    assert!(
        fs::read_to_string(notes.join(item_path))
            .unwrap()
            .contains("Saved on host")
    );
    let view = client
        .call_keyed(
            target.clone(),
            "add_view",
            object(json!({
                "collectionPath":"Tasks","view":{
                    "type":"table","name":"Host view","visible_fields":["title","Notes"],
                    "filter":[{"field":"Notes","op":"eq","value":"Saved on host"}],
                    "sort":[{"field":"title"}]
                }
            })),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert!(
        view["views"]
            .as_array()
            .unwrap()
            .iter()
            .any(|view| view["name"] == "Host view")
    );
    let view_items = call(
        &second,
        target.clone(),
        "list_collection_view_items",
        json!({
            "collectionPath":"Tasks","viewName":"Host view"
        }),
    )
    .await;
    assert_eq!(view_items[0]["path"], item_path);
    call(
        &client,
        target.clone(),
        "update_view",
        json!({
            "collectionPath":"Tasks","viewName":"Host view",
            "patch":{"filter":[{"field":"Notes","op":"eq","value":"Different"}]}
        }),
    )
    .await;
    let filtered = call(
        &second,
        target.clone(),
        "list_collection_view_items",
        json!({
            "collectionPath":"Tasks","viewName":"Host view"
        }),
    )
    .await;
    assert!(filtered.as_array().unwrap().is_empty());
    let relation = call(
        &second,
        target.clone(),
        "resolve_relations_batch",
        json!({"relation":"Tasks","values":["Entry.md"]}),
    )
    .await;
    assert_eq!(relation[0]["filePath"], item_path);
    let schema = call(
        &second,
        target.clone(),
        "get_collection_schema",
        json!({"collectionPath":"Tasks"}),
    )
    .await;
    assert!(
        schema["columns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|column| column["name"] == "Notes")
    );
    // Two-way relation repair also writes through the common collection owner.
    fs::create_dir_all(notes.join("Related")).unwrap();
    fs::write(notes.join("Related/schema.yaml"), "columns:\n  - name: Entry\n    type: relation\n    relation: Tasks\n    two_way: Related\nviews: []\n").unwrap();
    fs::write(notes.join("Related/Target.md"), "---\ntitle: Target\n---\n").unwrap();
    call(&client, target.clone(), "add_schema_column", json!({
        "collectionPath":"Tasks","column":{"name":"Related","type":"relation","relation":"Related","limit":"one","two_way":"Entry"}
    })).await;
    call(
        &client,
        target.clone(),
        "update_page_field",
        json!({
            "filePath":item_path,"field":"Related","value":"Target.md"
        }),
    )
    .await;
    // External removal of the reverse field creates drift.
    fs::write(notes.join("Related/Target.md"), "---\ntitle: Target\n---\n").unwrap();
    let diagnostics = call(
        &second,
        target.clone(),
        "diagnose_two_way_relation",
        json!({
            "collectionPath":"Tasks","column":"Related"
        }),
    )
    .await;
    assert_eq!(diagnostics["drift"]["missingReverseCount"], 1);
    call(
        &client,
        target.clone(),
        "repair_two_way_relation",
        json!({
            "collectionPath":"Tasks","column":"Related","strategy":"from_this_side"
        }),
    )
    .await;
    let repaired = call(
        &second,
        target.clone(),
        "diagnose_two_way_relation",
        json!({
            "collectionPath":"Tasks","column":"Related"
        }),
    )
    .await;
    assert_eq!(repaired["drift"]["missingReverseCount"], 0);
    assert!(
        fs::read_to_string(notes.join("Related/Target.md"))
            .unwrap()
            .contains("Entry.md")
    );

    // Drain the invalidations generated by creating the collection before
    // testing a separate external write; overflow is a refresh notification.
    while matches!(
        timeout(Duration::from_millis(300), client.next_signal()).await,
        Ok(Ok(_))
    ) {}
    fs::write(notes.join("app.yaml"), "runtime: []\n").unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            let signal = client.next_signal().await.unwrap();
            match signal {
                SignalNotification::Changed {
                    address: found,
                    name,
                    evidence,
                } if found == target
                    && name.starts_with("file:")
                    && evidence["path"] == "app.yaml"
                    && evidence["kind"] == "app" =>
                {
                    break;
                }
                SignalNotification::Refresh => break,
                _ => {}
            }
        }
    })
    .await
    .expect("manifest invalidation on the host");
    let invalid = call(
        &client,
        project_target.clone(),
        "app_manifest_metadata",
        json!({"spaceId":child_id,"ownerPath":"."}),
    )
    .await;
    assert_eq!(invalid["status"], "invalid");
    fs::write(notes.join("Fresh.pdf"), b"fixture").unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if let SignalNotification::Changed {
                address: found,
                name,
                evidence,
            } = client.next_signal().await.unwrap()
                && found == target
                && name == "attachments:invalidated"
                && evidence.to_string().contains("Fresh.pdf")
            {
                break;
            }
        }
    })
    .await
    .expect("host attachment invalidation reaches interested Space");
    let list = call(
        &client,
        project_target,
        "attachments_list",
        json!({"spaceId":child_id}),
    )
    .await;
    assert!(
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["path"] == "Fresh.pdf")
    );
    assert!(!other.join("Tasks").exists());
    process.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_context_actors_and_routine_definitions_share_host_owners() {
    timeout(Duration::from_secs(60), exercise_definition_owners())
        .await
        .expect("host projections complete");
}

async fn exercise_definition_owners() {
    let fixture = tempfile::Builder::new()
        .prefix("svode-definitions-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = fixture.path().join("home");
    let config_parent = if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        home.join("config")
    };
    fs::create_dir_all(&config_parent).unwrap();
    let config = tempfile::Builder::new()
        .prefix("qa-")
        .tempdir_in(&config_parent)
        .unwrap();
    let data = if cfg!(target_os = "macos") {
        config.path().to_path_buf()
    } else {
        home.join("data").join(config.path().file_name().unwrap())
    };
    fs::create_dir_all(&data).unwrap();
    let installation = Installation {
        _home: None,
        config,
        data,
        environment: vec![
            ("HOME".into(), home.as_os_str().into()),
            (
                "XDG_CONFIG_HOME".into(),
                home.join("config").into_os_string(),
            ),
            ("XDG_DATA_HOME".into(), home.join("data").into_os_string()),
        ],
    };
    let project = fixture.path().join("project");
    let child_id = make_project(&project, "Project", Some("notes")).unwrap();
    let notes = project.join("notes");
    let denied_project = fixture.path().join("denied");
    make_project(&denied_project, "Not served", None);
    let host = RuntimeHost::open(installation.config()).unwrap();
    let address = register(&installation, &project, "primary", &host);
    let denied = register(&installation, &denied_project, "denied", &host);
    let release = fixture.path().join("release-turn");
    let agent = acp::install(
        &installation.data,
        installation.config(),
        fixture.path(),
        &release,
    );
    for args in [
        vec!["config", "user.name", "Host contributor"],
        vec!["config", "user.email", "host@example.test"],
        vec!["add", "."],
        vec!["commit", "-m", "Host fixture"],
    ] {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&project)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let skill = project.join(".agents/skills/demo");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: demo\ndescription: Host skill fixture\n---\nHost skill\n",
    )
    .unwrap();
    fs::write(skill.join("notes.md"), "Host skill notes\n").unwrap();
    fs::write(skill.join("guide.pdf"), b"%PDF synthetic skill").unwrap();
    fs::write(project.join("AGENTS.md"), "Project layer on the host\n").unwrap();
    fs::write(notes.join("AGENTS.md"), "Child target on the host\n").unwrap();
    for space in [&project, &notes] {
        let tasks = space.join("Tasks");
        fs::create_dir_all(&tasks).unwrap();
        fs::write(tasks.join("schema.yaml"), "fields: []\nviews: []\n").unwrap();
    }
    let mut runtime = installation
        .command(&[project.as_path()])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let first = connect(&installation, &mut runtime).await;
    let second = connect(&installation, &mut runtime).await;
    let root = space_scope(&address, None);
    let child = space_scope(&address, Some(child_id.clone()));
    let target = project_scope(&address);
    call(&first, target.clone(), "navigation_pin", json!({"item":{"key":{"kind":"person","email":"host@example.test"},"title":"Host contributor"}})).await;
    for capability in [
        Capability::DeviceAgents,
        Capability::AgentContext,
        Capability::Actors,
        Capability::RoutineDefinitions,
        Capability::Mcp,
    ] {
        assert!(
            first.hello().capabilities.contains(&capability),
            "{capability:?}"
        );
    }
    assert!(first.hello().capabilities.contains(&Capability::Routines));
    second
        .set_signal_interest(RequestAddress::Host, Capability::DeviceAgents, true)
        .await
        .unwrap();
    let identities = call(
        &first,
        RequestAddress::Host,
        "agent_adapters_list_identities",
        json!({}),
    )
    .await;
    assert!(
        identities
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == agent)
    );
    let chat = call(
        &first,
        RequestAddress::Host,
        "agent_setup_chat_agents",
        json!({}),
    )
    .await;
    assert!(
        chat["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["agent"] == agent)
    );
    assert_eq!(
        call(&first, RequestAddress::Host, "agent_default_get", json!({})).await,
        Value::Null
    );
    call(
        &first,
        RequestAddress::Host,
        "agent_default_set",
        json!({"defaultAgent":{"agent":agent,"settings":[]}}),
    )
    .await;
    assert_eq!(
        call(
            &second,
            RequestAddress::Host,
            "agent_default_get",
            json!({})
        )
        .await["agent"],
        agent
    );
    assert!(
        timeout(Duration::from_secs(5), second.next_signal())
            .await
            .unwrap()
            .is_ok()
    );

    for enabled in [false, true] {
        let result = call(
            &first,
            RequestAddress::Host,
            "agent_custom_set_enabled",
            json!({"agent":agent,"enabled":enabled}),
        )
        .await;
        assert_eq!(result["enabled"], enabled);
        let rows = call(
            &second,
            RequestAddress::Host,
            "agent_custom_list",
            json!({}),
        )
        .await;
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .any(|row| row["agent"] == agent && row["enabled"] == enabled)
        );
        timeout(Duration::from_secs(5), async {
            loop {
                if matches!(second.next_signal().await.unwrap(), SignalNotification::Changed { ref name, .. } if name == "agents:custom-changed") { break; }
            }
        }).await.unwrap();
    }

    let status = call(&first, target.clone(), "mcp_get_status", json!({})).await;
    let command = status["manualConfig"]["command"].as_str().unwrap();
    assert!(command.starts_with(home.to_str().unwrap()), "{command}");
    let doctor = call(&second, target.clone(), "mcp_run_doctor", json!({})).await;
    assert_eq!(doctor["agent"]["endpointReachable"], true);
    assert!(doctor["bridgeCompatible"].is_null());
    assert!(matches!(
        first
            .call(project_scope(&denied), "mcp_get_status", Map::new())
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));

    let context = call(&first, root.clone(), "agent_context_get_items", json!({})).await;
    assert_eq!(context["machineId"], json!(first.hello().machine.id));
    assert_eq!(
        context["participantId"],
        json!(first.hello().caller.participant_id)
    );
    assert_eq!(
        context["targetRoot"],
        json!(project.canonicalize().unwrap())
    );
    let skill = context["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == "skill" && item["name"] == "demo")
        .expect("project skill discovered");
    let handle = skill["id"].clone();
    assert!(
        second
            .call(
                RequestAddress::Host,
                "agent_context_list_skill_files",
                object(json!({"itemId":handle,"path":""}))
            )
            .await
            .is_err(),
        "a connection cannot read a skill handle before its snapshot"
    );
    let files = call(
        &first,
        RequestAddress::Host,
        "agent_context_list_skill_files",
        json!({"itemId":handle,"path":""}),
    )
    .await;
    assert!(
        files["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "notes.md")
    );
    let file = call(
        &first,
        RequestAddress::Host,
        "agent_context_read_skill_file",
        json!({"itemId":handle,"path":"notes.md"}),
    )
    .await;
    assert_eq!(file["markdown"], "Host skill notes\n");
    let source_args =
        json!({"kind":"skill_document","spaceId":null,"targetPath":"guide.pdf","itemId":handle});
    let project_address = project_scope(&address);
    assert!(first.call(project_address.clone(),"content_source_issue", object(json!({"kind":"skill_document","spaceId":child_id,"targetPath":"guide.pdf","itemId":handle}))).await.is_err());

    assert!(
        second
            .call(
                project_address.clone(),
                "content_source_issue",
                object(source_args.clone())
            )
            .await
            .is_err()
    );
    let source = call(
        &first,
        project_address.clone(),
        "content_source_issue",
        source_args,
    )
    .await;
    let token = source["capabilityToken"].as_str().unwrap().to_owned();
    assert_eq!(
        read_content_bytes(&first, project_address.clone(), &token)
            .await
            .unwrap(),
        b"%PDF synthetic skill"
    );
    assert!(
        second
            .open_bytes(
                project_address.clone(),
                Capability::ContentSource,
                token.clone()
            )
            .await
            .is_err()
    );
    assert!(
        first
            .call(
                project_address.clone(),
                "content_source_issue",
                object(
                    json!({"kind":"skill_document","targetPath":"../guide.pdf","itemId":handle})
                )
            )
            .await
            .is_err()
    );
    call(
        &first,
        project_address,
        "content_source_revoke",
        json!({"capabilityToken":token}),
    )
    .await;

    let subcontext = call(
        &first,
        child.clone(),
        "agent_context_refresh_items",
        json!({}),
    )
    .await;
    assert_eq!(
        subcontext["targetRoot"],
        json!(notes.canonicalize().unwrap())
    );
    assert!(subcontext["items"].as_array().unwrap().iter().any(|item| {
        item["preview"]["markdown"]
            .as_str()
            .unwrap_or_default()
            .contains("Child target on the host")
    }));
    assert!(matches!(
        first
            .call(
                space_scope(&denied, None),
                "agent_context_get_items",
                Map::new()
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));

    second
        .set_signal_interest(target.clone(), Capability::Actors, true)
        .await
        .unwrap();
    let catalog = call(&first, root.clone(), "actors_get_catalog", json!({})).await;
    assert!(
        catalog["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["canonicalEmail"] == "host@example.test")
    );
    let candidates = call(&first, root.clone(), "list_actors", json!({"allTime":true})).await;
    assert!(!candidates.as_array().unwrap().is_empty());
    let preview = call(&first, root.clone(), "actors_preview_mutation", json!({"action":{
        "kind":"edit", "sourceCanonicalEmail":"host@example.test", "displayName":"Host renamed", "canonicalEmail":"renamed@example.test"
    }})).await;
    assert_eq!(preview["status"], "ready", "{preview:?}");
    let edited = call(
        &first,
        root.clone(),
        "actors_apply_mutation",
        json!({"review":preview["review"]}),
    )
    .await;
    assert_eq!(edited["status"], "applied", "{edited:?}");
    assert_eq!(edited["canonicalEmail"], "renamed@example.test");
    let navigation = svode_runtime::navigation::state::read_state(&project);
    assert!(matches!(&navigation.pinned[0].item.key,
        svode_runtime::navigation::NavigationKey::Person { email, .. } if email == "renamed@example.test"));

    let id = call(
        &first,
        RequestAddress::Host,
        "agent_actors_generate_id",
        json!({}),
    )
    .await;
    let actor = json!({"id":id,"name":"Host executor","binding":{"participant":true}});
    let mutation = call(
        &first,
        root.clone(),
        "agent_actors_mutate",
        json!({"expectedVersion":null,"mutation":{"kind":"create","actor":actor}}),
    )
    .await;
    assert_eq!(mutation["status"], "applied", "{mutation:?}");
    let actors = call(
        &second,
        child.clone(),
        "agent_actors_get",
        json!({"standalone":false}),
    )
    .await;
    assert!(
        actors["resolution"]["actors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["actor"]["id"] == id)
    );
    assert!(timeout(Duration::from_secs(5), async {
        loop {
            let notice = second.next_signal().await.unwrap();
            if matches!(notice, SignalNotification::Changed { ref name, .. } if name == "agent-actors:invalidated") { break; }
        }
    }).await.is_ok());

    // A mode is personal, even though the Actor definition is portable.
    let mode_actor_id = call(
        &first,
        RequestAddress::Host,
        "agent_actors_generate_id",
        json!({}),
    )
    .await;
    let mode_actor =
        json!({"id":mode_actor_id,"name":"Mode fixture","binding":{"agent":"codex","settings":[]}});
    let created_mode = call(
        &first,
        root.clone(),
        "agent_actors_mutate",
        json!({"expectedVersion":null,"mutation":{"kind":"create","actor":mode_actor}}),
    )
    .await;
    assert_eq!(created_mode["status"], "applied", "{created_mode:?}");
    let catalog_bytes = fs::read(project.join(".svode/agent-actors.json")).unwrap();
    let mode = json!({"agent":"codex","setting":"mode","value":"ask"});
    let changed_mode = call(&first, root.clone(), "agent_actors_mutate",
        json!({"expectedVersion":created_mode["version"],"mutation":{"kind":"set_mode","actorId":mode_actor_id,"mode":mode}})).await;
    assert_eq!(changed_mode["status"], "applied", "{changed_mode:?}");
    let read_mode = call(
        &second,
        root.clone(),
        "agent_actors_get",
        json!({"standalone":false}),
    )
    .await;
    assert_eq!(
        read_mode["resolution"]["actors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["actor"]["id"] == mode_actor_id)
            .unwrap()["mode"],
        mode
    );
    assert_eq!(
        fs::read(project.join(".svode/agent-actors.json")).unwrap(),
        catalog_bytes
    );

    let params = json!({"spaceId":"root","ownerPath":".","ownerKind":"registered_space",
        "definition":{"name":"Daily","enabled":true,"trigger":{"type":"schedule","cron":"0 9 * * *","timeBasis":{"mode":"local"},"missedRuns":"skip"},"action":{"type":"run_agent","executor":format!("agent:{}", id.as_str().unwrap())},"body":"Fixture definition"}});
    second
        .set_signal_interest(root.clone(), Capability::RoutineDefinitions, true)
        .await
        .unwrap();
    let created = first
        .call_keyed(
            root.clone(),
            "routines_create",
            object(params),
            first.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(created["status"], "applied", "{created:?}");
    let listed = call(
        &second,
        root.clone(),
        "routines_list",
        json!({"spaceId":"root","ownerPath":".","ownerKind":"registered_space"}),
    )
    .await;
    assert_eq!(listed["routines"].as_array().unwrap().len(), 1);
    assert_eq!(listed["routines"][0]["name"], "Daily");
    assert!(listed["routines"][0]["nextRunAt"].is_string());
    let routine_id = listed["routines"][0]["routineId"].as_str().unwrap();
    let fingerprint = listed["routines"][0]["fingerprint"].clone();
    let store = project.join(".svode/routines.db");
    assert!(store.exists());
    let pool = svode_core::routines::storage::reopen_current_pool(&store)
        .await
        .unwrap();
    assert!(
        svode_core::routines::operational::schedule_state(&pool, ".", routine_id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        svode_core::routines::operational::latest_run(&pool, ".", routine_id)
            .await
            .unwrap()
            .is_none()
    );
    pool.close().await;
    let updated = call(&first, root.clone(), "routines_update", json!({
        "spaceId":"root","ownerPath":".","ownerKind":"registered_space",
        "routineId":routine_id,"expectedFingerprint":fingerprint,"materializeFilename":false,
        "definition":{"name":"Edited daily", "trigger":{"type":"manual"},"action":{"type":"run_agent","executor":format!("agent:{}", id.as_str().unwrap())},"body":"Changed definition"}
    })).await;
    assert_eq!(updated["status"], "applied", "{updated:?}");
    assert_eq!(updated["snapshot"]["routines"][0]["name"], "Edited daily");
    let removed = call(&first, root.clone(), "routines_delete", json!({
        "spaceId":"root","ownerPath":".","ownerKind":"registered_space",
        "routineId":routine_id,"expectedFingerprint":updated["snapshot"]["routines"][0]["fingerprint"]
    })).await;
    assert_eq!(removed["status"], "applied", "{removed:?}");
    assert!(
        removed["snapshot"]["routines"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // All three remaining owner kinds use the same definition service, and
    // refresh from a newly connected reader sees only the addressed owner.
    let reader = connect(&installation, &mut runtime).await;
    for (scope, space_id, owner_kind, owner_path, directory) in [
        (
            root.clone(),
            "root",
            "collection_directory",
            "Tasks",
            project.join("Tasks"),
        ),
        (
            child.clone(),
            child_id.as_str(),
            "registered_space",
            ".",
            notes.clone(),
        ),
        (
            child.clone(),
            child_id.as_str(),
            "collection_directory",
            "Tasks",
            notes.join("Tasks"),
        ),
    ] {
        let owner = json!({"spaceId":space_id,"ownerKind":owner_kind,"ownerPath":owner_path});
        let initial = call(&reader, scope.clone(), "routines_list", owner.clone()).await;
        assert!(initial["routines"].as_array().unwrap().is_empty());
        let mut create = owner.clone();
        create["definition"] = json!({"name":"Owner routine","trigger":{"type":"manual"},"action":{"type":"run_agent","executor":format!("agent:{}",id.as_str().unwrap())},"body":"Fixture"});
        let created = first
            .call_keyed(
                scope.clone(),
                "routines_create",
                object(create),
                first.operation_key(),
            )
            .await
            .unwrap();
        assert_eq!(created["status"], "applied", "{created:?}");
        let listed = call(&reader, scope.clone(), "routines_refresh", owner.clone()).await;
        assert_eq!(listed["owner"]["spaceId"], space_id);
        assert_eq!(listed["owner"]["ownerPath"], owner_path);
        let item = &listed["routines"][0];
        assert_eq!(item["name"], "Owner routine");
        let definition_path = directory
            .join(".routines")
            .join(item["filename"].as_str().unwrap());
        assert!(definition_path.is_file());
        let mut update = owner.clone();
        update["routineId"] = item["routineId"].clone();
        update["expectedFingerprint"] = item["fingerprint"].clone();
        update["materializeFilename"] = json!(false);
        update["definition"] = json!({"name":"Revised","trigger":{"type":"manual"},"action":{"type":"run_agent","executor":format!("agent:{}",id.as_str().unwrap())},"body":"Changed"});
        let updated = call(&first, scope.clone(), "routines_update", update).await;
        assert_eq!(updated["status"], "applied", "{updated:?}");
        let item = &updated["snapshot"]["routines"][0];
        assert_eq!(item["name"], "Revised");
        let mut delete = owner.clone();
        delete["routineId"] = item["routineId"].clone();
        delete["expectedFingerprint"] = item["fingerprint"].clone();
        let deleted = call(&first, scope.clone(), "routines_delete", delete).await;
        assert_eq!(deleted["status"], "applied", "{deleted:?}");
        let refreshed = call(&reader, scope, "routines_refresh", owner).await;
        assert!(refreshed["routines"].as_array().unwrap().is_empty());
        assert!(!definition_path.exists());
    }
    // Local channels now have active `Capability::Routines` (so manual dispatch
    // requires an operation key rather than returning CapabilityUnavailable),
    // while remote SSH OwnerDevice channels continue to omit `Capability::Routines`.
    assert!(matches!(
        first
            .call(root.clone(), "routines_dispatch_manual", object(json!({})))
            .await,
        Err(ChannelError::Operation(RuntimeError::OperationKeyRequired))
    ));
    let device_dir = tempfile::tempdir().unwrap();
    let device = RuntimeHost::open(device_dir.path()).unwrap();
    let (paired, _bridge) = open_owner_bridge(
        &installation,
        &DeviceIdentity {
            id: device.identity().owner().device_id,
            name: "Remote routine observer".into(),
        },
        Some(&first.hello().machine),
        SUPPORTED_GENERATIONS,
    )
    .await;
    let paired = paired.unwrap();
    assert!(!paired.hello().capabilities.contains(&Capability::Routines));
    assert!(matches!(
        paired
            .call(root, "routines_dispatch_manual", object(json!({})))
            .await,
        Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
    ));
    runtime.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn repository_access_follows_the_served_space_for_reads_signals_and_writes() {
    let installation = Installation::isolated();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    let inline_id = make_project(&project, "Project", Some("inline"));
    let independent = project.join("independent");
    make_project(&independent, "Independent", None);
    let independent_id = scaffold::connect_child(&project, "independent", "Independent", "", None)
        .unwrap()
        .id;
    let host = RuntimeHost::open(installation.config()).unwrap();
    let owner = register(&installation, &project, "project", &host);
    let root = space_scope(&owner, None);
    let inline = space_scope(&owner, inline_id);
    let separate = space_scope(&owner, Some(independent_id));
    let file = project.join("inline/Diary.md");
    fs::write(&file, "Before\n").unwrap();
    let mut process = installation.command(&[&project]).spawn().unwrap();
    let first = connect(&installation, &mut process).await;
    let second = connect(&installation, &mut process).await;
    for client in [&first, &second] {
        client
            .set_signal_interest(RequestAddress::Host, Capability::RepositoryAccess, true)
            .await
            .unwrap();
    }
    let local = call(&first, root.clone(), "repository_access_get", json!({})).await;
    assert_eq!(local["status"], "local");
    assert_eq!(
        call(&second, inline.clone(), "repository_access_get", json!({})).await,
        local
    );
    let distinct = call(&first, separate.clone(), "repository_access_get", json!({})).await;
    assert_eq!(distinct["status"], "local");
    assert_ne!(distinct["repositoryId"], local["repositoryId"]);
    let absent = space_scope(&owner, Some("absent".into()));
    assert!(matches!(
        first
            .call(absent, "repository_access_get", Map::new())
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    assert!(matches!(
        first
            .call(
                root.clone(),
                "repository_access_verify",
                object(json!({"spacePath": independent}))
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));

    let bare = fixture.path().join("origin.git");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&project)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "--bare", "-q", bare.to_str().unwrap()]);
    git(&["remote", "add", "origin", bare.to_str().unwrap()]);
    let unknown = call(&first, inline.clone(), "repository_access_get", json!({})).await;
    assert_eq!(unknown["status"], "unknown");
    for client in [&first, &second] {
        let event = timeout(Duration::from_secs(4), client.next_signal())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(event, SignalNotification::Changed { address: RequestAddress::Host, name, evidence }
          if name == "git:repository-access-changed" && evidence["repositoryId"] == local["repositoryId"])
        );
    }

    let verified = call(
        &first,
        root.clone(),
        "repository_access_activate",
        json!({}),
    )
    .await;
    assert_eq!(verified["status"], "writable");
    assert_eq!(
        call(
            &second,
            inline.clone(),
            "repository_access_verify",
            json!({})
        )
        .await["status"],
        "writable"
    );
    assert_eq!(
        call(&first, separate, "repository_access_get", json!({})).await,
        distinct
    );

    let page = call(
        &first,
        inline.clone(),
        "read_page",
        json!({"path": "Diary.md"}),
    )
    .await;
    git(&[
        "remote",
        "set-url",
        "origin",
        fixture.path().join("replacement.git").to_str().unwrap(),
    ]);
    let refused = first
        .call(
            inline,
            "write_page_body",
            object(json!({
                "path":"Diary.md", "content":"Pending edit", "sourceVersion":page["source_version"]
            })),
        )
        .await;
    assert!(
        matches!(refused, Err(ChannelError::Operation(RuntimeError::Operation { code, evidence }))
        if code == "repository_access_denied" && evidence["blockers"][0]["repositoryId"] == local["repositoryId"])
    );
    assert_eq!(fs::read_to_string(file).unwrap(), "Before\n");
    process.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn managed_process_keeps_work_after_the_last_client_and_stops_on_exact_confirmation() {
    timeout(Duration::from_secs(40), exercise_managed_process())
        .await
        .expect("managed runtime finishes within its process budget");
}

async fn exercise_managed_process() {
    let installation = Installation::isolated();
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("primary");
    make_project(&project, "Primary", None);

    let status = installation
        .command(&[])
        .arg("status")
        .output()
        .await
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap()["outcome"],
        "not_running"
    );
    assert!(!installation.config().join(".rt").exists());
    assert!(!installation.config().join("runtime-identity.json").exists());

    let release = fixture.path().join("finish-turn");
    let agent = acp::install(
        &installation.data,
        installation.config(),
        fixture.path(),
        &release,
    );
    let root = RuntimeHost::open(installation.config()).unwrap();
    let registered = register(&installation, &project, "primary", &root);
    installation.ensure_server_profile();
    let launch = local::lock_startup(installation.config()).await.unwrap();
    fs::write(
        launch.directory().join("demand.json"),
        serde_json::to_vec(&json!({
            "paths": [&project],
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

    let spawn = || {
        installation
            .command(&[])
            .arg("--serve-on-demand")
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut process = spawn();
    let first = connect(&installation, &mut process).await;
    let old_instance = first.hello().instance_id;
    let saved_machine = first.hello().machine.id;
    let joined = installation
        .command(&[])
        .arg("start")
        .arg("--project")
        .arg(&project)
        .output()
        .await
        .unwrap();
    assert!(joined.status.success(), "{joined:?}");
    let joined: Value = serde_json::from_slice(&joined.stdout).unwrap();
    assert_eq!(joined["outcome"], "joined");
    assert_eq!(joined["status"]["instanceId"], old_instance.to_string());
    assert_eq!(joined["status"]["guarantees"]["bootStart"], "not_started");
    let run_turn = |body: &str| {
        object(json!({
            "agent": agent, "settings": [], "prompt": [{"type": "text", "text": body}]
        }))
    };
    let accepted = first
        .call_keyed(
            space_scope(&registered, None),
            "agent_runtime_start_session",
            run_turn("work during disconnect"),
            first.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(accepted["outcome"], "started");
    wait_for_file(&release.with_extension("entered")).await;
    drop(first);
    tokio::time::sleep(Duration::from_millis(3400)).await;
    assert!(
        process.try_wait().unwrap().is_none(),
        "live work must keep the headless runtime alive"
    );

    let inspect = connect(&installation, &mut process).await;
    assert_eq!(inspect.hello().instance_id, old_instance);
    let catalog = call(
        &inspect,
        project_scope(&registered),
        "agent_sessions_list",
        json!({}),
    )
    .await;
    let row = catalog["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == accepted["sessionId"])
        .expect("the live fixture turn is visible in its project");
    assert_eq!(row["status"]["state"], "running", "{row:?}");
    let reply: StopOutcome = serde_json::from_value(
        call(&inspect, RequestAddress::Host, STOP_OPERATION, json!({})).await,
    )
    .unwrap();
    let StopOutcome::NeedsConfirmation { status } = reply else {
        panic!("expected live work to confirm")
    };
    assert!(
        status
            .work
            .iter()
            .any(|item| matches!(&item.work, Work::AgentTurn { agent: id, .. } if id == &agent))
    );
    let forced = call(
        &inspect,
        RequestAddress::Host,
        STOP_OPERATION,
        json!({"confirmation": status.confirmation}),
    )
    .await;
    assert_eq!(forced, json!({"outcome":"stopping"}));
    assert!(
        timeout(Duration::from_secs(8), process.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(
        local::connect(installation.config()).await.is_err(),
        "join-only cannot restart a stopped server"
    );

    let mut replacement = spawn();
    let second = connect(&installation, &mut replacement).await;
    assert_ne!(old_instance, second.hello().instance_id);
    assert_eq!(saved_machine, second.hello().machine.id);
    let status: LifecycleStatus = serde_json::from_value(
        call(&second, RequestAddress::Host, STATUS_OPERATION, json!({})).await,
    )
    .unwrap();
    assert!(status.work.is_empty());
    // This scripted custom agent has no persistent session/list source.
    // Its runtime-only catalogue entry is intentionally gone after restart
    // (Stage 10 C3); a read must not resurrect a stale running session.
    let catalog = call(
        &second,
        project_scope(&registered),
        "agent_sessions_list",
        json!({}),
    )
    .await;
    assert!(
        catalog["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != accepted["sessionId"])
    );
    let opened = call(
        &second,
        project_scope(&registered),
        "agent_runtime_open_session",
        json!({"sessionId": accepted["sessionId"], "intent": "read", "settings": []}),
    )
    .await;
    assert_eq!(opened["outcome"], "unsupported", "{opened:?}");
    fs::remove_file(release.with_extension("entered")).unwrap();
    let started = second
        .call_keyed(
            space_scope(&registered, None),
            "agent_runtime_start_session",
            run_turn("work drains naturally"),
            second.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(started["outcome"], "started");
    wait_for_file(&release.with_extension("entered")).await;
    drop(second);
    fs::write(&release, []).unwrap();
    assert!(
        timeout(Duration::from_secs(9), replacement.wait())
            .await
            .unwrap()
            .unwrap()
            .success(),
        "idle server retires autonomously"
    );
}

fn make_project(root: &Path, name: &str, child: Option<&str>) -> Option<String> {
    scaffold::scaffold(root, name, "", "", scaffold::Storage::Own).unwrap();
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
    child.map(|child| {
        let path = root.join(child);
        scaffold::scaffold(&path, "Notes", "", "", scaffold::Storage::Inherited).unwrap();
        scaffold::connect_child(root, child, child, "", None)
            .unwrap()
            .id
    })
}

// Both immutable images include the actual debug server executable. Allow
// repeated hashing of hundreds of MiB without changing production deadlines.
const INSTALLED_FIXTURE_BUDGET: Duration = Duration::from_secs(300);
const INSTALLED_CONNECT_BUDGET: Duration = Duration::from_secs(45);
const INSTALLED_UPDATE_BUDGET: Duration = Duration::from_secs(120);

#[tokio::test(flavor = "multi_thread")]
async fn installed_process_keeps_accepted_work_and_restarts_with_the_staged_bundle() {
    // This fixture also exercises a rollback and a confirmed replacement.
    timeout(
        INSTALLED_FIXTURE_BUDGET + INSTALLED_UPDATE_BUDGET,
        exercise_installation_update(false),
    )
    .await
    .expect("installation update finishes within its process budget");
}

#[tokio::test(flavor = "multi_thread")]
async fn immutable_desktop_generation_keeps_live_work_across_bundle_replacement() {
    timeout(INSTALLED_FIXTURE_BUDGET, exercise_installation_update(true))
        .await
        .expect("Desktop generation update finishes within its process budget");
}

/// Run with two real product archives on the same native target. CI's usual
/// installation tests use fixtures (see exercise_installation_update).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a pre-rename and a renamed standalone release archive"]
async fn real_legacy_archive_restarts_into_the_renamed_server_after_live_work() {
    let legacy_archive = PathBuf::from(std::env::var_os("SVODE_TEST_LEGACY_ARCHIVE").unwrap());
    let renamed_archive = PathBuf::from(std::env::var_os("SVODE_TEST_RENAMED_ARCHIVE").unwrap());
    let fixture = tempfile::Builder::new()
        .prefix("svode-migrate-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = fixture.path();
    let config_base = if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        home.join("config")
    };
    fs::create_dir_all(&config_base).unwrap();
    let config = tempfile::Builder::new()
        .prefix("qa-")
        .tempdir_in(&config_base)
        .unwrap();
    let data = if cfg!(target_os = "macos") {
        config.path().to_owned()
    } else {
        home.join("data").join(config.path().file_name().unwrap())
    };
    fs::create_dir_all(&data).unwrap();
    let installation = Installation {
        _home: None,
        config,
        data,
        environment: vec![
            ("HOME".into(), home.as_os_str().into()),
            (
                "XDG_CONFIG_HOME".into(),
                home.join("config").into_os_string(),
            ),
            ("XDG_DATA_HOME".into(), home.join("data").into_os_string()),
        ],
    };
    let layout = Layout::at(home.join(".svode"));
    let installer = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/install.sh");
    let configure = |command: &mut Command| {
        command
            .env("HOME", home)
            .env("SHELL", "/bin/bash")
            .env("XDG_CONFIG_HOME", &config_base)
            .env("XDG_DATA_HOME", home.join("data"))
            .env(device::PRODUCT_IDENTIFIER_ENV, installation.id())
            .current_dir(home);
    };
    let install = |archive: &Path| {
        let mut command = Command::new("/bin/sh");
        configure(&mut command);
        let output = command.arg(&installer).arg(archive).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    let project = home.join("project");
    make_project(&project, "Migration", None);
    let release = home.join("finish-turn");
    let agent = acp::install(&installation.data, installation.config(), home, &release);
    let host = RuntimeHost::open(installation.config()).unwrap();
    let registered = register(&installation, &project, "migration-project", &host);
    install(&legacy_archive);
    let previous = layout.active().unwrap();
    let legacy = previous.binary(LEGACY_SERVER_BINARY);
    assert_eq!(previous.server_binary(), legacy);
    assert!(!previous.binary(SERVER_BINARY).exists());
    let mut command = Command::new(&legacy);
    configure(&mut command);
    command.arg("--project").arg(&project).stdout(Stdio::null());
    let mut process = AsyncCommand::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = process.id();
    let first = connect(&installation, &mut process).await;

    // A failed replacement must restart the real legacy binary, not retain
    // a new address or lose the machine's owner. Use an executable fixture
    // that fails at exec, through the same publication and rollback journal.
    let invalid = home.join("invalid-rename");
    let plugins = invalid.join(PAYLOAD).join(".claude-plugin");
    fs::create_dir_all(&plugins).unwrap();
    fs::write(plugins.join("plugin.json"), "{}").unwrap();
    fs::create_dir_all(invalid.join("bin")).unwrap();
    for name in RUNTIME_BINARIES {
        let contents = if name == SERVER_BINARY {
            "This is not a runtime binary"
        } else {
            "#!/bin/sh\nexit 0\n"
        };
        svode_testkit::write_executable(invalid.join("bin").join(name), contents).unwrap();
    }
    assert!(matches!(
        install_standalone(&layout, &invalid, &previous.record.version).unwrap(),
        StandaloneInstall::Pending { .. }
    ));
    let first_instance = first.hello().instance_id;
    drop(first);
    wait_for_installation(
        &layout,
        &previous.record.version,
        true,
        Duration::from_secs(10),
    )
    .await;
    let first = connect_after_replacement(&installation, &mut process).await;
    assert_ne!(first.hello().instance_id, first_instance);
    assert_eq!(first.hello().machine.id, host.identity().machine.id);
    assert_eq!(process.id(), pid);
    assert_eq!(layout.active().unwrap().dir, previous.dir);
    assert_eq!(layout.active().unwrap().server_binary(), legacy);

    let old_instance = first.hello().instance_id;
    let mut old_caller = Command::new(layout.active_server_binary());
    configure(&mut old_caller);
    check_installed_bridge(old_caller, &first).await;
    let turn = first.call_keyed(
        space_scope(&registered, None),
        "agent_runtime_start_session",
        object(json!({
            "agent": agent, "settings": [], "prompt": [{"type": "text", "text": "Accepted before migration"}]
        })),
        first.operation_key(),
    ).await.unwrap();
    assert_eq!(turn["outcome"], "started");
    wait_for_file(&release.with_extension("entered")).await;
    install(&renamed_archive);
    let status = layout.install_status().unwrap();
    let pending = status.pending.unwrap();
    assert!(pending.error.is_none() && !pending.restarting);
    assert_eq!(layout.active().unwrap().dir, previous.dir);
    assert!(legacy.is_file() && !previous.binary(SERVER_BINARY).exists());

    // The old serving process, not the new installer, performs the switch
    // and execs the candidate by its old name after accepted work finishes.
    drop(first);
    fs::write(&release, []).unwrap();
    wait_for_installation(
        &layout,
        &pending.candidate.version,
        false,
        Duration::from_secs(10),
    )
    .await;
    let second = connect_after_replacement(&installation, &mut process).await;
    assert_ne!(second.hello().instance_id, old_instance);
    assert_eq!(second.hello().machine.id, host.identity().machine.id);
    assert_eq!(process.id(), pid);
    let active = layout.active().unwrap();
    assert_ne!(active.dir, previous.dir);
    assert_eq!(active.server_binary(), active.binary(SERVER_BINARY));
    assert_eq!(
        fs::read_link(active.binary(LEGACY_SERVER_BINARY)).unwrap(),
        Path::new(SERVER_BINARY)
    );
    for name in [SERVER_BINARY, LEGACY_SERVER_BINARY] {
        let mut bridge = Command::new(layout.active_binary(name));
        configure(&mut bridge);
        check_installed_bridge(bridge, &second).await;
        let mut command = Command::new(layout.active_binary(name));
        configure(&mut command);
        let output = command.arg("--version").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!("svode-server {}", pending.candidate.version)
        );
    }
    timeout(Duration::from_secs(5), async {
        loop {
            let stopped = call(&second, RequestAddress::Host, STOP_OPERATION, json!({})).await;
            if stopped["outcome"] == "stopping" {
                break;
            }
            assert_eq!(stopped["outcome"], "needs_confirmation");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(process.wait().await.unwrap().success());
}

async fn check_installed_bridge(command: Command, direct: &ChannelClient) {
    let mut bridge = AsyncCommand::from(command)
        .args(["stdio-bridge", "--join-only"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut output = BufReader::new(bridge.stdout.take().unwrap());
    wait_for_ready(&mut output, Duration::from_secs(4))
        .await
        .unwrap();
    let client = ChannelClient::connect(
        join(output, bridge.stdin.take().unwrap()),
        ClientHello {
            generations: SUPPORTED_GENERATIONS,
            client_class: ClientClass::Desktop,
            build: "archive-migration-test".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(client.hello().instance_id, direct.hello().instance_id);
    assert_eq!(client.hello().machine, direct.hello().machine);
    drop(client);
    assert!(
        timeout(Duration::from_secs(4), bridge.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn exercise_installation_update(desktop: bool) {
    let started = std::time::Instant::now();
    let kind = if desktop { "Desktop" } else { "standalone" };
    let phase = |name| {
        eprintln!(
            "immutable {kind} fixture: {name} after {:?}",
            started.elapsed()
        );
    };
    // Use a short private HOME because of the Unix socket address limit.
    let fixture = tempfile::Builder::new()
        .prefix("svode-up-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = fixture.path();
    let installation = Installation::isolated_in(home);
    let config_base = installation.config().parent().unwrap();
    let layout = Layout::at(home.join(".svode"));
    let archive = |marker: &str, valid_binary| {
        let path = home.join(marker);
        let plugins = path.join(PAYLOAD).join(".claude-plugin");
        fs::create_dir_all(&plugins).unwrap();
        fs::write(plugins.join("plugin.json"), marker).unwrap();
        fs::create_dir_all(path.join("bin")).unwrap();
        for name in RUNTIME_BINARIES {
            let target = path.join("bin").join(name);
            if name == SERVER_BINARY && valid_binary {
                fs::copy(runtime_binary(), &target).unwrap();
            } else if name == SERVER_BINARY {
                svode_testkit::write_executable(target, "This is not a runtime binary").unwrap();
            } else {
                svode_testkit::write_executable(target, format!("#!/bin/sh\necho {marker}\n"))
                    .unwrap();
            }
        }
        path
    };
    // Exercise the same native process handoff for both installation kinds.
    // A Desktop package replacement reuses its original mutable source path,
    // whereas the selected serving generation is an immutable copy.
    let source = home.join("DesktopBundle");
    let install = |path: &Path, version: &str| -> bool {
        if !desktop {
            return matches!(
                install_standalone(&layout, path, version).unwrap(),
                StandaloneInstall::Pending { .. }
            );
        }
        if source.exists() {
            fs::remove_dir_all(&source).unwrap();
        }
        // Copy instead of renaming the source fixture so the same candidate
        // can be used for both a deferred and an explicitly confirmed update.
        fs::create_dir_all(source.join("bin")).unwrap();
        for name in RUNTIME_BINARIES {
            fs::copy(path.join("bin").join(name), source.join("bin").join(name)).unwrap();
        }
        let payload = source.join(PAYLOAD);
        fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
        fs::copy(
            path.join(PAYLOAD).join(".claude-plugin/plugin.json"),
            payload.join(".claude-plugin/plugin.json"),
        )
        .unwrap();
        let binaries = source.join("bin");
        let runtime = svode_install::DesktopRuntime {
            binaries: &binaries,
            payload: &payload,
            version,
        };
        matches!(
            svode_install::prepare_immutable_desktop_ownership(
                &layout,
                &runtime,
                &runtime.immutable_image_sha256().unwrap(),
            )
            .unwrap(),
            svode_install::Ownership::Pending { .. }
        )
    };
    let command = || {
        let mut cmd = AsyncCommand::new(layout.active_binary(SERVER_BINARY));
        cmd.env("HOME", home)
            .env("XDG_CONFIG_HOME", config_base)
            .env("XDG_DATA_HOME", home.join("data"))
            .env(device::PRODUCT_IDENTIFIER_ENV, installation.id())
            .current_dir(home)
            .kill_on_drop(true);
        cmd
    };
    let project = home.join("project");
    make_project(&project, "Updates", None);
    let release = home.join("finish-turn");
    // The source hash/copy of a full debug runtime can exceed the ordinary
    // fixture ACP's 20-second watchdog. Keep that accepted fixture turn
    // open for the measured staging budget; the provider still waits for
    // the explicit release marker and uses normal ACP end_turn.
    let agent = acp::install_with_turn_budget(
        &installation.data,
        installation.config(),
        home,
        &release,
        120,
    );
    let host = RuntimeHost::open(installation.config()).unwrap();
    let registered = register(&installation, &project, "update-project", &host);
    assert!(!install(&archive("first", true), "1.0.0"));
    phase("first generation prepared");
    let first_generation = layout.active().unwrap();
    let first_image = fs::read(first_generation.binary("svode-mcp")).unwrap();
    if desktop {
        assert_eq!(
            first_generation.record.kind,
            svode_install::RuntimeKind::Desktop
        );
        assert_eq!(
            svode_install::select_installed_server(&layout).unwrap(),
            first_generation.server_binary().canonicalize().unwrap()
        );
    }
    let update = archive("second", true);
    installation.ensure_server_profile();
    let mut process = command()
        .arg("--project")
        .arg(&project)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = process.id().unwrap();
    let first =
        connect_inner_with_budget(&installation, &mut process, false, INSTALLED_CONNECT_BUDGET)
            .await;
    phase("first instance accepted");
    let old_instance = first.hello().instance_id;
    let turn = first.call_keyed(
        space_scope(&registered, None),
        "agent_runtime_start_session",
        object(json!({
            "agent": agent, "settings": [], "prompt": [{"type": "text", "text": "Accepted before activation"}]
        })),
        first.operation_key(),
    ).await.unwrap();
    assert_eq!(turn["outcome"], "started");
    let exact_live_work = if desktop {
        wait_for_file(&release.with_extension("entered")).await;
        Some(
            status(&first).await.unwrap().work
                .into_iter()
                .find(|work| matches!(&work.work, Work::AgentTurn { agent: active, .. } if active == &agent))
                .expect("the accepted ACP work is retained by the installed generation"),
        )
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    let menu = if desktop {
        Some(observation::open(&installation, &layout, &first).await)
    } else {
        None
    };
    phase("work accepted");
    assert!(install(&update, "1.1.0"));
    phase("updated image staged");
    if desktop {
        assert_eq!(layout.active().unwrap().dir, first_generation.dir);
        assert_eq!(
            fs::read(first_generation.binary("svode-mcp")).unwrap(),
            first_image
        );
        assert_ne!(fs::read(source.join("bin/svode-mcp")).unwrap(), first_image);
        assert_eq!(
            svode_install::select_installed_server(&layout).unwrap(),
            first_generation.server_binary().canonicalize().unwrap()
        );
    }
    if let Some(work) = exact_live_work {
        use svode_install::host_inspection::HostInstallation;
        let HostInstallation::Installed { active, pending } =
            layout.inspect_installation().unwrap()
        else {
            panic!("the installed Desktop remains selected while work is live");
        };
        assert_eq!(active.version, "1.0.0");
        let pending = pending.expect("candidate is staged");
        assert_eq!(pending.candidate.version, "1.1.0");
        assert!(pending.error.is_none() && !pending.restarting);
        assert_eq!(first.hello().instance_id, old_instance);
        assert!(status(&first).await.unwrap().work.contains(&work));
        drop(first);
        let rejoined = connect(&installation, &mut process).await;
        assert_eq!(rejoined.hello().instance_id, old_instance);
        assert!(status(&rejoined).await.unwrap().work.contains(&work));
        assert_eq!(process.id(), Some(pid));
        phase("same work survives detach/rejoin");
        fs::write(&release, []).unwrap();
        // Independently distinguish provider settlement from installation
        // publication. The old channel may retire as soon as the Work ends.
        let settled = timeout(Duration::from_secs(15), async {
            loop {
                match status(&rejoined).await {
                    Ok(report) if !report.work.contains(&work) => return "Work settled",
                    Ok(_) => tokio::time::sleep(Duration::from_millis(40)).await,
                    Err(_) if rejoined.is_closed() => return "old channel retired",
                    Err(_) => tokio::time::sleep(Duration::from_millis(40)).await,
                }
            }
        })
        .await
        .expect("accepted Work must settle or the old channel retire after provider release");
        phase(settled);
        drop(rejoined);
        wait_for_desktop_generation(&layout, &mut process).await;
        phase("new generation selected after settlement");
        let second =
            connect_inner_with_budget(&installation, &mut process, true, INSTALLED_CONNECT_BUDGET)
                .await;
        assert_ne!(second.hello().instance_id, old_instance);
        assert_eq!(second.hello().machine.id, host.identity().machine.id);
        assert_eq!(process.id(), Some(pid));
        assert!(!status(&second).await.unwrap().work.contains(&work));
        let chosen = layout.active().unwrap();
        assert_ne!(chosen.dir, first_generation.dir);
        assert_eq!(chosen.record.version, "1.1.0");
        assert_eq!(
            fs::read(chosen.binary("svode-mcp")).unwrap(),
            fs::read(source.join("bin/svode-mcp")).unwrap()
        );
        assert_eq!(
            fs::read(chosen.dir.join(PAYLOAD).join(".claude-plugin/plugin.json")).unwrap(),
            fs::read(source.join(PAYLOAD).join(".claude-plugin/plugin.json")).unwrap()
        );
        assert_eq!(
            svode_install::select_installed_server(&layout).unwrap(),
            chosen.server_binary().canonicalize().unwrap()
        );
        phase("new exact instance/image verified");
        #[cfg(target_os = "macos")]
        let observer = menu
            .unwrap()
            .after_publication(&installation, &layout, &second)
            .await;
        stop_test_installation(second, &mut process).await;
        #[cfg(target_os = "macos")]
        observation::stopped(observer, &layout, installation.config()).await;
        return;
    }
    wait_for_file(&release.with_extension("entered")).await;
    let status = command().arg("update").output().await.unwrap();
    assert_eq!(status.status.code(), Some(2), "{status:?}");
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["installation"]["active"]["version"], "1.0.0");
    assert_eq!(
        status["installation"]["pending"]["candidate"]["version"],
        "1.1.0"
    );
    assert!(!status["work"].as_array().unwrap().is_empty());
    let first_confirmation = status["updateConfirmation"].as_str().unwrap();

    drop(first);
    fs::write(&release, []).unwrap();
    wait_for_installation(&layout, "1.1.0", false, INSTALLED_UPDATE_BUDGET).await;
    phase("new generation selected after settlement");
    let second =
        connect_inner_with_budget(&installation, &mut process, true, INSTALLED_CONNECT_BUDGET)
            .await;
    assert_ne!(second.hello().instance_id, old_instance);
    assert_eq!(process.id(), Some(pid));
    assert_eq!(second.hello().machine.id, host.identity().machine.id);
    let current = second.hello().instance_id;
    drop(second);

    let invalid = archive("invalid", false);
    assert!(install(&invalid, "1.2.0"));
    wait_for_installation(&layout, "1.1.0", true, INSTALLED_UPDATE_BUDGET).await;
    phase("invalid candidate refused");
    let recovered =
        connect_inner_with_budget(&installation, &mut process, true, INSTALLED_CONNECT_BUDGET)
            .await;
    assert_ne!(recovered.hello().instance_id, current);
    assert_eq!(process.id(), Some(pid));

    fs::remove_file(&release).unwrap();
    fs::remove_file(release.with_extension("entered")).unwrap();
    let turn = recovered
        .call_keyed(
            space_scope(&registered, None),
            "agent_runtime_start_session",
            object(json!({
                "agent": agent, "settings": [], "prompt": [{"type": "text", "text": "Wait for explicit consent"}]
            })),
            recovered.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(turn["outcome"], "started");
    wait_for_file(&release.with_extension("entered")).await;
    // A newer Desktop fails admission, but can still stage the image
    // and request confirmation through the incumbent's own CLI.
    let next = SUPPORTED_GENERATIONS.max + 1;
    let incompatible = svode_protocol::Generations {
        min: next,
        max: next,
    };
    assert!(matches!(
        ChannelClient::connect(local::connect(installation.config()).await.unwrap(), ClientHello {
            generations: incompatible,
            client_class: ClientClass::Desktop,
            build: "next".into(),
        }).await,
        Err(ChannelError::Rejected(Rejection::IncompatibleGenerations { client, runtime }))
            if client == incompatible && runtime == SUPPORTED_GENERATIONS
    ));
    assert!(install(&update, "1.3.0"));
    phase("next image staged with live work");
    let stale = command()
        .args(["update", "--confirm", first_confirmation])
        .output()
        .await
        .unwrap();
    assert_eq!(stale.status.code(), Some(2), "{stale:?}");
    let report: Value = serde_json::from_slice(&stale.stdout).unwrap();
    assert_eq!(report["installation"]["active"]["version"], "1.1.0");
    assert_eq!(
        report["installation"]["pending"]["candidate"]["version"],
        "1.3.0"
    );
    assert!(
        report["work"]
            .as_array()
            .unwrap()
            .iter()
            .any(|work| { work["kind"] == "agent_turn" && work["agent"] == agent })
    );
    let confirmation = report["updateConfirmation"].as_str().unwrap();
    assert_ne!(first_confirmation, confirmation);
    phase("stale confirmation refused");
    let confirmed = command()
        .args(["update", "--confirm", confirmation])
        .output()
        .await
        .unwrap();
    assert!(confirmed.status.success(), "{confirmed:?}");
    phase("current confirmation accepted");
    wait_for_installation(&layout, "1.3.0", false, INSTALLED_UPDATE_BUDGET).await;
    phase("confirmed generation selected");
    let updated =
        connect_inner_with_budget(&installation, &mut process, true, INSTALLED_CONNECT_BUDGET)
            .await;
    assert_ne!(updated.hello().instance_id, recovered.hello().instance_id);
    assert_eq!(process.id(), Some(pid));
    assert!(!release.exists());
    stop_test_installation(updated, &mut process).await;
}

async fn stop_test_installation(updated: ChannelClient, process: &mut Child) {
    timeout(Duration::from_secs(5), async {
        loop {
            let stopped = call(&updated, RequestAddress::Host, STOP_OPERATION, json!({})).await;
            if stopped["outcome"] == "stopping" {
                break;
            }
            assert_eq!(stopped["outcome"], "needs_confirmation");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(process.wait().await.unwrap().success());
}

async fn wait_for_installation(layout: &Layout, version: &str, failed: bool, budget: Duration) {
    timeout(budget, async {
        loop {
            // Observe the outcome without racing the replacement's
            // prehost shared observation for the exclusive parent lock.
            match layout.inspect_installation() {
                Ok(svode_install::host_inspection::HostInstallation::Installed {
                    active,
                    pending,
                }) => {
                    let expected = if failed {
                        pending.is_some_and(|pending| pending.error.is_some())
                    } else {
                        pending.is_none()
                    };
                    if active.version == version && expected {
                        return;
                    }
                }
                Err(error) if error.code == "INSTALL_UPDATE_IN_PROGRESS" => {}
                other => panic!("Unexpected installation inspection: {other:?}"),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("installation reaches the expected version and phase");
}

async fn wait_for_desktop_generation(layout: &Layout, process: &mut Child) {
    use svode_install::host_inspection::HostInstallation;
    // Reserve/publish/readback verify the old and candidate immutable
    // image repeatedly. A full unoptimized debug executable accounts for
    // seconds per pass; keep the fixture's stage and terminal budgets
    // separate and observe the existing durable journal, never relax
    // installation/lifecycle guards or accept a merely pending update.
    let began = std::time::Instant::now();
    let mut last = None;
    timeout(INSTALLED_UPDATE_BUDGET, async {
        loop {
            assert!(
                process.try_wait().unwrap().is_none(),
                "installed server exited during replacement"
            );
            let label = match layout.inspect_installation() {
                Ok(HostInstallation::Installed {
                    active,
                    pending: None,
                }) if active.version == "1.1.0" => return,
                Ok(HostInstallation::Installed { active, pending }) => {
                    assert!(
                        pending
                            .as_ref()
                            .is_none_or(|pending| pending.error.is_none()),
                        "candidate failed: {pending:?}"
                    );
                    format!("active={} pending={}", active.version, pending.is_some())
                }
                Err(error) if error.code == "INSTALL_UPDATE_IN_PROGRESS" => {
                    // Only inspect the disposable fixture's journal for
                    // progress when the real owner's transaction is held.
                    let phase = fs::read(layout.root().join("pending-install.json"))
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                        .and_then(|value| value["phase"].as_str().map(str::to_owned));
                    format!("update transaction, phase={phase:?}")
                }
                other => panic!("Unexpected installation inspection: {other:?}"),
            };
            if last.as_ref() != Some(&label) {
                eprintln!(
                    "immutable Desktop fixture: {label} after release {:?}",
                    began.elapsed()
                );
                last = Some(label);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the immutable replacement finishes its ordinary update transaction");
}

fn register(
    installation: &Installation,
    path: &Path,
    id: &str,
    runtime: &RuntimeHost,
) -> ProjectAddress {
    registry::add(installation.config(), id, path.to_str().unwrap()).unwrap();
    runtime.local_project_address(id.into())
}

fn project_scope(project: &ProjectAddress) -> RequestAddress {
    RequestAddress::Project {
        project: project.clone(),
    }
}

fn space_scope(project: &ProjectAddress, space_id: Option<String>) -> RequestAddress {
    RequestAddress::Space {
        project: project.clone(),
        space_id,
    }
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

async fn call(
    client: &ChannelClient,
    address: RequestAddress,
    operation: &str,
    args: Value,
) -> Value {
    client
        .call(address, operation, object(args))
        .await
        .unwrap_or_else(|error| panic!("{operation}: {error:?}"))
}

async fn connect(installation: &Installation, process: &mut Child) -> ChannelClient {
    connect_inner(installation, process, false).await
}

async fn connect_after_replacement(
    installation: &Installation,
    process: &mut Child,
) -> ChannelClient {
    connect_inner(installation, process, true).await
}

async fn connect_inner(
    installation: &Installation,
    process: &mut Child,
    expected_replacement: bool,
) -> ChannelClient {
    connect_inner_with_budget(
        installation,
        process,
        expected_replacement,
        Duration::from_secs(12),
    )
    .await
}

async fn connect_inner_with_budget(
    installation: &Installation,
    process: &mut Child,
    expected_replacement: bool,
    budget: Duration,
) -> ChannelClient {
    timeout(budget, async {
        loop {
            assert!(
                process.try_wait().unwrap().is_none(),
                "standalone runtime exited"
            );
            if let Ok(io) = local::connect(installation.config()).await {
                let hello = ClientHello {
                    generations: SUPPORTED_GENERATIONS,
                    client_class: ClientClass::Desktop,
                    build: "integration-test".into(),
                };
                // The installation journal can record a rollback before the
                // restored process has taken over the listener.
                match timeout(
                    Duration::from_millis(650),
                    ChannelClient::connect(io, hello),
                )
                .await
                {
                    Ok(Ok(client)) => return client,
                    Ok(Err(ChannelError::Closed)) | Err(_) => {}
                    Ok(Err(ChannelError::Frame(FrameError::Io(error))))
                        if expected_replacement
                            && error.kind() == std::io::ErrorKind::ConnectionReset =>
                    {
                        // The old listener may reset a queued handshake during exec.
                        // Retry only this fresh handshake after a witnessed replacement.
                    }
                    Ok(Err(error)) => panic!("runtime handshake failed: {error}"),
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("standalone runtime accepts connections")
}

async fn wait_for_file(path: &Path) {
    timeout(Duration::from_secs(8), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("agent entered the turn");
}

async fn file_signal(
    client: &ChannelClient,
    target: &RequestAddress,
    path: &str,
    nonce: Option<&str>,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            if let SignalNotification::Changed {
                address,
                name,
                evidence,
            } = client.next_signal().await.unwrap()
                && &address == target
                && name.starts_with("file:")
                && evidence["path"] == path
                && evidence["writeNonce"].as_str() == nonce
            {
                return evidence;
            }
        }
    })
    .await
    .expect("native observer sends a scoped signal")
}

fn snapshot(item: PositionedItem) -> SessionSnapshot {
    let PositionedItem::Snapshot { position, value } = item else {
        panic!("expected an atomic activity snapshot");
    };
    let snapshot: SessionSnapshot = serde_json::from_value(value).unwrap();
    assert_eq!(snapshot.seq, position);
    snapshot
}

#[tokio::test(flavor = "multi_thread")]
async fn issued_space_keeps_its_project_origin_even_with_a_deeper_served_project() {
    timeout(Duration::from_secs(35), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let outer = fixture.path().join("outer");
        let nested = outer.join("nested");
        let deeper = outer.join("deeper");
        make_project(&outer, "Outer", None);
        make_project(&nested, "Nested", None);
        make_project(&deeper, "Deeper", None);
        let space = scaffold::connect_child(&outer, "nested", "Nested", "", None).unwrap();
        let host = RuntimeHost::open(installation.config()).unwrap();
        let outer_address = register(&installation, &outer, "outer", &host);
        let nested_address = register(&installation, &deeper, "nested", &host);
        let release = fixture.path().join("finish-turn");
        fs::write(&release, []).unwrap();
        let agent = acp::install(&installation.data, installation.config(), fixture.path(), &release);
        let mut process = installation.command(&[&outer, &deeper]).stdout(Stdio::null()).spawn().unwrap();
        let client = connect(&installation, &mut process).await;
        let outer_target = project_scope(&outer_address);
        let nested_target = project_scope(&nested_address);
        let selected = space_scope(&outer_address, Some(space.id.clone()));
        // Both projects really are served; a deeper served project cannot
        // claim or cross-address an issued child Space of the outer project.
        call(&client, outer_target.clone(), "list_spaces", json!({})).await;
        call(&client, nested_target.clone(), "list_spaces", json!({})).await;
        assert!(matches!(client.call(selected.clone(), "agent_runtime_hold_draft",
            object(json!({"agent":agent, "projectPath":deeper}))).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))));
        let draft = call(&client, selected.clone(), "agent_runtime_hold_draft", json!({"agent":agent})).await;
        let key = client.operation_key();
        let started = client.call_keyed(selected.clone(), "agent_runtime_start_session",
            object(json!({"agent":agent, "hold":draft["hold"], "settings":[],
                "prompt":[{"type":"text","text":"Original outer Space"}]})), key).await.unwrap();
        assert_eq!(started["outcome"], "started");
        let session: SessionKey = serde_json::from_value(started["session"].clone()).unwrap();
        let saved = svode_core::runtime::session_origin::SessionOriginStore::new(
            installation.config(), client.hello().machine.id, client.hello().caller.participant_id)
            .lookup(&session.origin_storage_key()).unwrap().unwrap();
        assert_eq!(saved.project_id, "outer");
        assert_eq!(saved.space_id.as_deref(), Some(space.id.as_str()));
        let original = call(&client, outer_target.clone(), "agent_sessions_list", json!({})).await;
        let row = original["sessions"].as_array().unwrap().iter()
            .find(|row| row["id"] == started["sessionId"]).unwrap();
        assert_eq!(row["spaceId"], space.id);
        let wrong = call(&client, nested_target.clone(), "agent_sessions_list", json!({})).await;
        assert!(wrong["sessions"].as_array().unwrap().iter().all(|row| row["id"] != started["sessionId"]));
        assert!(matches!(client.call(nested_target.clone(), "agent_runtime_cancel",
            object(json!({"session":session}))).await, Err(ChannelError::Operation(_))));
        let mut activity = client.follow(outer_target, Capability::AgentSessions,
            session.origin_storage_key(), None).await.unwrap();
        assert_eq!(snapshot(activity.next().await.unwrap().unwrap()).session, session);
        assert!(matches!(client.follow(nested_target, Capability::AgentSessions, session.origin_storage_key(), None).await,
            Err(ChannelError::Operation(_))));
        assert!(matches!(client.operation_outcome(selected, "agent_runtime_start_session", key).await.unwrap(),
            svode_protocol::OperationOutcome::Completed {value} if value == started));
    }).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn variables_storage_and_lfs_use_the_host_catalog_and_repository() {
    timeout(Duration::from_secs(90), async {
        use std::os::unix::fs::PermissionsExt;
        use svode_core::storage::config::BinaryRoutingConfig;
        use svode_core::variables::DeviceSecretStore;
        use svode_testkit::s3::S3Stand;

        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project").canonicalize().unwrap_or_else(|_| fixture.path().join("project"));
        let child = make_project(&project, "Project", Some("notes")).unwrap();
        let denied_project = fixture.path().join("other");
        make_project(&denied_project, "Other", None);
        for args in [
            vec!["config", "user.name", "Fixture"],
            vec!["config", "user.email", "fixture@example.test"],
        ] {
            assert!(Command::new("git").arg("-C").arg(&project).args(args).status().unwrap().success());
        }
        fs::write(project.join("app.yaml"), "runtime:\n  type: process\n  start:\n    argv: [fixture]\n  url: http://127.0.0.1:3210\nenvironment:\n  TOKEN: ${TOKEN}\n").unwrap();
        for args in [vec!["add", "."], vec!["commit", "-qm", "Fixture project"]] {
            assert!(Command::new("git").arg("-C").arg(&project).args(args).status().unwrap().success());
        }
        let store = DeviceSecretStore::new(installation.config());
        store.use_file().unwrap();
        let host = RuntimeHost::open(installation.config()).unwrap();
        let address = register(&installation, &project, "storage", &host);
        let denied = register(&installation, &denied_project, "denied", &host);
        let target = project_scope(&address);
        let root_space = space_scope(&address, None);
        let mut process = installation.command(&[&project]).spawn().unwrap();
        let first = connect(&installation, &mut process).await;
        let second = connect(&installation, &mut process).await;
        for capability in [Capability::Variables, Capability::Storage] {
            assert!(first.hello().capabilities.contains(&capability));
        }
        second.set_signal_interest(RequestAddress::Host, Capability::Variables, true).await.unwrap();
        second.set_signal_interest(target.clone(), Capability::Storage, true).await.unwrap();
        second.set_signal_interest(root_space.clone(), Capability::Storage, true).await.unwrap();
        let store_info = call(&first, RequestAddress::Host, "get_secret_store", json!({})).await;
        assert_eq!(store_info["kind"], "file");
        assert!(store_info["file"].as_str().unwrap().ends_with("secrets.json"));
        let root = call(&first, target.clone(), "get_assets_config", json!({"spaceId":null})).await;
        assert_eq!(root["strategy"], "local");
        let inherited = call(&first, target.clone(), "get_assets_config", json!({"spaceId":child})).await;
        assert_eq!(inherited["strategy"], "local");
        assert_eq!(inherited["inheritedFromProject"], true);
        assert!(call(&first, target.clone(), "list_assets", json!({"spaceId":null})).await.is_array());
        assert!(call(&first, target.clone(), "count_local_files", json!({"spaceId":null})).await.is_number());

        // Two synthetic values live in the one active host store. Neither a
        // catalog, the channel signal nor S3 readiness returns either value.
        let access = "fixture-access-for-remote-storage";
        let secret = "fixture-secret-for-remote-storage";
        for (name, value) in [("REMOTE_ACCESS", access), ("REMOTE_SECRET", secret)] {
            let catalog = call(&first, RequestAddress::Host, "get_app_variables", json!({})).await;
            let revision = catalog["owners"][0]["revision"].clone();
            let result = call(&first, RequestAddress::Host, "upsert_app_variable", json!({
                "input": {"source":{"owner":{"scope":"global"},"name":name},
                    "mode":"local", "kind":"secret", "operation":"create",
                    "value":value, "revision":revision}
            })).await;
            assert_eq!(result["effects"], json!([]));
        }
        timeout(Duration::from_secs(5), async {
            loop {
                if let SignalNotification::Changed { address, name, evidence } = second.next_signal().await.unwrap()
                    && address == RequestAddress::Host && name == "app-settings:variables-changed" {
                    assert!(evidence.is_null());
                    break;
                }
            }
        }).await.expect("the other client sees Variables invalidation");
        let catalog = call(&second, target.clone(), "get_app_variables", json!({"scope":{"spaceId":child},"includeGlobal":true})).await;
        assert_eq!(catalog["defaultOwner"], json!({"scope":"space","id":child}));
        for name in ["REMOTE_ACCESS", "REMOTE_SECRET"] {
            let entry = catalog["entries"].as_array().unwrap().iter().find(|entry| entry["name"] == name).unwrap();
            assert_eq!(entry["hasValue"], true);
            assert!(entry.get("value").is_none());
        }
        assert!(!catalog.to_string().contains(access));
        assert!(!catalog.to_string().contains(secret));

        // Project scope is injected by the issued address, not trusted from
        // a nested DTO; an unserved project is denied.
        for (address, params) in [
            (RequestAddress::Host, json!({"scope":{"spaceId":null}})),
            (target.clone(), json!({"scope":{"projectPath":denied_project,"spaceId":null}})),
            (project_scope(&denied), json!({"scope":{"spaceId":null}})),
        ] {
            assert!(matches!(first.call(address, "get_app_variables", object(params)).await, Err(ChannelError::Operation(RuntimeError::AddressDenied))));
        }
        let scoped = call(&first, target.clone(), "get_app_variables", json!({"scope":{"spaceId":null}})).await;
        let revision = scoped["owners"][0]["revision"].clone();
        call(&first, target.clone(), "upsert_app_variable", json!({"input":{
            "scope":{"spaceId":null}, "source":{"owner":{"scope":"project"},"name":"PROJECT_TEST"},
            "kind":"variable","mode":"local","value":"fixture-value","operation":"create","revision":revision
        }})).await;
        let scoped = call(&first, target.clone(), "get_app_variables", json!({"scope":{"spaceId":null}})).await;
        let entry = scoped["entries"].as_array().unwrap().iter().find(|e| e["name"] == "PROJECT_TEST").unwrap();
        assert_eq!(entry["value"], "fixture-value");
        call(&first, target.clone(), "remove_app_variable", json!({"input":{
            "scope":{"spaceId":null},"source":entry["source"],"revision":entry["revision"]
        }})).await;
        let recovered = call(&first, target.clone(), "recover_app_variables", json!({"scope":{"spaceId":null},"source":{"scope":"project"}})).await;
        assert_eq!(recovered["completed"], false);

        let app_context = json!({"spaceId":null,"ownerPath":"."});
        let contextual = call(&first, target.clone(), "get_app_variables", json!({"context":app_context})).await;
        call(&first, target.clone(), "set_app_variable_binding", json!({"input":{
            "context":app_context,"referenceName":"TOKEN","source":{"owner":{"scope":"global"},"name":"REMOTE_SECRET"},
            "revision":contextual["bindingRevision"]
        }})).await;
        let contextual = call(&second, target.clone(), "get_app_variables", json!({"context":app_context})).await;
        assert!(contextual["context"].as_array().unwrap().iter().any(|entry| entry["referenceName"] == "TOKEN" && entry["resolved"] == true && entry["explicit"] == true));
        assert!(!contextual.to_string().contains(secret));

        let stand = S3Stand::start(access);
        let s3 = json!({"endpoint":stand.endpoint,"bucket":"assets","region":"us-east-1","prefix":"project/root"});
        let bindings = json!({"accessKey":{"owner":{"scope":"global"},"name":"REMOTE_ACCESS"},"secretKey":{"owner":{"scope":"global"},"name":"REMOTE_SECRET"}});
        assert_eq!(call(&first, target.clone(), "check_s3_bindings", json!({"spaceId":null,"target":s3,"bindings":bindings})).await, true);
        assert!(stand.requests().iter().any(|r| r.starts_with("PUT /assets/.svode-probe/")));
        assert!(stand.requests().iter().any(|r| r.starts_with("GET /assets/.svode-probe/")));
        assert!(stand.requests().iter().any(|r| r.starts_with("DELETE /assets/.svode-probe/")));
        assert!(stand.keys().is_empty());
        let changed = call(&first, target.clone(), "set_assets_strategy", json!({"spaceId":null,
            "strategy":"lfs-s3","binaryRouting":BinaryRoutingConfig::new_project_default(),
            "s3Config":s3,"s3Bindings":bindings
        })).await;
        assert!(changed["warnings"].is_array());
        let config = call(&second, target.clone(), "get_assets_config", json!({"spaceId":child})).await;
        assert_eq!(config["strategy"], "lfs-s3");
        assert_eq!(config["inheritedFromProject"], true);
        let saved = call(&second, target.clone(), "get_s3_bindings", json!({"spaceId":child})).await;
        assert_eq!(saved["bindings"], bindings);
        assert_eq!(saved["ready"], true);
        assert!(!saved.to_string().contains(secret));
        assert_eq!(call(&second, target.clone(), "has_s3_credentials", json!({"spaceId":null})).await, true);
        let policy = call(&second, target.clone(), "diagnose_lfs_policy", json!({"spaceId":null})).await;
        assert_eq!(policy["managedPolicyCurrent"], true);
        let diagnostic = call(&second, target.clone(), "diagnose_lfs_remote", json!({"spaceId":null})).await;
        assert_eq!(diagnostic["state"], "n/a"); // S3 has its own diagnostic route.
        let status = call(&first, target.clone(), "get_lfs_status", json!({"spaceId":null})).await;
        assert_eq!(status["gitLfsAvailable"], true);
        assert_eq!(status["state"], "ready");
        assert_eq!(call(&first, target.clone(), "repair_lfs", json!({"spaceId":null})).await, "ready");
        let queue = project.join(".git/svode/lfs-unsent.json");
        fs::create_dir_all(queue.parent().unwrap()).unwrap();
        fs::write(&queue, json!({"remote":"origin","objects":[{"oid":"ab".repeat(32),"path":"Queued.png","size":321}],"stop":{"kind":"unreachable"}}).to_string()).unwrap();
        let queued = call(&first, target.clone(), "get_lfs_status", json!({"spaceId":null})).await;
        assert_eq!(queued["unsent"]["files"][0]["path"], "Queued.png");
        assert_eq!(queued["unsent"]["bytes"], 321);
        call(&first, target.clone(), "refresh_lfs_unsent", json!({})).await;
        timeout(Duration::from_secs(5), async {
            loop {
                if let SignalNotification::Changed { address, name, evidence } = second.next_signal().await.unwrap()
                    && address == target && name == "space:lfs_state_changed"
                    && evidence["status"]["unsent"]["files"][0]["path"] == "Queued.png" {
                    assert!(evidence["status"]["state"].is_string());
                    assert!(evidence["spaceId"].is_null());
                    break;
                }
            }
        }).await.expect("the other client hears LFS status");
        call(&second, root_space.clone(), "watch_space", json!({"watchFiles":true})).await;
        fs::create_dir_all(project.join(".assets")).unwrap();
        fs::write(project.join(".assets/remote-fixture.png"), b"fixture image").unwrap();
        timeout(Duration::from_secs(10), async {
            let (mut project_seen, mut space_seen) = (false, false);
            while !project_seen || !space_seen {
                if let SignalNotification::Changed { address, name, evidence } = second.next_signal().await.unwrap()
                    && name == "space:assets_changed" {
                    if address == root_space {
                        assert!(evidence.is_null());
                        space_seen = true;
                    } else if address == target {
                        assert_eq!(evidence, json!({"relativePath":"."}));
                        project_seen = true;
                    }
                }
            }
        }).await.expect("the other client hears host assets invalidation at both scopes");
        fs::set_permissions(store.file(), fs::Permissions::from_mode(0o644)).unwrap();
        let unavailable = call(&second, RequestAddress::Host, "get_app_variables", json!({})).await;
        assert_eq!(unavailable["owners"][0]["problem"]["code"], "secret_file_unsafe");
        assert!(!unavailable.to_string().contains(access));
        fs::set_permissions(store.file(), fs::Permissions::from_mode(0o600)).unwrap();
        let recovered = call(&second, RequestAddress::Host, "get_app_variables", json!({})).await;
        assert!(recovered["owners"][0]["problem"].is_null());
        assert!(recovered["entries"].as_array().unwrap().iter().all(|entry| entry["hasValue"] == true));
        assert!(!denied_project.join(".svode/lfs-s3-agent.json").exists());
        process.kill().await.unwrap();
    }).await.expect("storage host process scenario finishes");
}

#[tokio::test(flavor = "multi_thread")]
async fn participant_navigation_and_view_query_are_shared_without_git_or_private_expansion() {
    timeout(Duration::from_secs(60), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        let child = make_project(&project, "Personal", Some("notes")).unwrap();
        let other = fixture.path().join("other");
        make_project(&other, "Other", None);
        for root in [&project, &other, &project.join("notes")] {
            fs::write(root.join("Plan.md"), "# Plan\n").unwrap();
            fs::write(root.join("schema.yaml"), "fields: []\nviews:\n  - name: Cards\n    type: table\n").unwrap();
        }
        fs::create_dir(project.join("Folder")).unwrap();
        for args in [vec!["config","user.name","Owner"],vec!["config","user.email","owner@example.test"],vec!["add","."],vec!["commit","-qm","Fixture"]] {
            assert!(Command::new("git").arg("-C").arg(&project).args(args).status().unwrap().success());
        }
        let shared_schema = fs::read(project.join("schema.yaml")).unwrap();
        let host = RuntimeHost::open(installation.config()).unwrap();
        let address = register(&installation, &project, "personal", &host);
        let other_address = register(&installation, &other, "other", &host);
        let target = project_scope(&address);
        let root = space_scope(&address, None);
        let child_space = space_scope(&address, Some(child.clone()));
        let other_target = project_scope(&other_address);
        let mut process = installation.command(&[&project, &other]).spawn().unwrap();
        let first = connect(&installation, &mut process).await;
        let device_install = tempfile::tempdir().unwrap();
        let device_host = RuntimeHost::open(device_install.path()).unwrap();
        let device = DeviceIdentity { id: device_host.identity().owner().device_id, name: "Second owner device".into() };
        let (second, mut bridge) = open_owner_bridge(&installation, &device, Some(&first.hello().machine), SUPPORTED_GENERATIONS).await;
        let second = second.unwrap();
        second.confirm_owner_profile(&ParticipantProfile {name:"Fixture owner".into(),email:"owner@example.test".into()}).await.unwrap();
        assert_ne!(first.hello().caller.device_id, second.hello().caller.device_id);
        assert_eq!(first.hello().caller.participant_id, second.hello().caller.participant_id);
        for capability in [Capability::Navigation, Capability::PersonalViewQuery] {
            assert!(first.hello().capabilities.contains(&capability));
            second.set_signal_interest(target.clone(), capability, true).await.unwrap();
        }
        assert!(first.hello().capabilities.contains(&Capability::NavigationExpansion));
        assert!(!second.hello().capabilities.contains(&Capability::NavigationExpansion));
        assert!(second.call(root.clone(), "navigation_save_expanded_paths", object(json!({"paths":["Folder"]}))).await.is_err());
        call(&first,root.clone(),"navigation_save_expanded_paths",json!({"paths":["Folder"]})).await;
        assert_eq!(call(&first,root.clone(),"navigation_expanded_paths",json!({})).await,json!(["Folder"]));
        assert_eq!(call(&first,child_space.clone(),"navigation_expanded_paths",json!({})).await,json!([]));

        let plan = json!({"key":{"kind":"page","path":"Plan.md"},"title":"Snapshot"});
        let child_plan = json!({"key":{"kind":"page","spaceId":child,"path":"Plan.md"},"title":"Child"});
        let launch = json!({"key":{"kind":"sessionLaunch","launchId":"fixture-launch"},"title":"Now"});
        assert_eq!(call(&first,target.clone(),"navigation_describe",json!({"item":plan})).await["available"], true);
        assert_eq!(call(&first,target.clone(),"navigation_pin",json!({"item":plan})).await["pinned"].as_array().unwrap().len(),1);
        timeout(Duration::from_secs(5), async {
            loop { if matches!(second.next_signal().await.unwrap(), SignalNotification::Changed { ref name, .. } if name == "navigation:changed") { break; } }
        }).await.unwrap();
        assert_eq!(call(&second,target.clone(),"navigation_read",json!({})).await["pinned"][0]["key"],plan["key"]);
        call(&second,target.clone(),"navigation_keep",json!({"item":child_plan,"before":null})).await;
        call(&first,target.clone(),"navigation_keep",json!({"item":launch,"before":child_plan["key"]})).await;
        let state = call(&second,target.clone(),"navigation_read",json!({})).await;
        assert_eq!(state["kept"][0]["key"],launch["key"]);
        assert_eq!(state["kept"][1]["key"],child_plan["key"]);
        let edited = json!({"key":launch["key"],"title":"Changed"});
        assert_eq!(call(&second,target.clone(),"navigation_retitle",json!({"item":edited})).await["kept"][0]["title"],"Changed");
        assert_eq!(call(&first,target.clone(),"navigation_unkeep",json!({"keys":[child_plan["key"]]})).await["kept"].as_array().unwrap().len(),1);
        assert_eq!(call(&first,target.clone(),"navigation_unpin",json!({"keys":[plan["key"]]})).await["pinned"].as_array().unwrap().len(),0);
        call(&first,target.clone(),"navigation_pin",json!({"item":plan})).await;
        let moved = call(&first,root.clone(),"move_content",json!({"from":"Plan.md","toParent":"Folder"})).await;
        assert_eq!(moved["newPath"],"Folder/Plan.md");
        assert_eq!(call(&second,target.clone(),"navigation_read",json!({})).await["pinned"][0]["key"]["path"],"Folder/Plan.md");
        assert_eq!(call(&first,other_target.clone(),"navigation_read",json!({})).await["pinned"],json!([]));
        assert_eq!(call(&first,target.clone(),"navigation_forget",json!({"keys":[launch["key"]]})).await["kept"],json!([]));

        let state = json!({"filter":[{"field":"title","op":"contains","value":"Plan"}],
            "sort":[{"field":"updated","desc":true}],"groupBy":null,"baseViewHash":"saved-hash","updatedAt":"2026-12-02"});
        let lookup = json!({"collectionPath":"","viewName":"Cards"});
        assert_eq!(call(&first,root.clone(),"personal_view_read",lookup.clone()).await,json!({"owner":"participant","state":null}));
        let mutation = json!({"collectionPath":"","viewName":"Cards","state":state});
        assert_eq!(call(&first,root.clone(),"personal_view_write",mutation).await,json!({"owner":"participant","state":state}));
        timeout(Duration::from_secs(5), async {
            loop { if matches!(second.next_signal().await.unwrap(), SignalNotification::Changed { ref name, .. } if name == "personal-view:changed") { break; } }
        }).await.unwrap();
        assert_eq!(call(&second,root.clone(),"personal_view_read",lookup.clone()).await["state"],state);
        assert!(call(&second,child_space,"personal_view_read",lookup.clone()).await["state"].is_null());
        assert!(call(&second,space_scope(&other_address,None),"personal_view_read",lookup.clone()).await["state"].is_null());
        assert_eq!(fs::read(project.join("schema.yaml")).unwrap(),shared_schema);
        assert!(first.call(root.clone(),"personal_view_read",object(json!({"collectionPath":"","viewName":"Cards","projectPath":other}))).await.is_err());
        // The runtime owns the settings across channel disconnect and process restart.
        drop(first);
        drop(second);
        let _ = bridge.kill().await;
        process.kill().await.unwrap();
        let _ = process.wait().await;
        let mut process = installation.command(&[&project,&other]).spawn().unwrap();
        let reconnected = connect(&installation,&mut process).await;
        assert_eq!(call(&reconnected,target.clone(),"navigation_read",json!({})).await["pinned"][0]["key"]["path"],"Folder/Plan.md");
        assert_eq!(call(&reconnected,root.clone(),"personal_view_read",lookup.clone()).await["state"],state);
        assert_eq!(call(&reconnected,root.clone(),"personal_view_write",json!({"collectionPath":"","viewName":"Cards","state":null})).await["state"],Value::Null);
        assert_eq!(fs::read(project.join("schema.yaml")).unwrap(),shared_schema);
        process.kill().await.unwrap();
    }).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_provisioning_preserves_folder_identity_authority_and_outcomes() {
    use svode_protocol::{
        OperationOutcome,
        routing::names::{LOCAL_SELECT_OPERATION, OPEN_FOLDER_OPERATION, SELECT_OPERATION},
    };
    timeout(Duration::from_secs(70), async {
        let home = tempfile::Builder::new().prefix("sv-pv-").tempdir_in("/tmp").unwrap();
        let mut installation = Installation::isolated_in(home.path());
        fs::write(home.path().join(".gitconfig"), "[user]\n    name = Local Fixture\n    email = local@example.test\n").unwrap();
        let fixture = tempfile::tempdir().unwrap();
        // A real clone followed by a controlled local-only checkout makes
        // tracked repair writable without a hidden network access probe.
        // Only the failed-repair target takes this fixture path.
        let real_git = svode_core::page::dates::detect_git_binary().unwrap();
        let bin = fixture.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let wrapper = bin.join("git");
        let failed_checkout = fixture.path().join("failed-repair");
        let clone_target = fixture.path().join("clone");
        let clone_entered = fixture.path().join("clone-entered");
        let clone_release = fixture.path().join("clone-release");
        svode_testkit::write_executable(&wrapper, format!(r#"#!/bin/sh
if [ "$3" = clone ] && [ "$7" = '{}' ]; then
  : > '{}'
  while [ ! -e '{}' ]; do sleep 0.02; done
fi
if [ "$3" = clone ] && [ "$7" = '{}' ]; then
  '{}' "$@" || exit $?
  exec '{}' -C "$7" remote remove origin
fi
exec '{}' "$@"
"#, clone_target.display(), clone_entered.display(), clone_release.display(), failed_checkout.display(), real_git.display(), real_git.display(), real_git.display())).unwrap();
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
        installation.environment.push(("PATH".into(), path));
        let raw = fixture.path().join("raw");
        let raw_alias = fixture.path().join("alias");
        fs::create_dir(&raw).unwrap();
        fs::write(raw.join("Keep.md"), b"original bytes").unwrap();
        std::os::unix::fs::symlink(&raw, &raw_alias).unwrap();
        let (mut process, local) = start_empty_demand(&installation).await;
        let control = LocalControl::new(installation.config(), "provision-test");
        let reader = control.join_only().await.unwrap().unwrap();
        let host = RequestAddress::Host;
        async fn keyed(client: &ChannelClient, operation: &str, params: Value) -> Result<Value, ChannelError> {
            client.call_keyed(RequestAddress::Host, operation, object(params), client.operation_key()).await
        }
        assert!(local.hello().capabilities.contains(&Capability::ProjectProvisioning));
        assert!(local.hello().capabilities.contains(&Capability::ProjectRemoval));
        let identity = call(&local, host.clone(), "get_git_identity", json!({})).await;
        assert_eq!(identity["global"]["name"], "Local Fixture");
        let device_dir = tempfile::tempdir().unwrap();
        let device = RuntimeHost::open(device_dir.path()).unwrap();
        let (paired, _bridge) = open_owner_bridge(
            &installation,
            &DeviceIdentity { id: device.identity().owner().device_id, name: "Paired".into() },
            Some(&local.hello().machine), SUPPORTED_GENERATIONS,
        ).await;
        let paired = paired.unwrap();
        paired.confirm_owner_profile(&ParticipantProfile{name:"Remote Fixture".into(), email:"remote@example.test".into()}).await.unwrap();
        assert!(paired.call(host.clone(), "get_git_identity", Map::new()).await.is_err());
        assert!(keyed(&paired, OPEN_FOLDER_OPERATION, json!({"path":raw})).await.is_err());

        let missing = fixture.path().join("missing");
        assert!(keyed(&local, OPEN_FOLDER_OPERATION, json!({"path":missing})).await.is_err());
        assert!(!missing.exists());
        assert!(keyed(&local, OPEN_FOLDER_OPERATION, json!({"path":raw.join("Keep.md")})).await.is_err());
        // Protected open_folder refuses uninitialized folders rather than scaffolding.
        assert!(matches!(
            keyed(&local, OPEN_FOLDER_OPERATION, json!({"path":raw})).await,
            Err(ChannelError::Operation(RuntimeError::Operation { ref code, .. })) if code == "project_folder_uninitialized"
        ));
        make_project(&raw, "Raw", None);
        seed_routine_store(&raw);
        // Concurrent alias/path preparation must serialize against the same
        // physical claim and registration rather than publish two owners.
        let (opened, alias) = tokio::join!(
            keyed(&local, OPEN_FOLDER_OPERATION, json!({"path":raw})),
            keyed(&reader, OPEN_FOLDER_OPERATION, json!({"path":raw_alias}))
        );
        let opened = opened.unwrap();
        let alias = alias.unwrap();
        let id = opened["id"].as_str().unwrap().to_owned();
        let address = ProjectAddress {machine_id:local.hello().machine.id, project_id:id.clone()};
        assert_eq!(opened["path"], json!(raw.canonicalize().unwrap()));
        assert_eq!(fs::read(raw.join("Keep.md")).unwrap(), b"original bytes");
        assert!(raw.join(".svode/config.json").is_file());
        assert!(raw.join(".git").exists());
        assert!(!raw.join(".svode/index.db").exists());
        assert_eq!(alias["id"],id);
        assert_eq!(registry::read(installation.config()).unwrap().spaces.len(), 1);
        let wrong_path = fixture.path().join("other");
        assert!(keyed(&local, LOCAL_SELECT_OPERATION, json!({"address":address,"expectedPath":wrong_path,"recordOpen":true})).await.is_err());
        assert!(keyed(&local, SELECT_OPERATION, json!({"kind":"registered","address":address})).await.is_err());
        let path=opened["path"].clone();
        assert_eq!(keyed(&local, LOCAL_SELECT_OPERATION, json!({"address":address,"expectedPath":path,"recordOpen":false})).await.unwrap(),json!({"outcome":"opened","address":address}));
        let reg=registry::read(installation.config()).unwrap();
        assert!(reg.last_active.is_none());
        assert!(reg.spaces[0].last_opened.is_none());
        assert_eq!(keyed(&local, LOCAL_SELECT_OPERATION, json!({"address":address,"expectedPath":path,"recordOpen":true})).await.unwrap(),json!({"outcome":"opened","address":address}));
        let reg=registry::read(installation.config()).unwrap();
        assert_eq!(reg.last_active.as_deref(),Some(id.as_str()));
        assert!(reg.spaces[0].last_opened.is_some());
        assert_eq!(call(&local,space_scope(&address,None),"read_page",json!({"path":"Keep.md"})).await["body"],"original bytes");
        let unknown = ProjectAddress{machine_id:local.hello().machine.id,project_id:"not-registered".into()};
        assert!(keyed(&local,LOCAL_SELECT_OPERATION,json!({"address":unknown,"expectedPath":path,"recordOpen":true})).await.is_err());

        // Protected open_folder refuses an unregistered malformed config without
        // mutating the files or registry; unreadable-config fallback is reserved
        // for already-registered projects.
        let malformed=fixture.path().join("malformed");
        fs::create_dir_all(malformed.join(".svode")).unwrap();
        fs::write(malformed.join(".svode/config.json"), b"{").unwrap();
        assert!(keyed(&local,OPEN_FOLDER_OPERATION,json!({"path":malformed})).await.is_err());
        assert_eq!(fs::read(malformed.join(".svode/config.json")).unwrap(),b"{");
        assert!(!malformed.join(".svode/index.db").exists());

        // A pre-existing checkout is authorized through the actual temporary
        // project claim, not merely an operation/capability flag.
        let existing=fixture.path().join("existing");
        fs::create_dir(&existing).unwrap();
        assert!(Command::new("git").arg("-C").arg(&existing).args(["init","-q"]).status().unwrap().success());
        fs::write(existing.join("Existing.md"),b"preserve").unwrap();
        assert!(Command::new("git").arg("-C").arg(&existing).args(["add","."]).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&existing).args(["-c","user.name=Fixture","-c","user.email=fixture@example.test","commit","-qm","Fixture"]).status().unwrap().success());
        let created=keyed(&local,"create_project",json!({"name":"Existing","icon":"","description":null,"path":existing})).await.unwrap();
        assert_eq!(fs::read(existing.join("Existing.md")).unwrap(),b"preserve");
        assert!(existing.join(".svode/config.json").exists());
        assert!(!existing.join(".svode/index.db").exists());
        assert_ne!(created["id"],id);
        let clone_origin=fixture.path().join("origin");
        make_project(&clone_origin, "Clone source", None);
        fs::write(clone_origin.join("Origin.md"),b"clone exact bytes").unwrap();
        assert!(Command::new("git").arg("-C").arg(&clone_origin).args(["add","."]).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&clone_origin).args(["-c","user.name=Fixture","-c","user.email=fixture@example.test","commit","-qm","Fixture"]).status().unwrap().success());
        let url=format!("file://{}",clone_origin.display());
        assert!(keyed(&local,"project_clone",json!({"url":url,"targetPath":existing,"progressId":null})).await.is_err());
        let target=fixture.path().join("clone");
        let clone_key=local.operation_key();
        let progress_id=clone_key.key.to_string();
        {
            let mut progress=local.follow(host.clone(),Capability::ProjectProvisioning,progress_id.clone(),None).await.unwrap();
            let request=local.call_keyed(host.clone(),"project_clone",object(json!({"url":url,"targetPath":target,"progressId":progress_id})),clone_key);
            tokio::pin!(request);
            tokio::select! {
                _ = wait_for_file(&clone_entered) => {},
                result = &mut request => panic!("Clone returned before its fixture gate: {result:?}"),
            }
            // Protected topology serializes clone and unrelated project deletion:
            // release the clone gate so both complete cleanly in order.
            fs::write(&clone_release, []).unwrap();
            loop {
                tokio::select! {
                    biased;
                    item=progress.next()=>match item.unwrap() {
                        Some(PositionedItem::Snapshot{value,..}|PositionedItem::Delta{value,..}) if value.is_object()=>{
                            assert_eq!(value["spacePath"],json!(target));
                            break;
                        },
                        Some(_)=>{},
                        None=>panic!("Missing clone progress"),
                    },
                    result=&mut request=>panic!("Clone returned before progress: {result:?}"),
                }
            }
            // Drop the waiter after the real operation was accepted; only
            // the original key may confirm its outcome on the same host.
        }
        drop(local);
        let cloned=loop {
            match reader.operation_outcome(host.clone(),"project_clone",clone_key).await.unwrap() {
                OperationOutcome::Completed{value}=>break value,
                OperationOutcome::Running=>tokio::time::sleep(Duration::from_millis(20)).await,
                other=>panic!("Clone outcome not confirmed: {other:?}"),
            }
        };
        let existing_address = ProjectAddress {machine_id:reader.hello().machine.id, project_id:created["id"].as_str().unwrap().into()};
        reader.call(host.clone(),"delete_project",object(json!({"id":existing_address.project_id,"hostAddress":existing_address,"deleteFiles":true}))).await.unwrap();
        assert!(!existing.exists());
        assert_eq!(fs::read(target.join("Origin.md")).unwrap(),b"clone exact bytes");
        assert_eq!(registry::read(installation.config()).unwrap().spaces.len(),2);
        let clone_addr=ProjectAddress{ machine_id:reader.hello().machine.id, project_id:cloned["id"].as_str().unwrap().into()};
        assert!(reader.call(host.clone(),"delete_project",object(json!({"id":id,"hostAddress":clone_addr,"deleteFiles":false}))).await.is_err());
        // Settle the accepted work by graceful shutdown, not a timer or
        // automatic replay. Background index maintenance deliberately does
        // not appear in RuntimeLifecycle's interruptible-work inventory.
        loop {
            let status = call(&reader, host.clone(), STATUS_OPERATION, json!({})).await;
            if status["work"].as_array().unwrap().is_empty() { break; }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(call(&reader, host.clone(), STOP_OPERATION, json!({})).await, json!({"outcome":"stopping"}));
        assert!(process.wait().await.unwrap().success());
        drop(reader);
        let (mut process, reader) = start_empty_demand(&installation).await;
        assert_ne!(reader.hello().instance_id, clone_key.instance_id);
        assert!(matches!(reader.operation_outcome(host.clone(), "project_clone", clone_key).await.unwrap(), OperationOutcome::Unknown));
        let registry_before = fs::read(registry::file(installation.config())).unwrap();
        let denied = reader.call(host.clone(),"delete_project",object(json!({"id":clone_addr.project_id,"hostAddress":clone_addr,"deleteFiles":true}))).await;
        assert!(matches!(denied,Err(ChannelError::Operation(RuntimeError::Operation {code,..})) if code == "repository_access_denied"));
        assert_eq!(fs::read(registry::file(installation.config())).unwrap(), registry_before);
        assert_eq!(fs::read(target.join("Origin.md")).unwrap(), b"clone exact bytes");
        for address in [clone_addr, address] {
            reader.call(host.clone(),"delete_project",object(json!({"id":address.project_id,"hostAddress":address,"deleteFiles":false}))).await.unwrap();
        }
        assert_eq!(fs::read(target.join("Origin.md")).unwrap(), b"clone exact bytes");
        assert_eq!(fs::read(raw.join("Keep.md")).unwrap(),b"original bytes");
        assert!(registry::read(installation.config()).unwrap().spaces.is_empty());
        // The old local clone registers after checkout/scaffold, before
        // tracked repair. A failing repair must retain that exact registry ID
        // and checkout bytes, without publishing operational stores.
        let broken_ignore = clone_origin.join(".gitignore");
        if broken_ignore.is_file() { fs::remove_file(&broken_ignore).unwrap(); }
        fs::create_dir(&broken_ignore).unwrap();
        fs::write(broken_ignore.join("Keep"), b"failed repair source bytes").unwrap();
        assert!(Command::new("git").arg("-C").arg(&clone_origin).args(["add","-f","."]).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&clone_origin).args(["-c","user.name=Fixture","-c","user.email=fixture@example.test","commit","-qm","Broken ignore for fixture"]).status().unwrap().success());
        let failed_target = fixture.path().join("failed-repair");
        assert!(keyed(&reader,"project_clone",json!({"url":url,"targetPath":failed_target,"progressId":null})).await.is_err());
        let failed_registration = registry::find_by_path(installation.config(), &failed_target).unwrap();
        assert_eq!(fs::read(failed_target.join(".gitignore/Keep")).unwrap(), b"failed repair source bytes");
        assert!(!failed_target.join(".svode/index.db").exists());
        assert!(failed_target.is_dir());
        assert!(!failed_registration.id.is_empty());
        assert!(!installation.config().join(".rt/service.json").exists());
        process.kill().await.unwrap();
    }).await.expect("local provisioning fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authenticated_owner_provisions_projects_with_keyed_outcomes_and_host_progress() {
    timeout(Duration::from_secs(70), async {
use svode_protocol::{OperationOutcome,routing::names::{LIST_OPERATION,SELECT_OPERATION}};
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let origin = fixture.path().join("origin");
        make_project(&origin, "Clone source", None);
        fs::write(origin.join("Origin.md"), "A real host repository source.").unwrap();
        assert!(Command::new("git").arg("-C").arg(&origin).args(["add", "."]).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&origin).args(["-c","user.name=Fixture","-c","user.email=fixture@example.test","commit","-qm","Fixture"]).status().unwrap().success());
        let url = format!("file://{}", origin.display());
        let (mut process, local) = start_empty_demand(&installation).await;
        assert!(local.hello().capabilities.contains(&Capability::ProjectProvisioning));
        assert_eq!(call(&local,RequestAddress::Host,"project_target_exists",json!({"path":origin})).await,true);
        let device = |name:&str| DeviceIdentity{
            id:RuntimeHost::open(tempfile::tempdir().unwrap().path()).unwrap().identity().owner().device_id,
            name:name.into()
        };
        let first_device=device("Creator");
        let second_device=device("Verifier");
        let (first, _first_bridge)=open_owner_bridge(&installation,&first_device,Some(&local.hello().machine),SUPPORTED_GENERATIONS).await;
        let first=first.unwrap();
        first.confirm_owner_profile(&ParticipantProfile{name:"Fixture".into(),email:"fixture@example.test".into()}).await.unwrap();
        let (second,_second_bridge)=open_owner_bridge(&installation,&second_device,Some(&local.hello().machine),SUPPORTED_GENERATIONS).await;
        let second=second.unwrap();
        assert!(first.hello().capabilities.contains(&Capability::ProjectProvisioning));
        assert!(call(&first,RequestAddress::Host,LIST_OPERATION,json!({})).await.as_array().unwrap().is_empty());
        let target = fixture.path().join("New project");
        assert_eq!(call(&first,RequestAddress::Host,"project_target_exists",json!({"path":target})).await,false);
        assert!(first.call(RequestAddress::Host,"project_target_exists",object(json!({"path":"relative"}))).await.is_err());
        let params = object(json!({"name":"New project","icon":"📁","description":"host","path":target}));
        let key = first.operation_key();
        assert!(first.call(RequestAddress::Host,"create_project",params.clone()).await.is_err());
        // Two identical calls cannot create two registrations; deliberately
        // discard the first result and verify it from another device.
        let (discarded, created)=tokio::join!(
            first.call_keyed(RequestAddress::Host,"create_project",params.clone(),key),
            second.call_keyed(RequestAddress::Host,"create_project",params.clone(),key)
        );
        assert!(discarded.is_ok());
        let created=created.unwrap();
        drop(first);
        let result=second.operation_outcome(RequestAddress::Host,"create_project",key).await.unwrap();
        assert!(matches!(result,OperationOutcome::Completed{value} if value==created));
        assert_eq!(registry::read(installation.config()).unwrap().spaces.len(),1);
        assert_eq!(created["name"],"New project");
        assert!(target.join(".svode/config.json").is_file());
        let address = ProjectAddress { machine_id: second.hello().machine.id, project_id:created["id"].as_str().unwrap().into() };
        let selected=second.call_keyed(RequestAddress::Host,SELECT_OPERATION,object(json!({"kind":"registered","address":address})),second.operation_key()).await.unwrap();
        assert_eq!(selected,json!(address));
        assert_eq!(call(&second,space_scope(&address,None),"get_space_config",json!({})).await["name"],"New project");
        assert_eq!(call(&second,RequestAddress::Host,"project_target_exists",json!({"path":target})).await,true);
        assert!(second.call_keyed(RequestAddress::Host,"create_project",params,second.operation_key()).await.is_err());
        assert_eq!(registry::read(installation.config()).unwrap().spaces.len(),1);
        let clone_target=fixture.path().join("Host clone");
        let (lost_client, mut lost_bridge)=open_owner_bridge(&installation,&first_device,Some(&local.hello().machine),SUPPORTED_GENERATIONS).await;
        let lost_client=lost_client.unwrap();
        let progress_id=lost_client.operation_key().key.to_string();
        let clone_params=object(json!({"url":url,"targetPath":clone_target,"progressId":progress_id}));
        let clone_key=lost_client.operation_key();
        {
            let mut progress=lost_client.follow(RequestAddress::Host,Capability::ProjectProvisioning,progress_id,None).await.unwrap();
            let request=lost_client.call_keyed(RequestAddress::Host,"project_clone",clone_params.clone(),clone_key);
            tokio::pin!(request);
            loop {
                tokio::select! {
                    biased;
                    item=progress.next()=>match item.unwrap() {
                        Some(PositionedItem::Snapshot{value,..}|PositionedItem::Delta{value,..})=>{
                            if value.is_object(){assert_eq!(value["spacePath"],json!(clone_target));break;}
                        },
                        Some(PositionedItem::Gap)=>{},
                        None=>panic!("Clone progress ended before Git reported an update"),
                    },
                    result=&mut request => panic!("Clone returned before its progress: {result:?}"),
                }
            }
            // A real accepted clone has begun. The request waiter is dropped
            // without consuming the answer and the SSH bridge disconnects.
        }
        drop(lost_client);
        let _=lost_bridge.kill().await;
        let cloned=loop {
            match second.operation_outcome(RequestAddress::Host,"project_clone",clone_key).await.unwrap() {
                OperationOutcome::Completed{value}=>break value,
                OperationOutcome::Running=>tokio::time::sleep(Duration::from_millis(20)).await,
                other=>panic!("Accepted clone outcome did not survive disconnect: {other:?}"),
            }
        };
        assert_eq!(second.call_keyed(RequestAddress::Host,"project_clone",clone_params,clone_key).await.unwrap(),cloned);
        assert_eq!(fs::read_to_string(clone_target.join("Origin.md")).unwrap(),"A real host repository source.");
        assert_eq!(registry::read(installation.config()).unwrap().spaces.len(),2);
        assert!(second.call_keyed(RequestAddress::Host,"project_clone",object(json!({"url":url,"targetPath":clone_target,"progressId":null})),second.operation_key()).await.is_err());
        let clone_address=ProjectAddress{machine_id:second.hello().machine.id,project_id:cloned["id"].as_str().unwrap().into()};
        assert_ne!(clone_address,address);
        let selected=second.call_keyed(RequestAddress::Host,SELECT_OPERATION,object(json!({"kind":"registered","address":clone_address})),second.operation_key()).await.unwrap();
        assert_eq!(selected,json!(clone_address));
        assert_eq!(call(&second,space_scope(&clone_address,None),"get_space_config",json!({})).await["name"],"Clone source");
        // A missing folder whose exact host record still exists is not a
        // new destination; a concurrent deletion cannot resurrect it.
        let stale=fixture.path().join("Missing registered project");
        let stale_id=registry::register(installation.config(),&stale).unwrap();
        let stale_result=second.call_keyed(RequestAddress::Host,"create_project",
            object(json!({"name":"New","icon":"","description":null,"path":stale})),second.operation_key()).await;
        assert!(stale_result.is_err());
        assert!(!stale.exists());
        assert!(registry::find(installation.config(),&stale_id).unwrap().is_some());
        process.kill().await.unwrap();
    }).await.unwrap();
}

/// The generic terminal is a real host process, not a client shell or a
/// connection resource. Switching the addressed project and closing the last
/// client cannot change its cwd, current process, output position or work lease.
#[tokio::test(flavor = "multi_thread")]
async fn generic_terminals_keep_their_project_process_across_owner_connections() {
    timeout(Duration::from_secs(55), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let a = fixture.path().join("project-a");
        let child = make_project(&a, "A", Some("notes")).unwrap();
        let b = fixture.path().join("project-b");
        make_project(&b, "B", None);
        let resource = a.join("notes/with ' quote.md");
        fs::write(&resource, "fixture").unwrap();
        let runtime = RuntimeHost::open(installation.config()).unwrap();
        let a_address = register(&installation, &a, "terminal-a", &runtime);
        let b_address = register(&installation, &b, "terminal-b", &runtime);
        let a_scope = project_scope(&a_address);
        let b_scope = project_scope(&b_address);
        let space = space_scope(&a_address, Some(child.clone()));

        // A deterministic real login-shell process without reading the
        // developer's personal shell initialization.
        let shell = fixture.path().join("shell");
        svode_testkit::write_executable(&shell, "#!/bin/sh\nexec /bin/sh\n").unwrap();
        let mut process = installation.command(&[&a, &b])
            .env("SHELL", &shell)
            .spawn().unwrap();
        let direct = connect(&installation, &mut process).await;
        let device_install = tempfile::tempdir().unwrap();
        let device_host = RuntimeHost::open(device_install.path()).unwrap();
        let device = DeviceIdentity { id: device_host.identity().owner().device_id, name: "Terminal fixture".into() };
        let (owner, mut bridge) = open_owner_bridge(&installation, &device, Some(&direct.hello().machine), SUPPORTED_GENERATIONS).await;
        let owner = owner.unwrap();
        owner.confirm_owner_profile(&ParticipantProfile { name: "Fixture owner".into(), email: "owner@example.test".into() }).await.unwrap();
        assert!(owner.hello().capabilities.contains(&Capability::Terminals));

        let spawn = |target: RequestAddress| {
            let client = &owner;
            async move {
                client.call_keyed(target, "terminal_spawn",
                    object(json!({"cols":80,"rows":24})), client.operation_key()).await.unwrap()
            }
        };
        let one = spawn(space.clone()).await;
        let two = spawn(space_scope(&b_address,None)).await;
        let one_id = one["ptyId"].as_str().unwrap();
        let two_id = two["ptyId"].as_str().unwrap();
        assert_eq!(one["projectAddress"], json!(a_address));
        assert_eq!(one["spaceId"], child);
        assert_eq!(one["instanceId"], json!(owner.hello().instance_id));
        assert_eq!(one["cwd"], a.join("notes").canonicalize().unwrap().to_str().unwrap());
        assert_eq!(two["projectAddress"], json!(b_address));
        assert_eq!(call(&owner,a_scope.clone(),"terminal_list",json!({})).await, json!([one.clone()]));
        assert_eq!(call(&owner,b_scope.clone(),"terminal_list",json!({})).await, json!([two.clone()]));
        let mut view = owner.follow(a_scope.clone(), Capability::Terminals, one_id.into(), None).await.unwrap();
        let first_snapshot = terminal_snapshot(&mut view).await;
        let first_grant = first_snapshot["writer"]["grant"].clone();
        assert!(!first_grant.is_null());
        assert!(owner.call(b_scope.clone(),"terminal_resize",object(json!({"ptyId":one_id,"grant":first_grant,"cols":90,"rows":35}))).await.is_err());
        assert!(owner.follow(b_scope.clone(), Capability::Terminals, one_id.into(), None).await.is_err());
        assert!(owner.call(b_scope.clone(),"terminal_kill",object(json!({"ptyId":one_id}))).await.is_err());
        assert!(owner.call(b_scope.clone(),"terminal_write",object(json!({"ptyId":one_id,"grant":first_grant,"data":"exit\r"}))).await.is_err());

        let quoted = call(&owner, space.clone(), "terminal_prepare_resource_paths",
            json!({"ptyId":one_id,"version":1,"resourceKind":"file","relativePath":"with ' quote.md"})).await;
        let quoted_text = quoted.as_str().unwrap();
        let unquoted = quoted_text.strip_prefix("'").unwrap().strip_suffix("'").unwrap().replace("'\"'\"'", "'");
        assert_eq!(Path::new(&unquoted).canonicalize().unwrap(), resource.canonicalize().unwrap());
        assert!(quoted_text.contains("'\"'\"'"));
        assert!(owner.call(space.clone(),"terminal_prepare_resource_paths",
            object(json!({"ptyId":one_id,"version":1,"resourceKind":"file","relativePath":"../.svode/config.json"}))).await.is_err());
        assert!(owner.call(a_scope.clone(),"terminal_prepare_paths",object(json!({"ptyId":one_id,"paths":[resource]}))).await.is_err());
        let local_quoted = call(&direct,a_scope.clone(),"terminal_prepare_paths",json!({"ptyId":one_id,"paths":[resource]})).await;
        let local_unquoted = local_quoted.as_str().unwrap().strip_prefix("'").unwrap().strip_suffix("'").unwrap().replace("'\"'\"'", "'");
        assert_eq!(Path::new(&local_unquoted).canonicalize().unwrap(), resource.canonicalize().unwrap());

        call(&owner,a_scope.clone(),"terminal_resize",json!({"ptyId":one_id,"grant":first_grant,"cols":111,"rows":42})).await;
        call(&owner,a_scope.clone(),"terminal_write",json!({"ptyId":one_id,"grant":first_grant,"data":"printf '\\nPID:%s\\nCWD:%s\\n' \"$$\" \"$PWD\"; stty size\r"})).await;
        let output = terminal_until(&mut view,|text| text.contains("42 111") && text.lines().any(|line| line.trim().strip_prefix("CWD:").is_some_and(|path| Path::new(path).canonicalize().ok() == a.join("notes").canonicalize().ok()))).await;
        let pid = output.lines().filter_map(|line| line.trim().strip_prefix("PID:").and_then(|pid| pid.parse::<u32>().ok())).next().unwrap();

        let second_install = tempfile::tempdir().unwrap();
        let second_identity = RuntimeHost::open(second_install.path()).unwrap();
        let second_device = DeviceIdentity { id: second_identity.identity().owner().device_id, name: "Second terminal device".into() };
        assert_ne!(device.id, second_device.id);
        let (observer, mut observer_bridge) = open_owner_bridge(&installation, &second_device, None, SUPPORTED_GENERATIONS).await;
        let observer = observer.unwrap();
        let mut second_view = observer.follow(a_scope.clone(), Capability::Terminals, one_id.into(), None).await.unwrap();
        let second_snapshot = terminal_snapshot(&mut second_view).await;
        assert_eq!(second_snapshot["writer"]["name"], device.name);
        assert!(second_snapshot["writer"]["grant"].is_null());
        assert!(observer.call(a_scope.clone(),"terminal_write",object(json!({"ptyId":one_id,"grant":first_grant,"data":"STALE\r"}))).await.is_err());
        assert!(observer.call(a_scope.clone(),"terminal_resize",object(json!({"ptyId":one_id,"grant":first_grant,"cols":200,"rows":30}))).await.is_err());
        call(&observer,a_scope.clone(),"terminal_takeover",json!({"ptyId":one_id,"attachment":second_snapshot["attachmentId"]})).await;
        let previous_writer = terminal_writer(&mut view).await;
        assert_eq!(previous_writer["name"], second_device.name);
        assert!(previous_writer["grant"].is_null());
        let new_writer = terminal_writer(&mut second_view).await;
        let second_grant = new_writer["grant"].clone();
        assert!(!second_grant.is_null());
        assert!(owner.call(a_scope.clone(),"terminal_write",object(json!({"ptyId":one_id,"grant":first_grant,"data":"STALE\r"}))).await.is_err());
        assert!(owner.call(a_scope.clone(),"terminal_resize",object(json!({"ptyId":one_id,"grant":first_grant,"cols":200,"rows":30}))).await.is_err());
        let status: LifecycleStatus = serde_json::from_value(call(&owner,RequestAddress::Host,STATUS_OPERATION,json!({})).await).unwrap();
        assert_eq!(status.work.iter().filter(|item| matches!(&item.work, Work::Operation {operation, ..} if operation == "terminal")).count(),2);
        // Neither removal of this project nor an unconfirmed runtime stop can
        // proceed while its terminal retains the accepted long-running work.
        assert!(owner.call(RequestAddress::Host,"delete_project",object(json!({"id":a_address.project_id,"hostAddress":a_address,"deleteFiles":false}))).await.is_err());
        assert_eq!(call(&owner,RequestAddress::Host,STOP_OPERATION,json!({})).await["outcome"],"needs_confirmation");

        let first_instance = owner.hello().instance_id;
        let resume = view.resume_position();
        drop(view);
        drop(owner);
        drop(direct);
        assert!(bridge.wait().await.unwrap().success());

        call(&observer,a_scope.clone(),"terminal_write",json!({"ptyId":one_id,"grant":second_grant,"data":"printf '\nDURING:%s\n' \"$$\"\r"})).await;
        terminal_until(&mut second_view, |text| text.contains(&format!("DURING:{pid}"))).await;

        let (returned, mut returned_bridge) = open_owner_bridge(&installation,&device,None,SUPPORTED_GENERATIONS).await;
        let returned = returned.unwrap();
        assert_eq!(returned.hello().instance_id, first_instance);
        let b_list = call(&returned,b_scope.clone(),"terminal_list",json!({})).await;
        assert_eq!(b_list[0]["ptyId"],two_id);
        let a_list = call(&returned,a_scope.clone(),"terminal_list",json!({})).await;
        assert_eq!(a_list[0]["ptyId"],one_id);
        assert_eq!(a_list[0]["cols"],111);
        let mut restored = returned.follow(a_scope.clone(), Capability::Terminals, one_id.into(), resume).await.unwrap();
        let replay = terminal_snapshot(&mut restored).await;
        assert!(!replay["gap"].as_bool().unwrap());
        assert_eq!(replay["writer"]["name"], second_device.name);
        assert!(replay["writer"]["grant"].is_null());
        let replayed = replay["chunks"].as_array().unwrap().iter().map(|chunk| chunk["data"].as_str().unwrap()).collect::<String>();
        assert!(replayed.contains(&format!("DURING:{pid}")));
        assert!(!replayed.contains(&format!("PID:{pid}")));
        drop(second_view);
        drop(observer);
        assert!(observer_bridge.wait().await.unwrap().success());
        assert!(terminal_writer(&mut restored).await.is_null());
        call(&returned,a_scope.clone(),"terminal_takeover",json!({"ptyId":one_id,"attachment":replay["attachmentId"]})).await;
        let returned_grant = terminal_writer(&mut restored).await["grant"].clone();
        assert_ne!(returned_grant, first_grant);
        assert!(returned.call(a_scope.clone(),"terminal_write",object(json!({"ptyId":one_id,"grant":first_grant,"data":"STALE\r"}))).await.is_err());
        call(&returned,a_scope.clone(),"terminal_write",json!({"ptyId":one_id,"grant":returned_grant,"data":"printf '\nRETURN:%s\n' \"$$\"\r"})).await;
        terminal_until(&mut restored, |text| text.contains(&format!("RETURN:{pid}"))).await;

        call(&returned,b_scope.clone(),"terminal_kill",json!({"ptyId":two_id})).await;
        assert_eq!(call(&returned,b_scope.clone(),"terminal_list",json!({})).await,json!([]));
        assert_eq!(call(&returned,a_scope.clone(),"terminal_list",json!({})).await[0]["live"],true);
        call(&returned,a_scope.clone(),"terminal_write",json!({"ptyId":one_id,"grant":returned_grant,"data":"exit\r"})).await;
        timeout(Duration::from_secs(8),async {
            loop {
                let list = call(&returned,a_scope.clone(),"terminal_list",json!({})).await;
                if list[0]["live"] == false {
                    let status = call(&returned,RequestAddress::Host,STATUS_OPERATION,json!({})).await;
                    if status["work"].as_array().unwrap().is_empty() { break; }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("shell exit releases live work");
        drop(restored);
        call(&returned,a_scope.clone(),"terminal_kill",json!({"ptyId":one_id})).await;
        assert_eq!(call(&returned,a_scope.clone(),"terminal_list",json!({})).await,json!([]));

        // Confirmation also terminates an actual live shell owned by the host.
        let remaining = returned.call_keyed(space_scope(&b_address,None),"terminal_spawn",
            object(json!({"cols":80,"rows":24})),returned.operation_key()).await.unwrap();
        let remaining_id = remaining["ptyId"].as_str().unwrap();
        let mut final_view = returned.follow(b_scope.clone(), Capability::Terminals, remaining_id.into(), None).await.unwrap();
        let final_grant = terminal_snapshot(&mut final_view).await["writer"]["grant"].clone();
        call(&returned,b_scope.clone(),"terminal_write",json!({"ptyId":remaining_id,"grant":final_grant,"data":"printf '\\nPID:%s\\n' \"$$\"\r"})).await;
        let text = terminal_until(&mut final_view,|text| text.lines().any(|line| line.trim().strip_prefix("PID:").is_some_and(|pid| pid.parse::<u32>().is_ok()))).await;
        let remaining_pid = text.lines().filter_map(|line| line.trim().strip_prefix("PID:").and_then(|pid| pid.parse::<u32>().ok())).next().unwrap();
        // The inherited byte-channel stream budget is finite. A fifth
        // attachment receives a typed busy response; cancelling one stream
        // releases that resource without stopping the PTY or its other views.
        let mut extra_views = Vec::new();
        for _ in 1..svode_protocol::stream::MAX_STREAMS_PER_DIRECTION {
            let mut extra = returned.follow(b_scope.clone(), Capability::Terminals, remaining_id.into(), None).await.unwrap();
            assert_eq!(terminal_snapshot(&mut extra).await["live"], true);
            extra_views.push(extra);
        }
        assert!(matches!(returned.follow(b_scope.clone(), Capability::Terminals, remaining_id.into(), None).await,
            Err(ChannelError::Operation(RuntimeError::TransportBusy))));
        drop(extra_views.pop());
        let resume_position = final_view.resume_position().unwrap().position;
        let mut recovered = timeout(Duration::from_secs(8), async {
            loop {
                let resume = returned.resume_at(b_scope.clone(), Capability::Terminals, remaining_id.into(), resume_position);
                match returned.follow(b_scope.clone(), Capability::Terminals, remaining_id.into(), Some(resume)).await {
                    Ok(view) => break view,
                    Err(ChannelError::Operation(RuntimeError::TransportBusy)) => tokio::time::sleep(Duration::from_millis(20)).await,
                    Err(error) => panic!("terminal stream recovery failed: {error:?}"),
                }
            }
        }).await.expect("released stream credit");
        let recovery = terminal_snapshot(&mut recovered).await;
        assert_eq!(recovery["live"], true);
        assert!(recovery["chunks"].as_array().unwrap().iter().all(|chunk| chunk["position"].as_u64().unwrap() > resume_position));
        assert!(!recovery["chunks"].as_array().unwrap().iter().any(|chunk| chunk["data"].as_str().unwrap().contains(&format!("PID:{remaining_pid}"))));
        drop(recovered);
        drop(extra_views);
        let status = call(&returned,RequestAddress::Host,STATUS_OPERATION,json!({})).await;
        assert_eq!(call(&returned,RequestAddress::Host,STOP_OPERATION,json!({"confirmation":status["confirmation"]})).await["outcome"],"stopping");
        assert!(process.wait().await.unwrap().success());
        assert!(returned_bridge.wait().await.unwrap().success());
        assert!(!Command::new("ps").args(["-p", &remaining_pid.to_string()]).output().unwrap().status.success());
    }).await.expect("shared terminal host process scenario");
}

async fn terminal_snapshot(stream: &mut PositionedStream<'_>) -> Value {
    let item = timeout(Duration::from_secs(8), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let PositionedItem::Snapshot { value, .. } = item else {
        panic!("terminal attachment did not start with a snapshot")
    };
    value
}

async fn terminal_writer(stream: &mut PositionedStream<'_>) -> Value {
    timeout(Duration::from_secs(8), async {
        loop {
            match stream.next().await.unwrap().unwrap() {
                PositionedItem::Delta { value, .. } if value["type"] == "writer" => {
                    return value["writer"].clone();
                }
                PositionedItem::Snapshot { value, .. } => return value["writer"].clone(),
                _ => {}
            }
        }
    })
    .await
    .expect("terminal writer transition")
}

async fn terminal_until(stream: &mut PositionedStream<'_>, ready: impl Fn(&str) -> bool) -> String {
    timeout(Duration::from_secs(8), async {
        let mut text = String::new();
        loop {
            match stream.next().await.unwrap().unwrap() {
                PositionedItem::Delta { value, .. } if value["type"] == "output" => {
                    text.push_str(value["data"].as_str().unwrap())
                }
                PositionedItem::Snapshot { value, .. } => {
                    assert_eq!(value["gap"], false);
                    for chunk in value["chunks"].as_array().unwrap() {
                        text.push_str(chunk["data"].as_str().unwrap());
                    }
                }
                _ => {}
            }
            if ready(&text) {
                return text;
            }
        }
    })
    .await
    .expect("terminal did not produce expected output")
}

// The test executable doubles as a synthetic local HTTP App, so the process
// integration needs no external provider, interpreter dependency or network.
#[test]
fn process_app_fixture_worker() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    if std::env::var("SVODE_PROCESS_APP_FIXTURE").as_deref() != Ok("run") {
        return;
    }
    let port: u16 = std::env::var("FIXTURE_PORT").unwrap().parse().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let evidence = match std::env::var("FIXTURE_TOKEN").as_deref() {
        Ok("fixture-secret-a") => "host-value-a",
        Ok("fixture-secret-b") => "host-value-b",
        Ok("literal-b") => "literal-b",
        _ => panic!("the host did not resolve the fixture environment"),
    };
    fs::write("environment.ok", evidence).unwrap();
    let mut starts = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("starts.log")
        .unwrap();
    writeln!(starts, "{}", std::process::id()).unwrap();
    println!("fixture-app-ready");
    loop {
        // A failing integration fixture removes the synthetic owner. Do not
        // leave its independent test process behind after a failed assertion.
        if fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("heartbeat.log")
            .and_then(|mut file| writeln!(file, "tick"))
            .is_err()
        {
            return;
        }
        match listener.accept() {
            Ok((mut socket, _)) => {
                let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request);
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("fixture listener failed: {error}"),
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn app_fixture_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn write_process_app(owner: &Path, port: u16, variable: &str, external: bool) {
    fs::create_dir_all(owner).unwrap();
    let exe = std::env::current_exe().unwrap();
    let start = if external {
        json!(["/bin/sh", "-c", "exit 0"])
    } else {
        json!([exe, "--exact", "process_app_fixture_worker", "--nocapture"])
    };
    let setup = json!([
        "/bin/sh",
        "-c",
        "echo setup >> setups.log; echo fixture-setup"
    ]);
    let manifest = format!(
        "runtime:\n  type: process\n  setup:\n    argv: {setup}\n  start:\n    argv: {start}\n  url: http://127.0.0.1:{port}\nenvironment:\n  SVODE_PROCESS_APP_FIXTURE: run\n  FIXTURE_PORT: \"{port}\"\n  FIXTURE_TOKEN: {}\n",
        serde_json::to_string(variable).unwrap()
    );
    fs::write(owner.join("app.yaml"), manifest).unwrap();
}

fn app_lines(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|value| value.lines().count())
        .unwrap_or(0)
}

fn app_pid(owner: &Path) -> u32 {
    fs::read_to_string(owner.join("starts.log"))
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .parse()
        .unwrap()
}

async fn app_status(
    client: &ChannelClient,
    scope: RequestAddress,
    space_id: &str,
    owner: &str,
) -> Value {
    call(
        client,
        scope,
        "app_process_status",
        json!({"spaceId": space_id, "ownerPath":owner}),
    )
    .await
}
async fn app_control(
    client: &ChannelClient,
    scope: RequestAddress,
    space_id: &str,
    owner: &str,
    action: &str,
) -> Value {
    client
        .call_keyed(
            scope,
            "app_process_control_host",
            object(json!({
                "spaceId":space_id, "ownerPath":owner, "action": action,
            })),
            client.operation_key(),
        )
        .await
        .unwrap()
}
async fn app_phase(
    client: &ChannelClient,
    scope: RequestAddress,
    space_id: &str,
    owner: &str,
    phase: &str,
) -> Value {
    let mut last_status = Value::Null;
    timeout(Duration::from_secs(12), async {
        loop {
            let status = app_status(client, scope.clone(), space_id, owner).await;
            if status["phase"] == phase {
                return status;
            }
            assert_ne!(
                status["phase"], "failed",
                "unexpected launch failure: {status:?}"
            );
            last_status = status;
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("App {owner} expected phase {phase}; last status: {last_status:?}"))
}
async fn no_app_heartbeat(owner: &Path) {
    // Wait for the signal to terminate the child, then prove no more writes.
    tokio::time::sleep(Duration::from_millis(160)).await;
    let before = app_lines(&owner.join("heartbeat.log"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(before, app_lines(&owner.join("heartbeat.log")));
}
async fn continued_app_heartbeat(owner: &Path) {
    let before = app_lines(&owner.join("heartbeat.log"));
    timeout(Duration::from_secs(3), async {
        while app_lines(&owner.join("heartbeat.log")) <= before {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("App heartbeat continues");
}

#[tokio::test(flavor = "multi_thread")]
async fn process_apps_keep_host_owner_work_and_control_across_client_disconnect() {
    timeout(Duration::from_secs(75), async {
        let installation = Installation::isolated();
        svode_core::variables::DeviceSecretStore::new(installation.config()).use_file().unwrap();
        let fixture = tempfile::tempdir().unwrap();
        let a = fixture.path().join("a");
        let b = fixture.path().join("b");
        let denied = fixture.path().join("denied");
        let child_a = make_project(&a, "A", Some("notes")).unwrap();
        let child_b = make_project(&b, "B", Some("notes")).unwrap();
        make_project(&denied, "Not served", None);
        let owner_a = a.join("notes/app");
        let owner_b = b.join("notes/app");
        let external_owner = b.join("notes/external");
        let mut ports = Vec::new();
        while ports.len() < 3 {
            let port = app_fixture_port();
            if !ports.contains(&port) { ports.push(port); }
        }
        let (port_a, port_b, port_external) = (ports[0], ports[1], ports[2]);
        write_process_app(&owner_a, port_a, "${APP_TEST_TOKEN}", false);
        write_process_app(&owner_b, port_b, "literal-b", false);
        write_process_app(&external_owner, port_external, "literal-b", true);
        let static_owner = a.join("notes/site");
        fs::create_dir_all(&static_owner).unwrap();
        fs::write(static_owner.join("app.yaml"), "runtime:\n  type: static\n  publicRoot: public\n  entry: index.html\n").unwrap();
        let url_owner = a.join("notes/url");
        fs::create_dir_all(&url_owner).unwrap();
        fs::write(url_owner.join("app.yaml"),"runtime:\n  type: url\n  url: https://example.invalid\n").unwrap();
        let invalid_owner = a.join("notes/invalid");
        fs::create_dir_all(&invalid_owner).unwrap();
        fs::write(invalid_owner.join("app.yaml"), "runtime:\n  type: process\n").unwrap();

        let host = RuntimeHost::open(installation.config()).unwrap();
        let a_address = register(&installation, &a, "app-a", &host);
        let b_address = register(&installation, &b, "app-b", &host);
        let denied_address = register(&installation, &denied, "denied", &host);
        let (a_scope,b_scope) = (project_scope(&a_address),project_scope(&b_address));
        installation.ensure_server_profile();
        let startup = local::lock_startup(installation.config()).await.unwrap();
        fs::write(startup.directory().join("demand.json"), serde_json::to_vec(&json!({
            "paths": [&a, &b],
            "guarantees": Guarantees {
                mode:RuntimeMode::OnDemand, supervisor:Supervisor::Detached,
                last_logout:LoginSurvival::Unknown, boot_start:BootStart::NotStarted,
                condition:HostCondition::NoUserManager, action:OwnerAction::ConfigureSupervisor
            }
        })).unwrap()).unwrap();
        drop(startup);
        let mut server = installation.command(&[]).arg("--serve-on-demand").stdout(Stdio::null()).spawn().unwrap();
        let direct = connect(&installation, &mut server).await;
        let machine = direct.hello().machine.clone();
        let instance = direct.hello().instance_id;
        let client_fixture = tempfile::tempdir().unwrap();
        let client_identity = RuntimeHost::open(client_fixture.path()).unwrap();
        let device = DeviceIdentity{id:client_identity.identity().owner().device_id,name:"App client".into()};
        let (first, mut first_bridge) = open_owner_bridge(&installation,&device,Some(&machine),SUPPORTED_GENERATIONS).await;
        let first = first.unwrap();
        first.confirm_owner_profile(&ParticipantProfile{name:"App fixture".into(),email:"app@example.test".into()}).await.unwrap();
        assert!(first.hello().capabilities.contains(&Capability::AppProcess));

        // Metadata, readback and refusals never start a process.
        assert_eq!(call(&first,a_scope.clone(),"app_manifest_metadata",json!({"spaceId":child_a,"ownerPath":"app"})).await["status"],"metadata");
        assert_eq!(app_status(&first,a_scope.clone(),&child_a,"app").await["phase"],"not_running");
        assert!(!owner_a.join("starts.log").exists());
        for (scope, args) in [
            (project_scope(&denied_address), json!({"spaceId":child_a,"ownerPath":"app"})),
            (b_scope.clone(), json!({"spaceId":child_a,"ownerPath":"app"})),
            (a_scope.clone(), json!({"spaceId":child_a,"ownerPath":"../app"})),
            (a_scope.clone(), json!({"spaceId":null,"ownerPath":"notes/app"})),
            (a_scope.clone(), json!({"spaceId":child_a,"ownerPath":owner_b})),
            (a_scope.clone(), json!({"spaceId":child_a,"ownerPath":"site"})),
            (a_scope.clone(), json!({"spaceId":child_a,"ownerPath":"url"})),
            (a_scope.clone(), json!({"spaceId":child_a,"ownerPath":"invalid"})),
        ] {
            let error = first.call(scope.clone(),"app_process_status",object(args.clone())).await.unwrap_err();
            assert!(!format!("{error:?}").contains(fixture.path().to_str().unwrap()));
            let mut control = object(args);
            control.insert("action".into(),json!("start"));
            let error = first.call_keyed(scope,"app_process_control_host",control,first.operation_key()).await.unwrap_err();
            assert!(!format!("{error:?}").contains(fixture.path().to_str().unwrap()));
        }
        assert!(matches!(first.call_keyed(a_scope.clone(),"app_manifest_inspect",object(json!({"spaceId":child_a,"ownerPath":"app"})),first.operation_key()).await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))));
        assert!(matches!(first.call_keyed(a_scope.clone(),"app_process_open_host",object(json!({"spaceId":child_a,"ownerPath":"app"})),first.operation_key()).await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))));
        for (operation, args) in [
            ("app_local_view_prepare",json!({"spaceId":child_a,"ownerPath":"app","opening":true})),
            ("app_local_view_control",json!({"spaceId":child_a,"ownerPath":"app","action":"start"})),
        ] {
            assert!(matches!(first.call_keyed(a_scope.clone(),operation,object(args),first.operation_key()).await,
                Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))));
        }
        assert!(matches!(first.call(a_scope.clone(),"app_local_view_status",object(json!({"spaceId":child_a,"ownerPath":"url"}))).await,
            Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))));

        assert!(!owner_a.join("starts.log").exists());

        assert!(matches!(first.call(a_scope.clone(),"app_process_control_host",object(json!({"spaceId":child_a,"ownerPath":"app","action":"start"}))).await,
            Err(ChannelError::Operation(RuntimeError::OperationKeyRequired))));
        let missing = app_control(&first,a_scope.clone(),&child_a,"app","start").await;
        assert_eq!(missing["status"],"blocked");
        assert_eq!(missing["reason"],"missing_app_variables");
        assert!(missing["missingVariables"].as_array().unwrap().iter().any(|name| name["entryName"]=="APP_TEST_TOKEN"));
        assert!(!owner_a.join("starts.log").exists());
        let catalog = call(&first,RequestAddress::Host,"get_app_variables",json!({})).await;
        call(&first,RequestAddress::Host,"upsert_app_variable",json!({"input":{
            "source":{"owner":{"scope":"global"},"name":"APP_TEST_TOKEN"},
            "mode":"local","kind":"secret","operation":"create",
            "value":"fixture-secret-a","revision":catalog["owners"][0]["revision"]
        }})).await;

        // Global source names are not implicitly inherited by an App. Use
        // the established binding contract on the host's exact App context.
        assert_eq!(app_control(&first,a_scope.clone(),&child_a,"app","start").await["reason"],"missing_app_variables");
        let app_context = json!({"spaceId":child_a,"ownerPath":"app"});
        let contextual = call(&first,a_scope.clone(),"get_app_variables",json!({"context":app_context})).await;
        call(&first,a_scope.clone(),"set_app_variable_binding",json!({"input":{
            "context":app_context,"referenceName":"APP_TEST_TOKEN",
            "source":{"owner":{"scope":"global"},"name":"APP_TEST_TOKEN"},
            "revision":contextual["bindingRevision"]
        }})).await;

        // Subscribe to only B as a negative recipient; the same owner name
        // in another Project must not receive A's change.
        direct.set_signal_interest(b_scope.clone(),Capability::AppProcess,true).await.unwrap();
        first.set_signal_interest(a_scope.clone(),Capability::AppProcess,true).await.unwrap();
        let args = object(json!({"spaceId":child_a,"ownerPath":"app","action":"start"}));
        let key = first.operation_key();
        let accepted = first.call_keyed(a_scope.clone(),"app_process_control_host",args.clone(),key).await.unwrap();
        assert_eq!(accepted["status"],"process","accepted launch: {accepted:?}");
        assert!(accepted.get("viewportUrl").is_none() && accepted.get("browserUrl").is_none());
        assert!(accepted.get("ownerDirectory").is_none());
        assert!(!accepted.to_string().contains(&format!("http://127.0.0.1:{port_a}")));
        // Same accepted key can be read back, not replayed from a lost reply.
        assert!(matches!(first.operation_outcome(a_scope.clone(),"app_process_control_host",key).await.unwrap(),
            svode_protocol::OperationOutcome::Completed{value} if value==accepted));
        assert_eq!(first.call_keyed(a_scope.clone(),"app_process_control_host",args,key).await.unwrap(),accepted);
        let ready = app_phase(&first,a_scope.clone(),&child_a,"app","ready").await;
        assert_eq!(ready["managed"],true);
        assert!(ready["logs"]["stdout"].as_str().unwrap().contains("fixture-setup"));
        assert!(!ready.to_string().contains("fixture-secret-a"));
        assert_eq!(fs::read_to_string(owner_a.join("environment.ok")).unwrap(),"host-value-a");
        let first_pid = app_pid(&owner_a);
        assert_eq!(app_lines(&owner_a.join("starts.log")),1);
        assert_eq!(app_lines(&owner_a.join("setups.log")),1);
        timeout(Duration::from_secs(5),async {
            loop {
                if let SignalNotification::Changed{address,name,evidence} = first.next_signal().await.unwrap()
                    && name=="app-process:changed"
                {
                    assert_eq!(address,a_scope);
                    assert_eq!(evidence,json!({"ownerPath":"notes/app"}));
                    break;
                }
            }
        }).await.expect("exact owner process invalidation");
        assert!(timeout(Duration::from_millis(150),direct.next_signal()).await.is_err());
        assert_eq!(app_status(&direct,a_scope.clone(),&child_a,"app").await["phase"],"ready");

        app_control(&first,b_scope.clone(),&child_b,"app","start").await;
        app_phase(&first,b_scope.clone(),&child_b,"app","ready").await;
        let b_pid = app_pid(&owner_b);
        assert_ne!(b_pid,first_pid);
        let status: LifecycleStatus = serde_json::from_value(call(&first,RequestAddress::Host,STATUS_OPERATION,json!({})).await).unwrap();
        assert_eq!(status.work.len(),2,"one retained work lease per process owner");
        assert!(status.work.iter().any(|item| matches!(&item.work, Work::Operation{operation,address}
            if operation=="app_process: notes/app" && address==&space_scope(&a_address,Some(child_a.clone())))));

        first.disconnect();
        direct.disconnect();
        drop((first,direct));
        assert!(timeout(Duration::from_secs(4),first_bridge.wait()).await.unwrap().unwrap().success());
        tokio::time::sleep(Duration::from_millis(3400)).await;
        assert!(server.try_wait().unwrap().is_none(),"App work retains the on-demand host");
        continued_app_heartbeat(&owner_a).await;
        continued_app_heartbeat(&owner_b).await;

        let (returned, mut returned_bridge) = open_owner_bridge(&installation,&device,Some(&machine),SUPPORTED_GENERATIONS).await;
        let returned=returned.unwrap();
        assert_eq!(returned.hello().instance_id,instance);
        // A new transport for the same device can recover the original effect
        // key, without repeating the start after a missing reply.
        assert!(matches!(returned.operation_outcome(a_scope.clone(),"app_process_control_host",key).await.unwrap(),
            svode_protocol::OperationOutcome::Completed{value} if value==accepted));
        assert_eq!(app_status(&returned,a_scope.clone(),&child_a,"app").await["phase"],"ready");
        assert_eq!(app_pid(&owner_a),first_pid);
        assert_eq!(app_lines(&owner_a.join("starts.log")),1);
        assert_eq!(app_pid(&owner_b),b_pid);
        assert_eq!(app_control(&returned,a_scope.clone(),&child_a,"app","start").await["phase"],"ready");
        assert_eq!(app_lines(&owner_a.join("starts.log")),1);

        app_control(&returned,a_scope.clone(),&child_a,"app","restart").await;
        app_phase(&returned,a_scope.clone(),&child_a,"app","ready").await;
        assert_ne!(app_pid(&owner_a),first_pid);
        assert_eq!(app_lines(&owner_a.join("starts.log")),2);
        assert_eq!(app_lines(&owner_a.join("setups.log")),1);
        app_control(&returned,a_scope.clone(),&child_a,"app","rerun_setup").await;
        app_phase(&returned,a_scope.clone(),&child_a,"app","ready").await;
        assert_eq!(app_lines(&owner_a.join("starts.log")),3);
        assert_eq!(app_lines(&owner_a.join("setups.log")),2);
        // Variable changes affect only a newly accepted launch, on the
        // host, not the already running process or the client.
        let catalog = call(&returned,RequestAddress::Host,"get_app_variables",json!({})).await;
        call(&returned,RequestAddress::Host,"upsert_app_variable",json!({"input":{
            "source":{"owner":{"scope":"global"},"name":"APP_TEST_TOKEN"},
            "mode":"local","kind":"secret","operation":"edit",
            "value":"fixture-secret-b","revision":catalog["owners"][0]["revision"]
        }})).await;
        assert_eq!(app_lines(&owner_a.join("starts.log")),3);
        assert_eq!(fs::read_to_string(owner_a.join("environment.ok")).unwrap(),"host-value-a");
        app_control(&returned,a_scope.clone(),&child_a,"app","restart").await;
        let status=app_phase(&returned,a_scope.clone(),&child_a,"app","ready").await;
        assert!(!status.to_string().contains("fixture-secret-b"));
        assert_eq!(fs::read_to_string(owner_a.join("environment.ok")).unwrap(),"host-value-b");
        assert_eq!(app_lines(&owner_a.join("setups.log")),3);

        // A corrupted isolated secret store produces a typed unreadable
        // blocker, not leaked values or a stale process. Restore it and
        // the same explicit control recovers.
        let secret_file = installation.config().join("secrets.json");
        let original_secrets = fs::read(&secret_file).unwrap();
        fs::write(&secret_file,"{invalid").unwrap();
        let blocked = app_control(&returned,a_scope.clone(),&child_a,"app","restart").await;
        assert_eq!(blocked["status"],"blocked");
        assert_eq!(blocked["reason"],"unreadable_app_variables");
        assert!(blocked.get("missingVariables").is_none());
        assert!(blocked.get("variablesProblem").is_some());
        assert!(blocked["variablesProblem"]["file"].is_null());
        assert!(!blocked.to_string().contains(installation.config().to_str().unwrap()));
        assert!(!blocked.to_string().contains("fixture-secret-b"));
        no_app_heartbeat(&owner_a).await;
        fs::write(&secret_file,original_secrets).unwrap();
        app_control(&returned,a_scope.clone(),&child_a,"app","start").await;
        app_phase(&returned,a_scope.clone(),&child_a,"app","ready").await;

        assert_eq!(app_control(&returned,a_scope.clone(),&child_a,"app","stop").await["phase"],"stopped");
        no_app_heartbeat(&owner_a).await;
        continued_app_heartbeat(&owner_b).await;

        // A true external service is not adopted into the process owner.
        let mut external = AsyncCommand::new(std::env::current_exe().unwrap())
            .args(["--exact","process_app_fixture_worker","--nocapture"])
            .env("SVODE_PROCESS_APP_FIXTURE","run")
            .env("FIXTURE_PORT",port_external.to_string()).env("FIXTURE_TOKEN","literal-b")
            .current_dir(&external_owner).kill_on_drop(true).stdout(Stdio::null()).spawn().unwrap();
        wait_for_file(&external_owner.join("starts.log")).await;
        app_control(&returned,b_scope.clone(),&child_b,"external","start").await;
        assert_eq!(app_phase(&returned,b_scope.clone(),&child_b,"external","external").await["managed"],false);
        assert_eq!(app_control(&returned,b_scope.clone(),&child_b,"external","stop").await["phase"],"external");
        continued_app_heartbeat(&external_owner).await;
        assert!(external.try_wait().unwrap().is_none());

        let removal = returned.call(RequestAddress::Host,"delete_project",object(json!({
            "id":b_address.project_id,"hostAddress":b_address,"deleteFiles":false
        }))).await;
        assert!(matches!(removal,Err(ChannelError::Operation(RuntimeError::Operation{code,..})) if code=="project_live_work"));
        let stop: StopOutcome = serde_json::from_value(call(&returned,RequestAddress::Host,STOP_OPERATION,json!({})).await).unwrap();
        let StopOutcome::NeedsConfirmation{status}=stop else {panic!("expected retained App in Stop inventory")};
        assert_eq!(status.work.len(),1);
        assert!(matches!(&status.work[0].work, Work::Operation{operation,address}
            if operation=="app_process: notes/app" && address==&space_scope(&b_address,Some(child_b.clone()))));
        assert_eq!(call(&returned,RequestAddress::Host,STOP_OPERATION,json!({"confirmation":status.confirmation})).await["outcome"],"stopping");
        assert!(timeout(Duration::from_secs(8),server.wait()).await.unwrap().unwrap().success());
        assert!(returned_bridge.wait().await.unwrap().success());
        no_app_heartbeat(&owner_b).await;
        assert!(std::net::TcpStream::connect(("127.0.0.1",port_b)).is_err());
        continued_app_heartbeat(&external_owner).await;
        external.kill().await.unwrap();
    }).await.expect("App process host lifecycle integration");
}

#[tokio::test(flavor = "multi_thread")]
async fn incompatible_next_author_is_refused_before_a_managed_prompt() {
    use svode_core::git::policy::{GitUserPolicy, write_user_policy};
    use svode_core::runtime::identity::ProfileMutation;

    timeout(Duration::from_secs(50), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("authority");
        make_project(&project, "Authority", None);
        let git = |args: &[&str]| {
            let output = Command::new("git").arg("-C").arg(&project).args(args).output().unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["config", "user.name", "Fixture host"]);
        git(&["config", "user.email", "host@example.test"]);
        svode_core::git::ops::ensure_svode_gitignore(&project).unwrap();
        write_user_policy(&project, &GitUserPolicy {
            auto_commit_content: true,
            auto_commit_system: true,
            auto_commit_structural: true,
            auto_sync: false,
        }).unwrap();
        git(&["add", "--all"]);
        git(&["commit", "-qm", "Base"]);
        assert_eq!(git(&["ls-files", "--", ".svode/local.json"]), "");
        let release = fixture.path().join("finish-authority-turn");
        let agent = acp::install(&installation.data, installation.config(), fixture.path(), &release);
        let runtime = RuntimeHost::open(installation.config()).unwrap();
        let registered = register(&installation, &project, "authority", &runtime);
        let mut process = installation.command(&[&project]).stdout(Stdio::null()).spawn().unwrap();
        let local = connect(&installation, &mut process).await;
        let machine = local.hello().machine.clone();
        let devices = ["First", "Second"].map(|name| DeviceIdentity {
            id: RuntimeHost::open(tempfile::tempdir().unwrap().path()).unwrap().identity().owner().device_id,
            name: name.into(),
        });
        let (first, _first_bridge) = open_owner_bridge(&installation, &devices[0], Some(&machine), SUPPORTED_GENERATIONS).await;
        let first = first.unwrap();
        let old = ParticipantProfile { name: "Old author".into(), email: "old@example.test".into() };
        first.confirm_owner_profile(&old).await.unwrap();
        let git_config = fs::read(project.join(".git/config")).unwrap();
        let local_policy = fs::read(project.join(".svode/local.json")).unwrap();
        let target = space_scope(&registered, None);
        let start = |text| object(json!({
            "agent": agent, "settings": [], "prompt": [{"type": "text", "text": text}],
        }));
        let accepted = first.call_keyed(target.clone(), "agent_runtime_start_session", start("Original prompt"), first.operation_key()).await.unwrap();
        assert_eq!(accepted["outcome"], "started");
        wait_for_file(&release.with_extension("entered")).await;
        fs::write(project.join("original.md"), "Original turn work").unwrap();
        drop(first);
        let (second, _second_bridge) = open_owner_bridge(&installation, &devices[1], Some(&machine), SUPPORTED_GENERATIONS).await;
        let second = second.unwrap();
        assert_eq!(second.hello().instance_id, local.hello().instance_id);
        let snapshot = second.read_owner_profile().await.unwrap();
        let updated = ParticipantProfile { name: "Updated author".into(), email: "updated@example.test".into() };
        assert!(matches!(second.update_owner_profile(snapshot.revision, &updated).await.unwrap(), ProfileMutation::Saved { .. }));
        for client in [&second, &local] {
            let rejected = client.call_keyed(
                target.clone(), "agent_runtime_start_session", start("Must not reach the provider"), client.operation_key(),
            ).await;
            assert!(matches!(&rejected, Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "git_version_author_conflict"), "{rejected:?}");
        }
        assert_eq!(fs::read_to_string(release.with_extension("entered")).unwrap(), "Original prompt");
        let catalog = call(&second, project_scope(&registered), "agent_sessions_list", json!({})).await;
        assert_eq!(catalog["sessions"].as_array().unwrap().len(), 1);
        fs::write(&release, []).unwrap();
        timeout(Duration::from_secs(8), async {
            loop {
                if git(&["log", "-1", "--format=%an|%ae|%cn|%ce"]) == "Old author|old@example.test|Svode|runtime@svode.invalid" { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.expect("original work keeps its admitted author");
        fs::remove_file(&release).unwrap();
        fs::remove_file(release.with_extension("entered")).unwrap();
        second.call_keyed(project_scope(&registered), "agent_runtime_prompt", object(json!({
            "session": accepted["session"], "prompt": [{"type": "text", "text": "Explicit retry"}],
        })), second.operation_key()).await.unwrap();
        wait_for_file(&release.with_extension("entered")).await;
        assert_eq!(fs::read_to_string(release.with_extension("entered")).unwrap(), "Explicit retry");
        fs::write(project.join("updated.md"), "Explicit retry work").unwrap();
        fs::write(&release, []).unwrap();
        timeout(Duration::from_secs(8), async {
            loop {
                if git(&["log", "-1", "--format=%an|%ae|%cn|%ce"]) == "Updated author|updated@example.test|Svode|runtime@svode.invalid" { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.expect("explicit retry uses the new snapshot");
        assert_eq!(git(&["status", "--porcelain"]), "");
        assert_eq!(git(&["diff", "--cached", "--name-only"]), "");
        assert_eq!(git(&["ls-files", "--", ".svode/local.json"]), "");
        assert_eq!(fs::read(project.join(".git/config")).unwrap(), git_config);
        assert_eq!(fs::read(project.join(".svode/local.json")).unwrap(), local_policy);
        assert_eq!(git(&["show", "--format=", "--name-only", "HEAD"]), "updated.md");
        process.kill().await.unwrap();
    }).await.expect("authority process fixture");
}

async fn read_content_bytes(
    client: &ChannelClient,
    scope: RequestAddress,
    token: &str,
) -> Result<Vec<u8>, ChannelError> {
    let mut stream = client
        .open_bytes(scope, Capability::ContentSource, token.into())
        .await?;
    let mut bytes = vec![];
    while let Some(chunk) = stream.read().await? {
        bytes.extend(chunk)
    }
    Ok(bytes)
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_content_is_exact_scoped_streamed_and_revocable() {
    timeout(Duration::from_secs(40),async {
        let installation=Installation::isolated();
        let fixture=tempfile::tempdir().unwrap();
        let project=fixture.path().join("project");
        let other=fixture.path().join("other");
        let child=make_project(&project,"Source",Some("notes")).unwrap();make_project(&other,"Other",None);
        let notes=project.join("notes");
        let mut pdf=b"%PDF synthetic bytes".to_vec();pdf.resize(3*1024*1024,42);fs::write(notes.join("document.pdf"),&pdf).unwrap();
        let mut image=b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();image.extend_from_slice(&64u32.to_be_bytes());image.extend_from_slice(&48u32.to_be_bytes());image.extend_from_slice(&[8,6,0,0,0]);
        fs::create_dir_all(project.join(".assets")).unwrap();fs::write(project.join(".assets/cover.png"),&image).unwrap();fs::write(notes.join("photo.png"),&image).unwrap();fs::write(notes.join("Page.md"),"Page").unwrap();
        fs::write(notes.join("missing.pdf"),"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 42\n").unwrap();fs::write(notes.join("bad.png"),b"not an image").unwrap();
        let host=RuntimeHost::open(installation.config()).unwrap();let a=register(&installation,&project,"source",&host);let b=register(&installation,&other,"other",&host);let scope=project_scope(&a);
        let mut server=installation.command(&[&project,&other]).stdout(Stdio::null()).spawn().unwrap();let first=connect(&installation,&mut server).await;let second=connect(&installation,&mut server).await;
        assert!(first.hello().capabilities.contains(&Capability::ContentSource));
        let request=json!({"kind":"document","spaceId":child,"targetPath":"document.pdf"});
        let created=call(&first,scope.clone(),"content_source_issue",request.clone()).await;
        assert_eq!(created["sizeBytes"],pdf.len());assert!(!created.to_string().contains(fixture.path().to_str().unwrap()));
        let token=created["capabilityToken"].as_str().unwrap();assert_eq!(read_content_bytes(&first,scope.clone(),token).await.unwrap(),pdf);
        assert!(second.open_bytes(scope.clone(),Capability::ContentSource,token.into()).await.is_err());
        assert!(first.open_bytes(project_scope(&b),Capability::ContentSource,token.into()).await.is_err());
        let image_source=call(&first,scope.clone(),"content_source_issue",json!({"kind":"image","spaceId":child,"targetPath":"photo.png"})).await;
        assert_eq!(image_source["mimeType"],"image/png");assert_eq!(read_content_bytes(&first,scope.clone(),image_source["capabilityToken"].as_str().unwrap()).await.unwrap(),image);
        let legacy=call(&first,scope.clone(),"content_source_issue",json!({"kind":"asset","spaceId":child,"documentPath":"Page.md","targetPath":"../.assets/cover.png"})).await;
        assert_eq!(read_content_bytes(&first,scope.clone(),legacy["capabilityToken"].as_str().unwrap()).await.unwrap(),image);
        assert_eq!(legacy["sourceSpaceRelative"],".");assert_eq!(legacy["sourcePath"],".assets/cover.png");
        for input in [json!({"kind":"document","spaceId":child,"targetPath":"missing.pdf"}),json!({"kind":"image","spaceId":child,"targetPath":"bad.png"}),json!({"kind":"document","targetPath":"notes/document.pdf"}),json!({"kind":"asset","spaceId":child,"targetPath":"../../other/path.png"})]{assert!(first.call(scope.clone(),"content_source_issue",object(input)).await.is_err());}
        let stalled=call(&first,scope.clone(),"content_source_issue",request.clone()).await;
        let stalled_token=stalled["capabilityToken"].as_str().unwrap();
        let mut stalled_stream=first.open_bytes(scope.clone(),Capability::ContentSource,stalled_token.into()).await.unwrap();
        call(&first,scope.clone(),"content_source_revoke",json!({"capabilityToken":stalled_token})).await;
        timeout(Duration::from_secs(2),async {
            loop { match stalled_stream.read().await {Err(_)=>break,Ok(Some(_))=>{},Ok(None)=>panic!("revoked stalled stream completed")} }
        }).await.expect("revoked stalled stream released without waiting for further credit");
        let mut stream=first.open_bytes(scope.clone(),Capability::ContentSource,token.into()).await.unwrap();assert!(stream.read().await.unwrap().is_some());
        call(&first,scope.clone(),"content_source_revoke",json!({"capabilityToken":token})).await;
        loop{match stream.read().await{Err(_)=>break,Ok(Some(_))=>{},Ok(None)=>panic!("revoked stream completed")}}
        assert!(first.open_bytes(scope.clone(),Capability::ContentSource,token.into()).await.is_err());
        let changed=call(&first,scope.clone(),"content_source_issue",request.clone()).await;fs::write(notes.join("document.pdf"),b"%PDF new generation").unwrap();let token=changed["capabilityToken"].as_str().unwrap();assert!(first.call(scope.clone(),"content_source_validate",object(json!({"capabilityToken":token}))).await.is_err());assert!(first.open_bytes(scope.clone(),Capability::ContentSource,token.into()).await.is_err());
        let replacement=call(&first,scope.clone(),"content_source_issue",request).await;first.disconnect();drop(first);let reconnected=connect(&installation,&mut server).await;assert!(reconnected.open_bytes(scope,Capability::ContentSource,replacement["capabilityToken"].as_str().unwrap().into()).await.is_err());
        server.kill().await.unwrap();
    }).await.expect("bounded source integration");
}

#[tokio::test(flavor = "multi_thread")]
async fn standalone_skill_source_requires_issued_scope_and_live_registration() {
    timeout(Duration::from_secs(30), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        let child_id = make_project(&project, "Skill source", Some("notes")).unwrap();
        let skill = project.join(".agents/skills/demo");
        fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"), "---\nname: demo\ndescription: Host skill fixture\n---\nHost skill\n").unwrap();
        let file = skill.join("guide.pdf");
        let bytes = b"%PDF unchanged inherited Skill";
        fs::write(&file, bytes).unwrap();
        let release = fixture.path().join("release-turn");
        acp::install(&installation.data, installation.config(), fixture.path(), &release);
        let host = RuntimeHost::open(installation.config()).unwrap();
        let address = register(&installation, &project, "primary", &host);
        let mut runtime = installation.command(&[&project]).stdout(Stdio::null()).spawn().unwrap();
        let first = connect(&installation, &mut runtime).await;
        let second = connect(&installation, &mut runtime).await;
        let root = space_scope(&address, None);
        let child = space_scope(&address, Some(child_id.clone()));
        let target = project_scope(&address);
        let root_context = call(&first, root, "agent_context_get_items", json!({})).await;
        let skill_handle = |context:&Value| context["items"].as_array().unwrap().iter()
            .find(|item|item["kind"]=="skill" && item["name"]=="demo").expect("inherited project Skill")["id"].clone();
        let root_handle = skill_handle(&root_context);
        let root_request = json!({"kind":"skill_document","spaceId":null,"itemId":root_handle,"targetPath":"guide.pdf"});
        assert!(second.call(target.clone(),"content_source_issue",object(root_request.clone())).await.is_err());
        assert!(first.call(target.clone(),"content_source_issue",object(json!({"kind":"skill_document","spaceId":child_id,"itemId":root_handle,"targetPath":"guide.pdf"}))).await.is_err());
        let root_source = call(&first,target.clone(),"content_source_issue",root_request).await;
        let root_token = root_source["capabilityToken"].as_str().unwrap();
        assert_eq!(read_content_bytes(&first,target.clone(),root_token).await.unwrap(),bytes);
        let child_context = call(&first,child,"agent_context_get_items",json!({})).await;
        let child_handle = skill_handle(&child_context);
        let child_source = call(&first,target.clone(),"content_source_issue",json!({"kind":"skill_document","spaceId":child_id,"itemId":child_handle,"targetPath":"guide.pdf"})).await;
        let child_token = child_source["capabilityToken"].as_str().unwrap();
        assert_eq!(read_content_bytes(&first,target.clone(),child_token).await.unwrap(),bytes);
        // Remove registration only through the host topology owner: the
        // inherited Skill, child folder, and file generation stay untouched.
        call(&first, target.clone(), "delete_space", json!({"spaceId":child_id,"deleteFiles":false})).await;
        assert!(project.join("notes").exists());
        assert_eq!(fs::read(&file).unwrap(),bytes);
        assert!(first.call(target.clone(),"content_source_validate",object(json!({"capabilityToken":child_token}))).await.is_err());
        assert!(first.open_bytes(target.clone(),Capability::ContentSource,child_token.into()).await.is_err());
        assert_eq!(read_content_bytes(&first,target.clone(),root_token).await.unwrap(),bytes);
        assert!(first.open_bytes(target,Capability::ContentSource,child_token.into()).await.is_err());
        runtime.kill().await.unwrap();
    }).await.expect("bounded Skill source integration");
}

#[tokio::test(flavor = "multi_thread")]
async fn git_channel_keeps_merge_author_and_scoped_root_child_state() {
    use svode_core::git::policy::{GitUserPolicy, write_user_policy};
    use svode_core::runtime::identity::ProfileMutation;

    timeout(Duration::from_secs(60), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("project");
        make_project(&root, "Project", None);
        let git = |repo: &Path, args: &[&str]| {
            let output = Command::new("git").arg("-C").arg(repo).args(args).output().unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let configure = |repo: &Path, name: &str, email: &str| {
            git(repo, &["config", "--local", "user.name", name]);
            git(repo, &["config", "--local", "user.email", email]);
            git(repo, &["config", "--local", "commit.gpgsign", "false"]);
        };
        configure(&root, "Host", "host@example.test");
        svode_core::git::ops::ensure_svode_gitignore(&root).unwrap();
        write_user_policy(&root, &GitUserPolicy::default()).unwrap();
        fs::write(root.join("Page.md"), "Base text\n").unwrap();
        git(&root, &["add", "--all"]);
        git(&root, &["commit", "-qm", "Base"]);
        let child_source = fixture.path().join("child-source");
        make_project(&child_source, "Child", None);
        configure(&child_source, "Child seed", "seed@example.test");
        svode_core::git::ops::ensure_svode_gitignore(&child_source).unwrap();
        git(&child_source, &["add", "--all"]);
        git(&child_source, &["commit", "-qm", "Child seed"]);
        git(&root, &["-c","protocol.file.allow=always","submodule","add",child_source.to_str().unwrap(),"child"]);
        let child = root.join("child");
        configure(&child, "Child host", "child-host@example.test");
        write_user_policy(&child, &GitUserPolicy::default()).unwrap();
        let child_id = scaffold::connect_child(&root, "child", "Child", "", None).unwrap().id;
        git(&root, &["add", "--all"]);
        git(&root, &["commit", "-qm", "Register child"]);
        let bare = fixture.path().join("origin.git");
        fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare", "-q"]);
        git(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&root, &["push", "-u", "origin", "HEAD"]);
        let branch = git(&root, &["branch", "--show-current"]);
        let peer = fixture.path().join("peer");
        fs::create_dir(&peer).unwrap();
        git(&peer, &["clone", "-q", "-b", &branch, bare.to_str().unwrap(), "."]);
        configure(&peer, "Incoming", "incoming@example.test");
        fs::write(root.join("Page.md"), "Host side\n").unwrap();
        git(&root, &["add", "Page.md"]);
        git(&root, &["commit", "-qm", "Host side"]);
        fs::write(peer.join("Page.md"), "Incoming side\n").unwrap();
        git(&peer, &["add", "Page.md"]);
        git(&peer, &["commit", "-qm", "Incoming side"]);
        git(&peer, &["push"]);
        let incoming = git(&peer, &["rev-parse", "HEAD"]);

        let runtime = RuntimeHost::open(installation.config()).unwrap();
        let registered = register(&installation, &root, "git-authority", &runtime);
        let root_scope = space_scope(&registered, None);
        let child_scope = space_scope(&registered, Some(child_id));
        let project_scope = project_scope(&registered);
        let mut process = installation.command(&[&root]).stdout(Stdio::null()).spawn().unwrap();
        let local = connect(&installation, &mut process).await;
        let machine = local.hello().machine.clone();
        let devices = ["First", "Second"].map(|name| DeviceIdentity {
            id: RuntimeHost::open(tempfile::tempdir().unwrap().path()).unwrap().identity().owner().device_id,
            name: name.into(),
        });
        let (first, mut first_bridge) = open_owner_bridge(&installation, &devices[0], Some(&machine), SUPPORTED_GENERATIONS).await;
        let first = first.unwrap();
        first.confirm_owner_profile(&ParticipantProfile { name: "Old profile".into(), email: "old@example.test".into() }).await.unwrap();
        assert!(first.hello().capabilities.contains(&Capability::Git));
        // The normal UI verifies repository access before a managed
        // conflict resolution or source write. Exercise the real owner, not
        // a hidden probe or a pre-populated access-store fixture.
        for target in [root_scope.clone(), child_scope.clone()] {
            let access = call(&first, target, "repository_access_activate", json!({})).await;
            assert!(matches!(access["status"].as_str(), Some("writable" | "local")), "{access:?}");
        }
        assert_eq!(call(&first, root_scope.clone(), "git_status", json!({})).await["repository"], "./");
        assert_eq!(call(&first, child_scope.clone(), "git_status", json!({})).await["repository"], "./child");
        assert!(matches!(first.call(root_scope.clone(), "git_status", object(json!({"spacePath": child}))).await,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))));
        let transfer = first.follow(project_scope.clone(), Capability::Git, "git-transfers".into(), None).await.unwrap();
        let mut transfer = transfer;
        assert!(matches!(transfer.next().await.unwrap(), Some(PositionedItem::Snapshot { value, .. }) if value["type"] == "snapshot"));
        drop(transfer);

        let host_config = fs::read(root.join(".git/config")).unwrap();
        let local_policy = fs::read(root.join(".svode/local.json")).unwrap();
        let child_config_path = git(&child, &["rev-parse", "--path-format=absolute", "--git-path", "config"]);
        let child_config = fs::read(&child_config_path).unwrap();
        let conflict = call(&first, root_scope.clone(), "git_sync", json!({"background":false})).await;
        assert_eq!(conflict["type"], "conflict", "{conflict:?}");
        assert!(root.join(".git/MERGE_HEAD").exists());
        assert!(!call(&first, root_scope.clone(), "git_conflict_kinds", json!({})).await.as_array().unwrap().is_empty());
        drop(first);
        let _ = first_bridge.kill().await;
        let (second, _second_bridge) = open_owner_bridge(&installation, &devices[1], Some(&machine), SUPPORTED_GENERATIONS).await;
        let second = second.unwrap();
        assert_eq!(second.hello().instance_id, local.hello().instance_id);
        let profile = second.read_owner_profile().await.unwrap();
        assert!(matches!(second.update_owner_profile(profile.revision, &ParticipantProfile {
            name: "New profile".into(), email: "new@example.test".into()
        }).await.unwrap(), ProfileMutation::Saved { .. }));
        assert_eq!(call(&second, root_scope.clone(), "git_sync_preflight", json!({})).await["type"], "conflict");
        second.set_signal_interest(project_scope.clone(), Capability::Git, true).await.unwrap();
        fs::write(root.join("Page.md"), "Reviewed merge\n").unwrap();
        let report = call(&second, root_scope.clone(), "git_resolve_continue", json!({"paths":["Page.md"]})).await;
        assert_eq!(report["type"], "success", "{report:?}");
        assert_eq!(git(&root, &["show", "-s", "--format=%an|%ae|%cn|%ce", "HEAD"]), "Old profile|old@example.test|Svode|runtime@svode.invalid");
        assert_eq!(git(&root, &["show", "-s", "--format=%ae|%ce", &incoming]), "incoming@example.test|incoming@example.test");
        timeout(Duration::from_secs(5), async {
            loop {
                if let SignalNotification::Changed { name, evidence, .. } = second.next_signal().await.unwrap() {
                    if name == "space:synced" {
                        assert_eq!(evidence["projectPath"], "./");
                        break;
                    }
                }
            }
        }).await.expect("real synced signal");
        assert_eq!(fs::read(root.join(".git/config")).unwrap(), host_config);
        assert_eq!(fs::read(root.join(".svode/local.json")).unwrap(), local_policy);

        // Fail a real background Git push with a synthetic authentication
        // challenge (local bare remote; no provider or credentials).
        let hook = root.join(".git/hooks/pre-push");
        svode_testkit::write_executable(&hook, "#!/bin/sh
cat >/dev/null
echo 'fatal: Authentication failed for https://fixture.invalid/repo' >&2
exit 1
").unwrap();
        write_user_policy(&root, &GitUserPolicy { auto_sync: true, ..Default::default() }).unwrap();
        fs::write(root.join("Outgoing.md"), "Land before sending
").unwrap();
        git(&root, &["add", "Outgoing.md"]);
        git(&root, &["commit", "-qm", "Outgoing"]);
        let outgoing = git(&root, &["rev-parse", "HEAD"]);
        let stopped = call(&second, root_scope.clone(), "git_sync", json!({"background":true})).await;
        assert_eq!(stopped["type"], "authRequired", "{stopped:?}");
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), outgoing);
        assert_ne!(git(&bare, &["rev-parse", &branch]), outgoing);
        timeout(Duration::from_secs(5), async {
            loop {
                if let SignalNotification::Changed { name, evidence, .. } = second.next_signal().await.unwrap() {
                    if name == "git:sync-state" && evidence["active"] == false
                        && evidence["background"] == true && evidence["report"]["type"] == "authRequired"
                    {
                        assert_eq!(evidence["repository"], "./");
                        break;
                    }
                }
            }
        }).await.expect("background auth-required signal");
        fs::remove_file(hook).unwrap();
        write_user_policy(&root, &GitUserPolicy::default()).unwrap();
        let recovered = call(&second, root_scope.clone(), "git_sync",json!({"background":false})).await;
        assert_eq!(recovered["type"], "success", "{recovered:?}");
        assert_eq!(git(&bare, &["rev-parse", &branch]), outgoing);
        assert_eq!(fs::read(root.join(".git/config")).unwrap(), host_config);
        assert_eq!(fs::read(root.join(".svode/local.json")).unwrap(), local_policy);

        // A remote profile may not use the local Git identity editor or the
        // credential writer; contributor review is portable mailmap work.
        for (operation, target, args) in [
            ("set_repo_identity", root_scope.clone(), json!({"name":"Forbidden","email":"forbidden@example.test"})),
            ("git_save_http_credentials", RequestAddress::Host, json!({"remoteUrl":"https://invalid.test/repo","username":"fixture","password":"synthetic"}))
        ] {
            assert!(matches!(second.call(target, operation, object(args)).await,
                Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))));
        }
        let preview = call(&second, root_scope.clone(), "actors_preview_mutation", json!({"action":{
            "kind":"edit","sourceCanonicalEmail":"host@example.test","displayName":"Contributor","canonicalEmail":"contributor@example.test"
        }})).await;
        assert_eq!(preview["status"], "ready", "{preview:?}");
        assert_eq!(preview["review"]["affectsCurrentIdentity"], false);
        let result = call(&second, root_scope.clone(), "actors_apply_mutation", json!({"review":preview["review"]})).await;
        assert_eq!(result["status"], "applied", "{result:?}");
        assert_eq!(result["currentIdentityUpdated"], false);
        assert_eq!(fs::read(root.join(".git/config")).unwrap(), host_config);

        fs::write(child.join("New.md"), "New author work\n").unwrap();
        fs::write(root.join("Staged.md"), "Unrelated staged edit\n").unwrap();
        git(&root, &["add", "Staged.md"]);
        let saved = call(&second, child_scope.clone(), "git_commit_paths", json!({"filePaths":["New.md"]})).await;
        assert_eq!(saved["repository"], "./child");
        assert_eq!(saved["parent"]["repository"], "./");
        assert_eq!(git(&child, &["show", "-s", "--format=%ae|%ce", "HEAD"]), "new@example.test|runtime@svode.invalid");
        assert_eq!(git(&root, &["diff", "--cached", "--name-only"]), "Staged.md");
        assert_eq!(fs::read(child_config_path).unwrap(), child_config);
        assert_eq!(fs::read(root.join(".git/config")).unwrap(), host_config);
        process.kill().await.unwrap();
    }).await.expect("Git root/child remote process fixture");
}

#[tokio::test(flavor = "multi_thread")]
async fn managed_import_upload_is_scoped_staged_cancellable_and_keyed() {
    use svode_protocol::OperationOutcome;
    use tokio::io::AsyncWriteExt;
    timeout(Duration::from_secs(65),async {
        let home=Installation::isolated();
        let fixture=tempfile::tempdir().unwrap();
        let project=fixture.path().join("project");
        let other=fixture.path().join("other");
        let child=make_project(&project,"Import fixture",Some("notes")).unwrap();
        make_project(&other,"Other",None);
        let notes=project.join("notes");
        let leaf=notes.join("Leaf.md");
        let original="---\ntitle: Leaf\n---\nOriginal text\n";
        fs::write(&leaf,original).unwrap();
        let config_path=project.join(".svode/config.json");
        let mut config:Value=serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
        config["assets"]=json!({"strategy":"in-git"});
        fs::write(&config_path,serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        let git=|args:&[&str]| {
            let result=Command::new("git").arg("-C").arg(&project).args(args).output().unwrap();
            assert!(result.status.success(),"{args:?}: {result:?}");
        };
        git(&["config","user.name","Import fixture"]);
        git(&["config","user.email","import@example.test"]);
        git(&["add","."]);git(&["commit","-qm","baseline"]);
        let staged=fixture.path().join("private-staging");
        fs::create_dir_all(&staged).unwrap();
        let host=RuntimeHost::open(home.config()).unwrap();
        let address=register(&home,&project,"import",&host);
        let denied=register(&home,&other,"other",&host);
        let target=project_scope(&address);
        let mut server=home.command(&[&project,&other]).env("TMPDIR",&staged).stdout(Stdio::null()).spawn().unwrap();
        let first=connect(&home,&mut server).await;
        let second=connect(&home,&mut server).await;
        assert!(first.hello().capabilities.contains(&Capability::AttachmentImport));
        let prepare=|name:&str,len:u64,path:&str|json!({"spaceId":child,"contentPath":path,"fileName":name,"sizeBytes":len});
        let publish=|token:&str,path:&str|object(json!({"spaceId":child,"contentPath":path,"uploadToken":token}));
        let staged_dirs=||fs::read_dir(&staged).unwrap().filter_map(Result::ok).filter(|e|e.file_name().to_string_lossy().starts_with("svode-managed-import-")).count();
        // A token belongs to a single authenticated connection and exact Project.
        let cancelled=call(&first,target.clone(),"attachments_import_prepare",prepare("guide.pdf",1024*1024,"Leaf.md")).await;
        let token=cancelled["uploadToken"].as_str().unwrap();
        assert!(second.upload_bytes(target.clone(),Capability::AttachmentImport,token.into(),std::io::Cursor::new(vec![0;4]),4,std::future::pending()).await.is_err());
        assert!(first.upload_bytes(project_scope(&denied),Capability::AttachmentImport,token.into(),std::io::Cursor::new(vec![0;4]),4,std::future::pending()).await.is_err());
        let (mut feed,reader)=tokio::io::duplex(4096);
        let (cancel,stop)=tokio::sync::oneshot::channel();
        let upload=first.upload_bytes(target.clone(),Capability::AttachmentImport,token.into(),reader,1024*1024,async{let _=stop.await;});
        let (result,())=tokio::join!(upload,async {
            feed.write_all(b"%PDF partial").await.unwrap();
            timeout(Duration::from_secs(4),async{while staged_dirs()==0 {tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
            cancel.send(()).unwrap();
        });
        assert!(result.is_err());
        assert!(first.call_keyed(target.clone(),"attachments_import_file",publish(token,"Leaf.md"),first.operation_key()).await.is_err());
        assert_eq!(fs::read_to_string(&leaf).unwrap(),original);
        assert!(!notes.join("Leaf").exists());
        timeout(Duration::from_secs(4),async{while staged_dirs()!=0 {tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
        // Complete bytes alone are not publication, and disconnect retires them.
        let disconnected=call(&first,target.clone(),"attachments_import_prepare",prepare("guide.pdf",4,"Leaf.md")).await;
        let token=disconnected["uploadToken"].as_str().unwrap();
        first.upload_bytes(target.clone(),Capability::AttachmentImport,token.into(),std::io::Cursor::new(b"%PDF"),4,std::future::pending()).await.unwrap();
        assert_eq!(fs::read_to_string(&leaf).unwrap(),original);
        first.disconnect();drop(first);
        timeout(Duration::from_secs(4),async{while staged_dirs()!=0 {tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
        assert!(second.call_keyed(target.clone(),"attachments_import_file",publish(token,"Leaf.md"),second.operation_key()).await.is_err());
        // A source larger than StreamedRequest's JSON limit uses the bounded
        // byte path and is still absent until its keyed owner transaction.
        let large=65*1024*1024u64;
        let ready=call(&second,target.clone(),"attachments_import_prepare",prepare("large.pdf",large,"Leaf.md")).await;
        let token=ready["uploadToken"].as_str().unwrap();
        second.upload_bytes(target.clone(),Capability::AttachmentImport,token.into(),tokio::io::repeat(42),large,std::future::pending()).await.unwrap();
        assert!(leaf.is_file());
        let key=second.operation_key();
        let params=publish(token,"Leaf.md");
        let result=second.call_keyed(target.clone(),"attachments_import_file",params.clone(),key).await.unwrap();
        assert_eq!(result["contentPath"],"Leaf/README.md");
        assert_eq!(result["attachmentPath"],"Leaf/large.pdf");
        assert_eq!(result["sizeBytes"],large);
        assert_eq!(fs::metadata(notes.join("Leaf/large.pdf")).unwrap().len(),large);
        assert_eq!(fs::read_to_string(notes.join("Leaf/README.md")).unwrap(),original);
        assert!(!leaf.exists());
        assert!(!result.to_string().contains(fixture.path().to_str().unwrap()));
        assert_eq!(second.call_keyed(target.clone(),"attachments_import_file",params,key).await.unwrap(),result);
        let reconnected=connect(&home,&mut server).await;
        assert!(matches!(reconnected.operation_outcome(target.clone(),"attachments_import_file",key).await.unwrap(),OperationOutcome::Completed{value} if value==result));
        let files=fs::read_dir(notes.join("Leaf")).unwrap().filter_map(Result::ok).filter(|e|e.path().extension().is_some_and(|ext|ext=="pdf")).count();
        assert_eq!(files,1);
        let small=b"%PDF synthetic small";
        let ready=call(&reconnected,target.clone(),"attachments_import_prepare",prepare("guide.pdf",small.len() as u64,"Leaf/README.md")).await;
        let token=ready["uploadToken"].as_str().unwrap();
        reconnected.upload_bytes(target.clone(),Capability::AttachmentImport,token.into(),std::io::Cursor::new(small),small.len() as u64,std::future::pending()).await.unwrap();
        let second_file=reconnected.call_keyed(target.clone(),"attachments_import_file",publish(token,"Leaf/README.md"),reconnected.operation_key()).await.unwrap();
        assert_eq!(second_file["markdownUrl"],"guide.pdf");
        let source=call(&reconnected,target.clone(),"content_source_issue",json!({"kind":"document","spaceId":child,"targetPath":second_file["attachmentPath"]})).await;
        assert_eq!(read_content_bytes(&reconnected,target,source["capabilityToken"].as_str().unwrap()).await.unwrap(),small);
        assert_eq!(staged_dirs(),0);
        server.kill().await.unwrap();
    }).await.expect("bounded managed import integration");
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_owner_import_retains_registered_git_author_and_one_outcome() {
    use svode_core::git::policy::{GitUserPolicy, write_user_policy};
    use svode_protocol::OperationOutcome;
    timeout(Duration::from_secs(35),async {
        let installation=Installation::isolated();
        let fixture=tempfile::tempdir().unwrap();
        let project=fixture.path().join("project");
        make_project(&project,"Owner import",None);
        let path=project.join(".svode/config.json");
        let mut config:Value=serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        config["assets"]=json!({"strategy":"in-git"});
        fs::write(&path,serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        fs::write(project.join("Plan.md"),"---\ntitle: Plan\n---\n").unwrap();
        let git=|args:&[&str]|{
            // Observing status must not acquire Git's optional index refresh lock
            // while the runtime is closing the accepted version.
            let output=Command::new("git").env("GIT_OPTIONAL_LOCKS","0").arg("-C").arg(&project).args(args).output().unwrap();
            assert!(output.status.success(),"{args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["config","user.name","Host fixture"]);git(&["config","user.email","host@example.test"]);
        svode_core::git::ops::ensure_svode_gitignore(&project).unwrap();
        write_user_policy(&project,&GitUserPolicy{auto_commit_content:true,auto_commit_system:true,auto_commit_structural:true,auto_sync:false}).unwrap();
        git(&["add","--all"]);git(&["commit","-qm","baseline"]);
        let git_config=fs::read(project.join(".git/config")).unwrap();
        let local:Value=serde_json::from_slice(&fs::read(project.join(".svode/local.json")).unwrap()).unwrap();
        let host=RuntimeHost::open(installation.config()).unwrap();
        let address=register(&installation,&project,"remote-import",&host);
        let scope=project_scope(&address);
        let mut server=installation.command(&[&project]).stdout(Stdio::null()).spawn().unwrap();
        let client=connect(&installation,&mut server).await;
        let machine=client.hello().machine.clone();
        let devices=["Import first","Import second"].map(|name| DeviceIdentity {
            id:RuntimeHost::open(tempfile::tempdir().unwrap().path()).unwrap().identity().owner().device_id,
            name:name.into(),
        });
        let (first,_bridge)=open_owner_bridge(&installation,&devices[0],Some(&machine),SUPPORTED_GENERATIONS).await;
        let first=first.unwrap();
        first.confirm_owner_profile(&ParticipantProfile{name:"Remote importer".into(),email:"remote-import@example.test".into()}).await.unwrap();
        let (second,_bridge)=open_owner_bridge(&installation,&devices[1],Some(&machine),SUPPORTED_GENERATIONS).await;
        let second=second.unwrap();
        let bytes=b"%PDF remote owner fixture";
        let prepared=call(&first,scope.clone(),"attachments_import_prepare",json!({"spaceId":null,"contentPath":"Plan.md","fileName":"guide.pdf","sizeBytes":bytes.len()})).await;
        let token=prepared["uploadToken"].as_str().unwrap();
        assert!(second.upload_bytes(scope.clone(),Capability::AttachmentImport,token.into(),std::io::Cursor::new(bytes),bytes.len() as u64,std::future::pending()).await.is_err());
        first.upload_bytes(scope.clone(),Capability::AttachmentImport,token.into(),std::io::Cursor::new(bytes),bytes.len() as u64,std::future::pending()).await.unwrap();
        let key=first.operation_key();
        let result=first.call_keyed(scope.clone(),"attachments_import_file",object(json!({"spaceId":null,"contentPath":"Plan.md","uploadToken":token})),key).await.unwrap();
        assert_eq!(result["contentPath"],"Plan/README.md");
        drop(first);
        assert!(matches!(second.operation_outcome(scope,"attachments_import_file",key).await.unwrap(),OperationOutcome::Completed{value} if value==result));
        if timeout(Duration::from_secs(12),async{
            loop {
                if git(&["status","--porcelain"]).is_empty() && git(&["log","-1","--format=%an|%ae|%cn|%ce"])=="Remote importer|remote-import@example.test|Svode|runtime@svode.invalid"{break;}
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.is_err() {
            panic!("accepted remote import enters its captured author group; status: {:?}; last author: {:?}",
                git(&["status","--porcelain"]),git(&["log","-1","--format=%an|%ae|%cn|%ce"]));
        }
        assert_eq!(fs::read(project.join("Plan/guide.pdf")).unwrap(),bytes);
        assert_eq!(fs::read(project.join(".git/config")).unwrap(),git_config);
        let after:Value=serde_json::from_slice(&fs::read(project.join(".svode/local.json")).unwrap()).unwrap();
        // Server startup may initialize its private Routines generation;
        // the caller's accepted import must never rewrite local Git policy.
        assert_eq!(after["git"],local["git"]);
        server.kill().await.unwrap();
    }).await.expect("bounded remote owner import author fixture");
}

#[tokio::test(flavor = "multi_thread")]
async fn managed_cover_import_handoff_reads_legacy_and_new_images_after_reopen() {
    use svode_core::git::policy::{GitUserPolicy, write_user_policy};
    use svode_protocol::OperationOutcome;
    timeout(Duration::from_secs(40), async {
        let home = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        let child = make_project(&project, "Cover fixture", Some("notes")).unwrap();
        let notes = project.join("notes");
        let independent = project.join("own");
        make_project(&independent, "Own repository", None);
        let own = scaffold::connect_child(&project, "own", "Own", "", None).unwrap().id;
        let bytes = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\x0d\x49\x44\x41\x54\x78\x9c\x63\xf8\xcf\xc0\xf0\x1f\x00\x05\x00\x01\xff\x89\x99\x3d\x1d\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";
        fs::create_dir_all(project.join(".assets")).unwrap();
        fs::write(project.join(".assets/old.png"), bytes).unwrap();
        for repository in [&project, &independent] {
            let config_path = repository.join(".svode/config.json");
            let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
            config["assets"] = json!({"strategy":"in-git"});
            fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
        }
        let original = |legacy:&str| format!("---\ntitle: Plan\ncover:\n  type: image\n  path: {legacy}\n  position: 67\n---\n\nRetain body\n");
        fs::write(project.join("Plan.md"), original(".assets/old.png")).unwrap();
        fs::write(notes.join("Plan.md"), original("../.assets/old.png")).unwrap();
        fs::create_dir_all(independent.join("Plan")).unwrap();
        fs::create_dir_all(independent.join(".assets")).unwrap();
        fs::write(independent.join(".assets/old.png"), bytes).unwrap();
        fs::write(independent.join("Plan/README.md"), original(".assets/old.png")).unwrap();
        let git = |repository:&Path,args:&[&str]| {
            // The fixture is an external observer, not a concurrent index writer.
            let output=Command::new("git").env("GIT_OPTIONAL_LOCKS","0").arg("-C").arg(repository).args(args).output().unwrap();
            assert!(output.status.success(),"{repository:?} {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        // Keep the accepted content work pending until the fixture explicitly
        // closes it. A disk-clean poll can observe the commit before the
        // version authority finishes its post-commit delivery and releases
        // the author's work. The ordinary timer is covered independently.
        let pending_policy = GitUserPolicy{auto_commit_content:false,auto_commit_system:false,auto_commit_structural:true,auto_sync:false};
        let closing_policy = GitUserPolicy{auto_commit_content:true,auto_commit_system:true,auto_commit_structural:true,auto_sync:false};
        for repository in [&independent,&project] {
            git(repository,&["config","user.name","Cover fixture host"]);
            git(repository,&["config","user.email","cover-host@example.test"]);
            svode_core::git::ops::ensure_svode_gitignore(repository).unwrap();
            if *repository == project {
                svode_core::git::ops::ensure_inline_gitignore(repository).unwrap();
                svode_core::git::ops::add_independent_gitignore(repository,"own").unwrap();
            }
            write_user_policy(repository,&pending_policy).unwrap();
            git(repository,&["add","--all"]);git(repository,&["commit","-qm","baseline"]);
        }
        let host = RuntimeHost::open(home.config()).unwrap();
        let address = register(&home, &project, "cover", &host);
        let target = project_scope(&address);
        let mut server = home.command(&[&project]).stdout(Stdio::null()).spawn().unwrap();
        let first = connect(&home, &mut server).await;
        // Use the ordinary local route and the real owner transport, never
        // a host path passed as a parameter of the remote import operation.
        let (external, _bridge) = open_owner_bridge(&home, &DeviceIdentity {
            id: RuntimeHost::open(tempfile::tempdir().unwrap().path()).unwrap().identity().owner().device_id,
            name: "Cover fixture device".into(),
        }, Some(&first.hello().machine), SUPPORTED_GENERATIONS).await;
        let external = external.unwrap();
        external.confirm_owner_profile(&ParticipantProfile{name:"Cover fixture".into(),email:"cover@example.test".into()}).await.unwrap();
        for client in [&first,&external] {
            client.set_signal_interest(target.clone(),Capability::Git,true).await.unwrap();
        }
        for (client, space, directory, original_path, legacy) in [
            (&first, None, &project, "Plan.md", ".assets/old.png"),
            (&external, Some(child.clone()), &notes, "Plan.md", "../.assets/old.png"),
            (&external, Some(own.clone()), &independent, "Plan/README.md", ".assets/old.png"),
        ] {
            let address_scope = space_scope(&address, space.clone());
            let read = |path| json!({"path":path});
            let old = call(client, target.clone(), "content_source_issue", json!({"kind":"asset","spaceId":space,"targetPath":legacy})).await;
            assert_eq!(read_content_bytes(client,target.clone(),old["capabilityToken"].as_str().unwrap()).await.unwrap(),bytes);
            let prepared = call(client,target.clone(),"attachments_import_prepare",json!({"spaceId":space,"contentPath":original_path,"fileName":"cover.png","sizeBytes":bytes.len()})).await;
            let token = prepared["uploadToken"].as_str().unwrap();
            client.upload_bytes(target.clone(),Capability::AttachmentImport,token.into(),std::io::Cursor::new(bytes),bytes.len() as u64,std::future::pending()).await.unwrap();
            let key = client.operation_key();
            let publish = object(json!({"spaceId":space,"contentPath":original_path,"uploadToken":token}));
            let imported = client.call_keyed(target.clone(),"attachments_import_file",publish.clone(),key).await.unwrap();
            assert_eq!(imported["contentPath"],"Plan/README.md");
            assert_eq!(imported["coverPath"],"Plan/cover.png");
            assert_eq!(fs::read_to_string(directory.join("Plan/README.md")).unwrap(),original(legacy));
            assert_eq!(client.call_keyed(target.clone(),"attachments_import_file",publish,key).await.unwrap(),imported);
            assert!(matches!(client.operation_outcome(target.clone(),"attachments_import_file",key).await.unwrap(),OperationOutcome::Completed{value} if value==imported));
            // Publication is not metadata acceptance. The canonical path is
            // used by the existing Page operation only after that result.
            let cover = json!({"type":"image","path":imported["coverPath"],"position":50});
            let updated = call(client,address_scope.clone(),"update_page_field",json!({"filePath":imported["contentPath"],"field":"cover","value":cover})).await;
            assert_eq!(updated["meta"]["cover"], cover);
            let reopened = call(client,address_scope.clone(),"read_page", read("Plan/README.md")).await;
            assert_eq!(reopened["meta"]["cover"],cover);
            assert!(reopened["body"].as_str().unwrap().contains("Retain body"));
            let source = call(client,target.clone(),"content_source_issue",json!({"kind":"asset","spaceId":space,"targetPath":imported["coverPath"]})).await;
            assert_eq!(read_content_bytes(client,target.clone(),source["capabilityToken"].as_str().unwrap()).await.unwrap(),bytes);
            let listing = call(client,target.clone(),"attachments_list",json!({"spaceId":space,"ownerPath":"Plan"})).await;
            assert!(listing["items"].as_array().unwrap().iter().any(|row|row["path"]=="Plan/cover.png"));
            assert_eq!(fs::read_dir(directory.join("Plan")).unwrap().count(),2);
            assert_eq!(fs::read(directory.join("Plan/cover.png")).unwrap(),bytes);
            let repository = if *directory==independent { &independent } else { &project };
            // The inline import uses the same repository as the local root.
            // Close the actual retained author group synchronously before
            // switching participants. With content/system timers disabled
            // during the preceding edits this is the first closing, not
            // a racing second close of an already committed version.
            write_user_policy(repository,&closing_policy).unwrap();
            call(client,address_scope.clone(),"git_close_version_groups",json!({"left":null})).await;
            timeout(Duration::from_secs(12),async {
                while !git(repository,&["status","--porcelain"]).is_empty() {
                    tokio::select! {
                        _=tokio::time::sleep(Duration::from_millis(50))=>{},
                        signal=client.next_signal()=>{
                            if let SignalNotification::Changed {name,evidence,..}=signal.unwrap()
                                && name=="git:auto-version" && !evidence["error"].is_null()
                            { panic!("cover author group refused at {directory:?}: {evidence:?}"); }
                        }
                    }
                }
            }).await.unwrap_or_else(|error| panic!("completed cover author group {directory:?}: {error:?}; git status: {}; log: {}",git(repository,&["status","--porcelain"]),git(repository,&["log","-4","--format=%an|%ae %s"])));
            let metadata_path = directory.join("Plan/README.md");
            let relative = metadata_path.strip_prefix(repository).unwrap().to_str().unwrap();
            let author = if space.is_some() { "Cover fixture|cover@example.test" } else { "Cover fixture host|cover-host@example.test" };
            assert_eq!(git(repository,&["log","-1","--format=%an|%ae","--",relative]),author);
            // No asynchronous operation timer may start the next author's
            // group before its explicitly awaited closing.
            write_user_policy(repository,&pending_policy).unwrap();

        }
        assert_eq!(fs::read_dir(project.join(".assets")).unwrap().count(),1);
        assert_eq!(fs::read_dir(independent.join(".assets")).unwrap().count(),1);
        server.kill().await.unwrap();
    }).await.expect("managed cover local/owner transport fixture");
}

/// A real host-owned session PTY runs only an isolated synthetic native CLI.
/// Its accepted resume work survives route loss, deduplicates across devices,
/// and late registration uses the same owner instead of a Desktop process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn managed_session_terminals_reenter_and_restore_exact_host_work() {
    use svode_agents::host::AgentSetupHost;
    use svode_core::agent_adapters::AgentAdapterKind;
    use svode_core::git::policy::{GitUserPolicy, write_user_policy};
    use svode_runtime::agent_sessions::test_support::{
        hermes_execute, hermes_session, hermes_store,
    };
    timeout(Duration::from_secs(75), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let a = fixture.path().join("managed-a");
        let b = fixture.path().join("managed-b");
        make_project(&a, "A", None);
        make_project(&b, "B", None);
        let git = |args: &[&str]| {
            let value = Command::new("git").arg("-C").arg(&a).args(args).output().unwrap();
            assert!(value.status.success(), "git {args:?}: {value:?}");
            String::from_utf8(value.stdout).unwrap().trim().to_owned()
        };
        git(&["config", "user.name", "Host config"]);
        git(&["config", "user.email", "host@example.test"]);
        svode_core::git::ops::ensure_svode_gitignore(&a).unwrap();
        svode_core::storage::local_rules::repair_local_rules(&svode_core::git::cli::GitCli::detect().unwrap(), &a).await.unwrap();
        write_user_policy(&a, &GitUserPolicy { auto_commit_content: true, auto_commit_system: true, auto_commit_structural: true, auto_sync: false }).unwrap();
        git(&["add", "--all"]);
        git(&["commit", "-qm", "Baseline"]);
        let home = fixture.path().join("home");
        let hermes_home = home.join(".hermes");
        let db = hermes_home.join("state.db");
        let bin = fixture.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("hermes");
        let launches = fixture.path().join("launches");
        let script = format!(r#"#!/bin/sh
case "$*" in
  *--version*) printf 'Hermes Agent (2026.9.24)\n'; exit 0 ;;
  *--resume*) ;;
  *) exit 1 ;;
esac
printf '%s\n' "$*" >> '{}'
printf 'MANAGED_READY %s %s\n' "$$" "$PWD"
case "$*" in *resume-original*) printf 'Original accepted work\n' > managed.md;; esac
IFS= read -r line
printf 'MANAGED_DONE\n'
"#, launches.display());
        svode_testkit::write_executable(&fake, &script).unwrap();
        let shell = fixture.path().join("shell");
        // Both login probes must see the synthetic environment; the system
        // login profile may replace PATH before the fake Hermes is resolved.
        svode_testkit::write_executable(&shell, &format!("#!/bin/sh\nexport HOME='{}'\nexport HERMES_HOME='{}'\nexport PATH='{}':\"$PATH\"\ncase \"$*\" in *SVODE_ENV*) printf '\\0SVODE_ENV\\0'; /usr/bin/env -0; exit ;; *SVODE_PATH*) printf '\\0SVODE_PATH\\0%s\\0' \"$PATH\"; exit ;; esac\nexec /bin/sh \"$@\"\n", home.display(), hermes_home.display(), bin.display())).unwrap();
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let old = now() - 600;
        let a_cwd = a.canonicalize().unwrap().to_string_lossy().into_owned();
        let sql = ["resume-original", "resume-other"].map(|id| hermes_session(id, "cli", Some(&a_cwd), &format!("started_at={old}, last_activity_at={old}"))).join("");
        let initial_db = db.clone();
        tokio::task::spawn_blocking(move || hermes_store(&initial_db, &sql)).await.unwrap();
        let setup = AgentSetupHost::new(&installation.data, installation.config().to_owned());
        for adapter in AgentAdapterKind::ALL { setup.set_choice(adapter.as_str(), adapter == AgentAdapterKind::Hermes).unwrap(); }
        let runtime = RuntimeHost::open(installation.config()).unwrap();
        let a_address = register(&installation, &a, "managed-a", &runtime);
        let b_address = register(&installation, &b, "managed-b", &runtime);
        let a_scope = project_scope(&a_address);
        let b_scope = project_scope(&b_address);
        let env_path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
        let mut process = installation.command(&[&a,&b]).env("SHELL",&shell).env("HERMES_HOME",&hermes_home).env("PATH",env_path).stdout(Stdio::null()).spawn().unwrap();
        let local = connect(&installation,&mut process).await;
        let install = tempfile::tempdir().unwrap();
        let device_host = RuntimeHost::open(install.path()).unwrap();
        let device = DeviceIdentity { id: device_host.identity().owner().device_id, name: "Session test device".into() };
        let (owner, mut bridge) = open_owner_bridge(&installation,&device,Some(&local.hello().machine),SUPPORTED_GENERATIONS).await;
        let owner = owner.unwrap();
        owner.confirm_owner_profile(&ParticipantProfile { name: "Original participant".into(), email: "original@example.test".into() }).await.unwrap();
        let (original, other) = timeout(Duration::from_secs(12),async {
            loop {
                let list=call(&owner,a_scope.clone(),"agent_sessions_list",json!({})).await;
                let rows=list["sessions"].as_array().unwrap();
                let one=rows.iter().find(|row| row["sourceSessionId"]=="resume-original");
                let two=rows.iter().find(|row| row["sourceSessionId"]=="resume-other");
                if let (Some(one),Some(two))=(one,two) { break (one["id"].as_str().unwrap().to_owned(),two["id"].as_str().unwrap().to_owned()); }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.expect("host native catalog fixture");
        // Host startup/standard repairs must be separated from the accepted
        // participant version. Do not annex unrelated local dirty files.
        call(&local,space_scope(&a_address,None),"git_close_version_groups",json!({"left":null})).await;
        timeout(Duration::from_secs(12),async {
            while !git(&["status","--porcelain"]).is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.unwrap_or_else(|error| panic!("host baseline did not settle: {error:?}; status: {}",git(&["status","--porcelain"])));
        let args=object(json!({"sessionId":original}));
        let key=owner.operation_key();
        let spawned=owner.call_keyed(a_scope.clone(),"agent_sessions_reenter",args.clone(),key).await.unwrap_or_else(|error| panic!("admitted resume: {error:?}; status: {}; log: {}",git(&["status","--porcelain"]),git(&["log","-3","--format=%an|%s"])));
        assert_eq!(spawned["mode"],"spawned-resume-pty", "{spawned:?}");
        let id=spawned["ptyId"].as_str().unwrap();
        let mut view=owner.follow(a_scope.clone(),Capability::Terminals,id.into(),None).await.unwrap();
        let first_snapshot=terminal_snapshot(&mut view).await;
        let first_grant=first_snapshot["writer"]["grant"].clone();
        let replayed = first_snapshot["chunks"].as_array().unwrap().iter().map(|chunk| chunk["data"].as_str().unwrap()).collect::<String>();
        if !replayed.contains("MANAGED_READY") { terminal_until(&mut view,|output|output.contains("MANAGED_READY")).await; }
        assert_eq!(owner.call_keyed(a_scope.clone(),"agent_sessions_reenter",args.clone(),key).await.unwrap(),spawned);
        let existing=local.call_keyed(a_scope.clone(),"agent_sessions_reenter",args.clone(),local.operation_key()).await.unwrap();
        assert_eq!(existing["mode"],"focused-managed-pty");
        assert_eq!(existing["ptyId"],id);
        assert_eq!(fs::read_to_string(&launches).unwrap().lines().count(),1);
        let conflicting=local.call_keyed(a_scope.clone(),"agent_sessions_reenter",object(json!({"sessionId":other})),local.operation_key()).await;
        assert!(matches!(&conflicting, Err(ChannelError::Operation(RuntimeError::Operation{code,..})) if code=="git_version_author_conflict"),"{conflicting:?}");
        assert_eq!(fs::read_to_string(&launches).unwrap().lines().count(),1);
        assert_eq!(call(&owner,a_scope.clone(),"terminal_list",json!({})).await,json!([]));
        assert!(local.follow(b_scope.clone(),Capability::Terminals,id.into(),None).await.is_err());
        assert!(local.call(b_scope.clone(),"terminal_register_agent_session",object(json!({"ptyId":id,"agentSessionId":original}))).await.is_err());
        let mut second=local.follow(a_scope.clone(),Capability::Terminals,id.into(),None).await.unwrap();
        let read_only=terminal_snapshot(&mut second).await;
        assert!(read_only["writer"]["grant"].is_null());
        call(&local,a_scope.clone(),"terminal_takeover",json!({"ptyId":id,"attachment":read_only["attachmentId"]})).await;
        let taken=terminal_writer(&mut second).await;
        let grant=taken["grant"].clone();
        assert!(!grant.is_null());
        assert!(owner.call(a_scope.clone(),"terminal_write",object(json!({"ptyId":id,"grant":first_grant,"data":"stale\r"}))).await.is_err());
        drop(view);drop(owner);assert!(bridge.wait().await.unwrap().success());
        let again=local.call_keyed(a_scope.clone(),"agent_sessions_reenter",args,local.operation_key()).await.unwrap();
        assert_eq!(again["ptyId"],id);
        assert_eq!(fs::read_to_string(&launches).unwrap().lines().count(),1);
        call(&local,a_scope.clone(),"terminal_write",json!({"ptyId":id,"grant":grant,"data":"done\r"})).await;
        terminal_until(&mut second,|output|output.contains("MANAGED_DONE")).await;
        drop(second);
        call(&local,a_scope.clone(),"terminal_kill",json!({"ptyId":id})).await;
        timeout(Duration::from_secs(10),async { loop {
            if git(&["log","-1","--format=%an|%ae|%cn|%ce"])=="Original participant|original@example.test|Svode|runtime@svode.invalid" { break; }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }}).await.expect("original accepted resume work retains its author after client loss");

        // A new managed shell is visible in the host catalog, not the generic
        // panel. Its late-native registration is verified against the host row.
        let pending_key=local.operation_key();
        let pending_args=object(json!({"title":"Pending fixture","attemptId":pending_key.key,"cols":80,"rows":24}));
        let pending=local.call_keyed(space_scope(&a_address,None),"terminal_spawn_session",pending_args.clone(),pending_key).await.unwrap();
        let repeated=local.call_keyed(space_scope(&a_address,None),"terminal_spawn_session",pending_args,local.operation_key()).await.unwrap();
        assert_eq!(pending["ptyId"],repeated["ptyId"]);
        let pending_id=pending["ptyId"].as_str().unwrap();
        let catalog=call(&local,a_scope.clone(),"agent_sessions_list",json!({})).await;
        assert_eq!(catalog["pendingTerminals"][0]["ptyId"],pending_id);
        assert_eq!(call(&local,b_scope.clone(),"agent_sessions_list",json!({})).await["pendingTerminals"],json!([]));
        assert_eq!(call(&local,a_scope.clone(),"terminal_list",json!({})).await,json!([]));
        assert!(local.call(a_scope.clone(),"terminal_register_agent_session",object(json!({"ptyId":pending_id,"agentSessionId":"not-a-session"}))).await.is_err());
        let mut pending_view=local.follow(a_scope.clone(),Capability::Terminals,pending_id.into(),None).await.unwrap();
        let pending_snapshot=terminal_snapshot(&mut pending_view).await;
        let pending_grant=pending_snapshot["writer"]["grant"].clone();
        let active=now();
        let update=hermes_session("native-pending","cli",Some(&a_cwd),&format!("started_at={active}, last_activity_at={active}"));
        let update_db=db.clone();
        tokio::task::spawn_blocking(move || hermes_execute(&update_db,&update)).await.unwrap();
        call(&local,a_scope.clone(),"terminal_write",json!({"ptyId":pending_id,"grant":pending_grant,"data":format!("'{}' --resume native-pending\r",fake.display())})).await;
        terminal_until(&mut pending_view,|output|output.contains("MANAGED_READY")).await;
        let native_id=timeout(Duration::from_secs(10),async { loop {
            let list=call(&local,a_scope.clone(),"agent_sessions_list",json!({})).await;
            if let Some(row)=list["sessions"].as_array().unwrap().iter().find(|row|row["sourceSessionId"]=="native-pending") { break row["id"].as_str().unwrap().to_owned(); }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }}).await.unwrap();
        call(&local,a_scope.clone(),"terminal_register_agent_session",json!({"ptyId":pending_id,"agentSessionId":native_id})).await;
        let bound=call(&local,a_scope.clone(),"agent_sessions_list",json!({})).await;
        assert_eq!(bound["pendingTerminals"][0]["attemptId"], json!(pending_key.key));
        assert_eq!(bound["sessions"].as_array().unwrap().iter().find(|row|row["id"]==native_id).unwrap()["runtime"]["ptyId"],pending_id);
        let existing=local.call_keyed(a_scope.clone(),"agent_sessions_reenter",object(json!({"sessionId":native_id})),local.operation_key()).await.unwrap();
        assert_eq!(existing["ptyId"],pending_id);
        drop(pending_view);
        call(&local,a_scope,"terminal_kill",json!({"ptyId":pending_id})).await;
        process.kill().await.unwrap();
    }).await.expect("bounded managed host PTY scenario");
}

async fn read_content_range(
    client: &ChannelClient,
    scope: RequestAddress,
    token: &str,
    offset: u64,
    length: u64,
) -> Result<Vec<u8>, ChannelError> {
    let mut stream = client
        .open_range_bytes(
            scope,
            Capability::ContentSource,
            token.into(),
            offset,
            length,
        )
        .await?;
    assert_eq!(stream.length(), Some(length));
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.read().await? {
        bytes.extend(chunk);
    }
    Ok(bytes)
}

/// Real host delivery against sparse media larger than a full response. All
/// simultaneous activity remains on the same R2 channel; only the media
/// receiver withholds credit. The fixture uses an isolated synthetic ACP.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn playback_ranges_share_content_owner_without_blocking_live_channel() {
    use std::io::{Seek, SeekFrom, Write};
    use svode_protocol::range::{FULL_RESPONSE_LIMIT, RANGE_RESPONSE_LIMIT};
    timeout(Duration::from_secs(65), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("host-source");
        let other = fixture.path().join("other");
        let child_id = make_project(&project, "Media source", Some("notes")).unwrap();
        make_project(&other, "Other", None);
        let notes = project.join("notes");
        fs::write(notes.join("Page.md"), "---\ntitle: Media fixture\n---\nOriginal").unwrap();
        let total = FULL_RESPONSE_LIMIT + 4096;
        let tail = b"exact seek at EOF";
        let large = |path: &Path| {
            let mut file = fs::File::create(path).unwrap();
            file.write_all(b"RIFF\x24\x00\x00\x00WAVEfmt ").unwrap();
            file.set_len(total).unwrap();
            file.seek(SeekFrom::Start(total - tail.len() as u64)).unwrap();
            file.write_all(tail).unwrap();
        };
        let track = notes.join("track.wav");
        large(&track);
        large(&project.join("shared.wav"));
        fs::write(notes.join("bad.wav"), b"<html>not audio</html>").unwrap();
        let skill = project.join(".agents/skills/demo");
        fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"), "---\nname: demo\ndescription: Host playback fixture\n---\nSkill\n").unwrap();
        large(&skill.join("track.wav"));
        let release_turn = fixture.path().join("release-turn");
        let agent = acp::install(&installation.data, installation.config(), fixture.path(), &release_turn);
        let shell = fixture.path().join("shell");
        svode_testkit::write_executable(&shell, "#!/bin/sh\nexec /bin/sh\n").unwrap();
        let host = RuntimeHost::open(installation.config()).unwrap();
        let address = register(&installation, &project, "media", &host);
        let foreign = register(&installation, &other, "other", &host);
        let scope = project_scope(&address);
        let child = space_scope(&address, Some(child_id.clone()));
        let mut server = installation.command(&[&project, &other]).env("SHELL", &shell).stdout(Stdio::null()).spawn().unwrap();
        let first = connect(&installation, &mut server).await;
        let second = connect(&installation, &mut server).await;
        let issue = json!({"kind":"playback","spaceId":child_id,"targetPath":"track.wav"});
        let source = call(&first, scope.clone(), "content_source_issue", issue.clone()).await;
        assert_eq!(source["sizeBytes"], total);
        assert_eq!(source["mimeType"], "audio/wav");
        assert_eq!(source["requiresRangeRequests"], true);
        assert!(!source.to_string().contains(fixture.path().to_str().unwrap()));
        let token = source["capabilityToken"].as_str().unwrap();
        call(&first,scope.clone(),"content_source_validate",json!({"capabilityToken":token})).await;
        assert_eq!(read_content_range(&first,scope.clone(),token,0,12).await.unwrap(), b"RIFF\x24\x00\x00\x00WAVE");
        assert_eq!(read_content_range(&first,scope.clone(),token,total-tail.len() as u64,tail.len() as u64).await.unwrap(), tail);
        for (offset,length) in [(0, RANGE_RESPONSE_LIMIT+1), (total,1), (u64::MAX,2), (1,0)] {
            assert!(matches!(first.open_range_bytes(scope.clone(),Capability::ContentSource,token.into(),offset,length).await,
                Err(ChannelError::Operation(RuntimeError::Operation{code,evidence})) if code=="content_source" && evidence["reason"]=="range_not_satisfiable"));
        }
        assert!(matches!(first.open_bytes(scope.clone(),Capability::ContentSource,token.into()).await,
            Err(ChannelError::Operation(RuntimeError::Operation{code,evidence})) if code=="content_source" && evidence["reason"]=="full_response_too_large"));
        assert!(second.open_range_bytes(scope.clone(),Capability::ContentSource,token.into(),0,1).await.is_err());
        assert!(first.open_range_bytes(project_scope(&foreign),Capability::ContentSource,token.into(),0,1).await.is_err());
        for bad in [json!({"kind":"asset","spaceId":child_id,"targetPath":"track.wav"}),
            json!({"kind":"playback","spaceId":child_id,"targetPath":"bad.wav"}),
            json!({"kind":"playback","spaceId":child_id,"targetPath":project.join("shared.wav")})] {
            let result = first.call(scope.clone(),"content_source_issue",object(bad.clone())).await;
            assert!(result.is_err(), "{bad:?} admitted: {result:?}");
        }
        let embedded=call(&first,scope.clone(),"content_source_issue",json!({"kind":"playback_asset","spaceId":child_id,"documentPath":"Page.md","targetPath":"../shared.wav"})).await;
        assert_eq!(embedded["sourceSpaceRelative"],".");
        assert_eq!(embedded["sourcePath"],"shared.wav");
        assert_eq!(read_content_range(&first,scope.clone(),embedded["capabilityToken"].as_str().unwrap(),total-tail.len() as u64,tail.len() as u64).await.unwrap(),tail);
        // Skill media requires the exact issued catalogue handle and caller,
        // not a global item id or an absolute path.
        let catalog = call(&first,child.clone(),"agent_context_get_items",json!({})).await;
        let handle=catalog["items"].as_array().unwrap().iter().find(|item|item["kind"]=="skill" && item["name"]=="demo").unwrap()["id"].clone();
        let skill_request=json!({"kind":"skill_playback","spaceId":child_id,"itemId":handle,"targetPath":"track.wav"});
        assert!(second.call(scope.clone(),"content_source_issue",object(skill_request.clone())).await.is_err());
        let skill_source=call(&first,scope.clone(),"content_source_issue",skill_request.clone()).await;
        let skill_token=skill_source["capabilityToken"].as_str().unwrap();
        assert_eq!(read_content_range(&first,scope.clone(),skill_token,total-tail.len() as u64,tail.len() as u64).await.unwrap(),tail);
        let mut wrong=skill_request.clone();wrong["targetPath"]=json!("../../../shared.wav");
        assert!(first.call(scope.clone(),"content_source_issue",object(wrong)).await.is_err());
        let mut wrong=skill_request;wrong["spaceId"]=Value::Null;
        assert!(first.call(scope.clone(),"content_source_issue",object(wrong)).await.is_err());
        // Unrelated stream consumers remain live while a playback range has
        // no initial credit. Bound playback across distinct tokens, leaving
        // the three remaining stream slots for terminals, Git, and activity.
        let mut stalled=first.open_range_bytes(scope.clone(),Capability::ContentSource,token.into(),0,RANGE_RESPONSE_LIMIT).await.unwrap();
        for other in [token, embedded["capabilityToken"].as_str().unwrap()] {
            assert!(first.open_range_bytes(scope.clone(),Capability::ContentSource,other.into(),RANGE_RESPONSE_LIMIT,1).await.is_err());
        }
        let term = first.call_keyed(child.clone(),"terminal_spawn",object(json!({"cols":80,"rows":24})),first.operation_key()).await.unwrap();
        let pty=term["ptyId"].as_str().unwrap();
        let mut terminal=first.follow(scope.clone(),Capability::Terminals,pty.into(),None).await.unwrap();
        let term_snapshot=terminal_snapshot(&mut terminal).await;
        let grant=term_snapshot["writer"]["grant"].clone();
        let mut git=first.follow(scope.clone(),Capability::Git,"git-transfers".into(),None).await.unwrap();
        assert!(matches!(git.next().await.unwrap(),Some(PositionedItem::Snapshot{..})));
        let started=first.call_keyed(child.clone(),"agent_runtime_start_session",
            object(json!({"agent":agent,"settings":[],"prompt":[{"type":"text","text":"Range concurrency"}]})),first.operation_key()).await.unwrap();
        assert_eq!(started["outcome"],"started");
        let session: SessionKey=serde_json::from_value(started["session"].clone()).unwrap();
        let mut activity=first.follow(scope.clone(),Capability::AgentSessions,session.origin_storage_key(),None).await.unwrap();
        assert_eq!(snapshot(activity.next().await.unwrap().unwrap()).session,session);
        wait_for_file(&release_turn.with_extension("entered")).await;
        let page=call(&first,child.clone(),"read_page",json!({"path":"Page.md"})).await;
        call(&first,child.clone(),"write_page_body",json!({"path":"Page.md","content":"Saved while range stalled","sourceVersion":page["source_version"]})).await;
        assert_eq!(call(&first,child.clone(),"read_page",json!({"path":"Page.md"})).await["body"],"Saved while range stalled");
        call(&first,scope.clone(),"terminal_write",json!({"ptyId":pty,"grant":grant,"data":"printf 'RANGE_CONCURRENT\\n'\r"})).await;
        terminal_until(&mut terminal,|text|text.contains("RANGE_CONCURRENT")).await;
        fs::write(&release_turn,[]).unwrap();
        timeout(Duration::from_secs(8),async {
            loop {
                let item=activity.next().await.unwrap().unwrap();
                let value=match item {PositionedItem::Snapshot{value,..}|PositionedItem::Delta{value,..}=>value,PositionedItem::Gap=>continue};
                if value.to_string().contains("After disconnect.") {break;}
            }
        }).await.expect("chat activity progresses while media has no byte credit");
        call(&first,scope.clone(),"content_source_revoke",json!({"capabilityToken":token})).await;
        timeout(Duration::from_secs(2),async { loop { match stalled.read().await {
            Err(_)=>break,Ok(Some(_))=>{},Ok(None)=>panic!("revoked range completed"),
        }}}).await.expect("range revoke interrupts even with no prior credit");
        drop(stalled);drop(activity);drop(git);drop(terminal);
        call(&first,scope.clone(),"terminal_kill",json!({"ptyId":pty})).await;
        assert!(first.open_range_bytes(scope.clone(),Capability::ContentSource,token.into(),0,1).await.is_err());
        // Registration loss revokes an inherited Skill source even with
        // identical file and generation; restoring membership never revives it.
        let config=svode_core::space_config::read(&project).unwrap();
        let mut skill_stalled=first.open_range_bytes(scope.clone(),Capability::ContentSource,skill_token.into(),0,RANGE_RESPONSE_LIMIT).await.unwrap();
        let mut removed=config.clone();removed.spaces=Some(vec![]);
        svode_core::space_config::write(&project,&removed).unwrap();
        assert!(first.call(scope.clone(),"content_source_validate",object(json!({"capabilityToken":skill_token}))).await.is_err());
        timeout(Duration::from_secs(2),async { loop { match skill_stalled.read().await {
            Err(ChannelError::StreamClosed(svode_protocol::stream::StreamEnd::SourceFailed))=>break,
            Ok(Some(_))=>{}, result=>panic!("invalidated range finished: {result:?}"),
        }}}).await.expect("registered Skill scope loss interrupts a stalled playback stream");
        drop(skill_stalled);
        assert!(first.open_range_bytes(scope.clone(),Capability::ContentSource,skill_token.into(),0,1).await.is_err());
        svode_core::space_config::write(&project,&config).unwrap();
        assert!(first.open_range_bytes(scope.clone(),Capability::ContentSource,skill_token.into(),0,1).await.is_err());
        let changed=call(&first,scope.clone(),"content_source_issue",issue.clone()).await;
        let replacement=notes.join("replacement.wav");large(&replacement);fs::rename(&replacement,&track).unwrap();
        let old=changed["capabilityToken"].as_str().unwrap();
        assert!(first.call(scope.clone(),"content_source_validate",object(json!({"capabilityToken":old}))).await.is_err());
        assert!(first.open_range_bytes(scope.clone(),Capability::ContentSource,old.into(),0,1).await.is_err());
        let fresh=call(&first,scope.clone(),"content_source_issue",issue).await;
        drop(first);
        let returned=connect(&installation,&mut server).await;
        assert!(returned.open_range_bytes(scope,Capability::ContentSource,fresh["capabilityToken"].as_str().unwrap().into(),0,1).await.is_err());
        server.kill().await.unwrap();
    }).await.expect("bounded exact playback and live channel fixture");
}

#[tokio::test(flavor = "multi_thread")]
async fn linking_reads_registered_copies_without_opening_or_writing_either_host() {
    timeout(Duration::from_secs(40), async {
        use svode_protocol::routing::names::{
            LIST_OPERATION, SELECT_OPERATION, SNAPSHOT_OPERATION,
        };
        let fixture = tempfile::tempdir().unwrap();
        let first = Installation::isolated();
        let second = Installation::isolated();
        let a = fixture.path().join("a");
        let b = fixture.path().join("b");
        make_project(&a, "Same name", None);
        make_project(&b, "Same name", None);
        fs::write(a.join("README.md"), "First copy body").unwrap();
        fs::write(b.join("README.md"), "Second copy body").unwrap();
        let host_a = RuntimeHost::open(first.config()).unwrap();
        let host_b = RuntimeHost::open(second.config()).unwrap();
        let address_a = register(&first, &a, "same-project-id", &host_a);
        let address_b = register(&second, &b, "same-project-id", &host_b);
        assert_ne!(address_a.machine_id, address_b.machine_id);
        let (mut process_a, local_a) = start_empty_demand(&first).await;
        let (mut process_b, local_b) = start_empty_demand(&second).await;
        let device_dir = tempfile::tempdir().unwrap();
        let device_host = RuntimeHost::open(device_dir.path()).unwrap();
        let device = DeviceIdentity {
            id: device_host.identity().owner().device_id,
            name: "Copy fixture".into(),
        };
        let (owner_a, _bridge_a) = open_owner_bridge(
            &first,
            &device,
            Some(&local_a.hello().machine),
            SUPPORTED_GENERATIONS,
        )
        .await;
        let (owner_b, _bridge_b) = open_owner_bridge(
            &second,
            &device,
            Some(&local_b.hello().machine),
            SUPPORTED_GENERATIONS,
        )
        .await;
        let owner_a = owner_a.unwrap();
        let owner_b = owner_b.unwrap();
        let profile = ParticipantProfile {
            name: "Fixture".into(),
            email: "fixture@example.test".into(),
        };
        owner_a.confirm_owner_profile(&profile).await.unwrap();
        owner_b.confirm_owner_profile(&profile).await.unwrap();
        let snapshot_files = |installation: &Installation, root: &Path| {
            [
                installation.config().join(registry::REGISTRY_FILE),
                root.join(".svode/config.json"),
                root.join("README.md"),
                root.join(".git/config"),
                root.join(".git/index"),
                root.join(".git/HEAD"),
            ]
            .map(|path| fs::read(path).ok())
        };
        let before_a = snapshot_files(&first, &a);
        let before_b = snapshot_files(&second, &b);
        for (owner, address, other) in [
            (&owner_a, &address_a, &address_b),
            (&owner_b, &address_b, &address_a),
        ] {
            let listed = call(owner, RequestAddress::Host, LIST_OPERATION, json!({})).await;
            assert_eq!(listed[0]["address"], json!(address));
            let snapshot = call(
                owner,
                RequestAddress::Host,
                SNAPSHOT_OPERATION,
                json!({"address":address}),
            )
            .await;
            assert_eq!(snapshot["id"], address.project_id);
            assert_eq!(snapshot["name"], "Same name");
            assert!(
                owner
                    .call(
                        RequestAddress::Host,
                        SNAPSHOT_OPERATION,
                        object(json!({"address":other}))
                    )
                    .await
                    .is_err()
            );
            // The read has not admitted project service or author writes.
            assert!(
                owner
                    .call(
                        space_scope(address, None),
                        "read_page",
                        object(json!({"path":"README.md"}))
                    )
                    .await
                    .is_err()
            );
        }
        assert_eq!(snapshot_files(&first, &a), before_a);
        assert_eq!(snapshot_files(&second, &b), before_b);
        // Explicit opening remains the old path, and identical registered ids
        // on different machines still resolve their own content.
        for (owner, address, body) in [
            (&owner_a, &address_a, "First copy body"),
            (&owner_b, &address_b, "Second copy body"),
        ] {
            let selected = owner
                .call_keyed(
                    RequestAddress::Host,
                    SELECT_OPERATION,
                    object(json!({"kind":"registered","address":address})),
                    owner.operation_key(),
                )
                .await
                .unwrap();
            assert_eq!(selected, json!(address));
            let page = call(
                owner,
                space_scope(address, None),
                "read_page",
                json!({"path":"README.md"}),
            )
            .await;
            assert_eq!(page["body"], body);
        }
        process_a.kill().await.unwrap();
        process_b.kill().await.unwrap();
    })
    .await
    .expect("bounded read-only two-machine link fixture");
}

/// Synthetic device-to-host sends exercise real R2 uploads and the ACP
/// admission boundary. A lost caller during session creation cannot lose
/// custody, launch a second prompt, or publish a partial batch to the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_attachments_keep_custody_across_lost_reply_and_restart() {
    // The synthetic provider creates the journal before flushing a JSONL
    // record. Accepted custody is not evidence that the provider has already
    // published that complete record; wait for the observable line boundary.
    async fn wait_for_complete_prompts(journal: &Path, count: usize) -> String {
        timeout(Duration::from_secs(4), async {
            loop {
                match fs::read_to_string(journal) {
                    Ok(text) if text.ends_with('\n') && text.lines().count() >= count => {
                        return text;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => panic!("fixture prompt journal: {error}"),
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("complete synthetic provider prompt record")
    }
    timeout(Duration::from_secs(80), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        let other = fixture.path().join("other");
        let child = make_project(&project,"Attachments",Some("notes")).unwrap();
        make_project(&other,"Other",None);
        fs::create_dir_all(project.join("notes/folder")).unwrap();
        let release=fixture.path().join("release");
        let agent=acp::install(&installation.data,installation.config(),fixture.path(),&release);
        svode_testkit::write_executable(&fixture.path().join("test-acp"),include_str!("fixtures/attachment-agent.py")).unwrap();
        let host=RuntimeHost::open(installation.config()).unwrap();
        let address=register(&installation,&project,"project",&host);
        let foreign=register(&installation,&other,"other",&host);

        svode_core::git::ops::ensure_svode_gitignore(&project).unwrap();
        for args in [vec!["config","user.name","Fixture"],vec!["config","user.email","fixture@example.test"],
            vec!["config","commit.gpgsign","false"],vec!["add","."],vec!["commit","-m","Baseline"]] {
            assert!(Command::new("git").arg("-C").arg(&project).args(args).output().unwrap().status.success());
        }
        let scope=project_scope(&address);
        let other_scope=project_scope(&foreign);
        let mut server=installation.command(&[&project,&other]).stdout(Stdio::null()).spawn().unwrap();
        let first=Arc::new(connect(&installation,&mut server).await);
        let second=connect(&installation,&mut server).await;
        // Host startup owns its existing Git/local metadata normalization.
        // Take the exact fixture baseline only after that project-open
        // repair has completed and both clients can read the registered Space.
        call(&first,scope.clone(),"list_spaces",json!({})).await;
        fn files(root:&Path)->std::collections::BTreeMap<PathBuf,Vec<u8>> {
            fn visit(root:&Path,dir:&Path,out:&mut std::collections::BTreeMap<PathBuf,Vec<u8>>) {
                for entry in fs::read_dir(dir).unwrap() {
                    let entry=entry.unwrap();
                    if entry.file_name()==".git" {continue;}
                    let path=entry.path();
                    // SQLite index/routine cache pages and lock files belong
                    // to the runtime, not to the project's source content.
                    // Keep every other file, including .gitignore and local
                    // config, without treating all ignored paths as exempt.
                    if dir.file_name().is_some_and(|name|name==".svode")
                        && matches!(entry.file_name().to_str(),Some(
                            "index.db"|"index.db-wal"|"index.db-shm"|"routines.db"|"routines.db-wal"|"routines.db-shm"|
                            "write.lock"|"variables.lock"
                        )) {continue;}
                    let kind=entry.file_type().unwrap();
                    if kind.is_dir(){visit(root,&path,out)}
                    else if kind.is_file(){out.insert(path.strip_prefix(root).unwrap().to_path_buf(),fs::read(path).unwrap());}
                }
            }
            let mut out=std::collections::BTreeMap::new();visit(root,root,&mut out);out
        }
        let git_state=||{
            let read=|args:&[&str]| {
                let output=Command::new("git").arg("-C").arg(&project).env("GIT_OPTIONAL_LOCKS","0").args(args).output().unwrap();
                assert!(output.status.success());output.stdout
            };
            (read(&["rev-parse","HEAD"]),read(&["status","--porcelain"]))
        };
        let original_git=git_state();
        let other_status=||Command::new("git").arg("-C").arg(&other).env("GIT_OPTIONAL_LOCKS","0")
            .args(["status","--porcelain"]).output().unwrap().stdout;
        let original_other_git=other_status();
        let original_files=files(&project);
        let original_other_files=files(&other);
        let compare_files=|root:&Path,expected:&std::collections::BTreeMap<PathBuf,Vec<u8>>| {
            let actual=files(root);
            let changed=actual.keys().chain(expected.keys()).filter(|path|actual.get(*path)!=expected.get(*path)).collect::<std::collections::BTreeSet<_>>();
            assert!(changed.is_empty(),"project content changed at {root:?}: {changed:?}");
        };
        let assert_unchanged=||{
            assert_eq!(git_state(),original_git,"session custody never publishes to Git");
            assert_eq!(other_status(),original_other_git,"foreign Git status unchanged");
            compare_files(&project,&original_files);
            compare_files(&other,&original_other_files);
            assert!(!project.join("session-attachments").exists());
        };
        let journal=release.with_extension("prompts.jsonl");
        let shot = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x04\x00\x00\x00\xb5\x1c\x0c\x02\x00\x00\x00\x0b\x49\x44\x41\x54\x78\xda\x63\xfc\xff\x1f\x00\x03\x03\x02\x00\xef\xbf\x97\x5b\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";
        let intent=json!({
            "target":{"kind":"new","agent":agent,"spaceId":child},
            "parts":[{"type":"text","text":"Compare "},{"type":"device","slot":0,"name":"A.txt"},
                {"type":"device","slot":1,"name":"Shot.png"},{"type":"file","path":"notes/folder/","name":"Folder"}],
            "files":[{"name":"A.txt","sizeBytes":3},{"name":"Shot.png","sizeBytes":shot.len()}],
            "settings":[],"hold":null,"mark":null,
        });
        let prepare=|attempt| object(json!({"attempt":attempt,"intent":intent}));
        let canceled=first.operation_key().key;
        let prep=first.call(scope.clone(),"session_attachments_prepare",prepare(canceled)).await.unwrap();
        let token=prep["uploadTokens"][0].as_str().unwrap();
        assert!(second.upload_bytes(scope.clone(),Capability::SessionAttachments,token.into(),std::io::Cursor::new(b"abc"),3,std::future::pending()).await.is_err());
        assert!(first.upload_bytes(other_scope.clone(),Capability::SessionAttachments,token.into(),std::io::Cursor::new(b"abc"),3,std::future::pending()).await.is_err());
        first.upload_bytes(scope.clone(),Capability::SessionAttachments,token.into(),std::io::Cursor::new(b"abc"),3,std::future::pending()).await.unwrap();
        assert!(first.call_keyed(scope.clone(),"session_attachments_send",object(json!({"attempt":canceled})),svode_protocol::OperationKey {instance_id:first.hello().instance_id,key:canceled}).await.is_err());
        call(&first,scope.clone(),"session_attachments_cancel",json!({"attempt":canceled})).await;
        assert_eq!(call(&second,scope.clone(),"session_attachments_check",json!({"attempt":canceled})).await["status"],"not_sent");
        assert!(!journal.exists());
        let absent=first.operation_key().key;
        assert_eq!(call(&second,scope.clone(),"session_attachments_check",json!({"attempt":absent})).await["status"],"not_sent");
        assert!(first.call(scope.clone(),"session_attachments_prepare",prepare(absent)).await.is_err());
        let attempt=first.operation_key().key;
        let prep=first.call(scope.clone(),"session_attachments_prepare",prepare(attempt)).await.unwrap();
        for (slot, payload) in [b"abc".as_slice(), shot.as_slice()].into_iter().enumerate() {
            first.upload_bytes(scope.clone(),Capability::SessionAttachments,prep["uploadTokens"][slot].as_str().unwrap().into(),
                std::io::Cursor::new(payload),payload.len() as u64,std::future::pending()).await.unwrap();
        }
        assert!(!journal.exists(),"upload alone never dispatches a prompt");
        let key=svode_protocol::OperationKey{instance_id:first.hello().instance_id,key:attempt};
        let mut task=tokio::spawn({
            let first=first.clone();let scope=scope.clone();
            async move {first.call_keyed(scope,"session_attachments_send",object(json!({"attempt":attempt})),key).await}
        });
        let entered = release.with_extension("new-entered");
        tokio::select! {
            _=wait_for_file(&entered)=>{},
            result=&mut task=>panic!("send ended before provider creation: {result:?}"),
        }
        first.disconnect();
        let _=task.await.unwrap();
        // The accepted host job proceeds without its original renderer or channel.
        fs::write(&release,[]).unwrap();
        let accepted=timeout(Duration::from_secs(10),async {
            loop {
                let outcome=call(&second,scope.clone(),"session_attachments_check",json!({"attempt":attempt})).await;
                if outcome["status"]=="accepted" {break outcome;}
                assert_eq!(outcome["status"],"pending","{outcome:?}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        let session:SessionKey=serde_json::from_value(accepted["session"].clone()).unwrap();
        let prompt:Value=serde_json::from_str(wait_for_complete_prompts(&journal,1).await.lines().next().unwrap()).unwrap();
        let links:Vec<_>=prompt.as_array().unwrap().iter().filter(|piece|piece["type"]=="resource_link").collect();
        assert_eq!(links.len(),3);
        for (slot, bytes) in [b"abc".as_slice(), shot.as_slice()].into_iter().enumerate() {
            let path=url::Url::parse(links[slot]["uri"].as_str().unwrap()).unwrap().to_file_path().unwrap();
            assert!(path.starts_with(installation.config().canonicalize().unwrap()));
            assert!(!path.starts_with(&project));
            assert_eq!(fs::read(path).unwrap(),bytes);
        }
        assert!(links[2]["uri"].as_str().unwrap().ends_with("/notes/folder/"));
        assert!(second.call(other_scope.clone(),"session_attachments_check",object(json!({"attempt":attempt}))).await.is_err());
        assert!(second.call(scope.clone(),"session_attachments_prepare",prepare(attempt)).await.is_err());
        let mut activity=second.follow(scope.clone(),Capability::AgentSessions,session.origin_storage_key(),None).await.unwrap();
        let PositionedItem::Snapshot{value,..}=activity.next().await.unwrap().unwrap() else {panic!("snapshot")};
        let user=value["items"].as_array().unwrap().iter().find(|item|item["kind"]=="user_message").unwrap();
        let refs:Vec<_>=user["segments"].as_array().unwrap().iter().filter_map(|segment|segment["uri"].as_str()).filter(|uri|uri.starts_with("svode-session-attachment:")).map(str::to_owned).collect();
        assert_eq!(refs.len(),2);
        let store=host.session_attachments();
        assert_eq!(fs::read(store.resolve("project",&session,&refs[0]).unwrap()).unwrap(),b"abc");
        assert!(store.resolve("other",&session,&refs[0]).is_err());
        drop(activity);
        let opened=call(&second,scope.clone(),"agent_runtime_open_session",json!({"sessionId":accepted["sessionId"],"intent":"send","settings":[]})).await;
        assert_eq!(opened["outcome"],"opened");
        let continuation=second.operation_key().key;
        let followup=json!({"target":{"kind":"existing","session":session},"parts":[{"type":"text","text":"Next "},{"type":"device","slot":0,"name":"Next.html"}],
            "files":[{"name":"Next.html","sizeBytes":8}],"settings":[],"hold":null,"mark":null});
        let prepared=second.call(scope.clone(),"session_attachments_prepare",object(json!({"attempt":continuation,"intent":followup}))).await.unwrap();
        second.upload_bytes(scope.clone(),Capability::SessionAttachments,prepared["uploadTokens"][0].as_str().unwrap().into(),
            std::io::Cursor::new(b"<p>x</p>"),8,std::future::pending()).await.unwrap();
        let continued=second.call_keyed(scope.clone(),"session_attachments_send",object(json!({"attempt":continuation})),svode_protocol::OperationKey{instance_id:second.hello().instance_id,key:continuation}).await.unwrap();
        assert_eq!(continued["status"],"accepted");
        assert_eq!(continued["session"],accepted["session"]);
        assert_ne!(continued["turnId"],accepted["turnId"]);
        wait_for_complete_prompts(&journal,2).await;
        // A regular host folder link has no upload or session custody effect.
        let mut activity=second.follow(scope.clone(),Capability::AgentSessions,session.origin_storage_key(),None).await.unwrap();
        let mut snap=snapshot(activity.next().await.unwrap().unwrap());
        while snap.turn.phase!=TurnPhase::None {
            if let Some(PositionedItem::Delta {value,..})=activity.next().await.unwrap() {
                let delta: SessionDelta=serde_json::from_value(value).unwrap();assert!(snap.apply(&delta));
            }
        }
        drop(activity);
        assert!(second.call_keyed(scope.clone(),"agent_runtime_prompt",object(json!({"session":session,"prompt":[{"type":"file","path":"README.md/","name":"Not a folder"}]})),second.operation_key()).await.is_err());
        second.call_keyed(scope.clone(),"agent_runtime_prompt",object(json!({"session":session,"prompt":[{"type":"text","text":"Host references only"},{"type":"file","path":"notes/folder/","name":"Folder"},{"type":"file","path":"./","name":"Project"}]})),second.operation_key()).await.unwrap();
        let last:Value=serde_json::from_str(wait_for_complete_prompts(&journal,3).await.lines().last().unwrap()).unwrap();
        assert!(last[1]["uri"].as_str().unwrap().ends_with("/notes/folder/"));
        assert!(last[2]["uri"].as_str().unwrap().ends_with("/project/"));
        assert_unchanged();
        // The same owner can check the original key after a runtime restart.
        let old=second.hello().instance_id;
        drop(second);
        server.kill().await.unwrap();
        let mut server=installation.command(&[&project,&other]).stdout(Stdio::null()).spawn().unwrap();
        let returned=connect(&installation,&mut server).await;
        assert_ne!(old,returned.hello().instance_id);
        assert_eq!(call(&returned,scope.clone(),"session_attachments_check",json!({"attempt":attempt})).await,accepted);
        assert_eq!(fs::read_to_string(&journal).unwrap().lines().count(),3,"readback never resends a prompt");
        let reloaded=RuntimeHost::open(installation.config()).unwrap();
        let desc=call(&returned,scope.clone(),"session_attachments_describe",json!({"session":session,"reference":refs[1]})).await;
        assert_eq!(desc,json!({"reference":refs[1],"name":"Shot.png","sizeBytes":shot.len()}));
        assert!(returned.call(other_scope.clone(),"session_attachments_describe",object(json!({"session":session,"reference":refs[1]}))).await.is_err());
        let issue_custody=|client:&ChannelClient| json!({"session":session,"expectedParticipant":client.hello().caller.participant_id,"reference":{"kind":"custody","reference":refs[1]}});
        let custody_source=call(&returned,scope.clone(),"content_source_session_issue",issue_custody(&returned)).await;
        assert_eq!(custody_source["displayName"],"Shot.png");
        assert_eq!(read_content_bytes(&returned,scope.clone(),custody_source["capabilityToken"].as_str().unwrap()).await.unwrap(),shot);
        assert!(returned.call(other_scope.clone(),"content_source_session_issue",object(issue_custody(&returned))).await.is_err());
        let mut wrong=issue_custody(&returned);wrong["session"]["sessionId"]=json!("not-the-session");
        assert!(returned.call(scope.clone(),"content_source_session_issue",object(wrong)).await.is_err());

        // Reopen the provider's own persisted replay, not a client-side copy.
        call(&returned,RequestAddress::Host,"agent_sessions_hold_catalog",json!({})).await;
        timeout(Duration::from_secs(8),async {
            loop {
                let rows=call(&returned,scope.clone(),"agent_sessions_list",json!({})).await;
                if rows["sessions"].as_array().unwrap().iter().any(|row|row["id"]==accepted["sessionId"]){break;}
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.expect("provider replay catalogue restored");
        let opened=call(&returned,scope.clone(),"agent_runtime_open_session",json!({"sessionId":accepted["sessionId"],"intent":"confirmed","settings":[]})).await;
        assert_eq!(opened["outcome"],"opened","{opened:?}");
        let reopened:SessionKey=serde_json::from_value(opened["session"].clone()).unwrap();
        assert_eq!(reopened,session);
        let mut replay=returned.follow(scope.clone(),Capability::AgentSessions,reopened.origin_storage_key(),None).await.unwrap();
        let PositionedItem::Snapshot{value,..}=replay.next().await.unwrap().unwrap() else {panic!("replay snapshot")};
        let replay_refs:Vec<_>=value["items"].as_array().unwrap().iter().flat_map(|item|
            item["segments"].as_array().into_iter().flatten().filter_map(|segment|segment["uri"].as_str()))
            .filter(|uri|uri.starts_with("svode-session-attachment:")).collect();
        assert!(replay_refs.contains(&refs[0].as_str()) && replay_refs.contains(&refs[1].as_str()),"{replay_refs:?}");
        let html_ref=replay_refs.iter().find(|reference|reloaded.session_attachments().resolve("project",&session,reference).ok().is_some_and(|path|path.file_name().is_some_and(|name|name=="Next.html"))).expect("retained HTML replay");
        let html_issue=json!({"session":session,"expectedParticipant":returned.hello().caller.participant_id,"reference":{"kind":"custody","reference":html_ref}});
        let web=call(&returned,scope.clone(),"content_source_session_web_issue",html_issue.clone()).await;
        let token=web["capabilityToken"].as_str().unwrap();
        let raw=call(&returned,scope.clone(),"content_source_session_web_raw",json!({"capabilityToken":token})).await;
        assert_eq!(read_content_bytes(&returned,scope.clone(),raw["capabilityToken"].as_str().unwrap()).await.unwrap(),b"<p>x</p>");
        assert!(returned.call(other_scope.clone(),"content_source_session_web_issue",object(html_issue)).await.is_err());
        let custody_path=reloaded.session_attachments().resolve("project",&session,html_ref).unwrap();
        let sibling=custody_path.parent().unwrap().join("fixture.css");fs::write(&sibling,"synthetic sibling").unwrap();
        assert!(returned.call(scope.clone(),"content_source_web_resource",object(json!({"capabilityToken":token,"relative":"fixture.css","theme":"dark","head":false}))).await.is_err());
        fs::remove_file(sibling).unwrap();
        call(&returned,scope.clone(),"content_source_revoke",json!({"capabilityToken":token})).await;
        assert!(read_content_bytes(&returned,scope.clone(),raw["capabilityToken"].as_str().unwrap()).await.is_err());

        assert_eq!(fs::read_to_string(&journal).unwrap().lines().count(),3);
        drop(replay);
        let path=reloaded.session_attachments().resolve("project",&session,&refs[1]).unwrap();
        assert_eq!(fs::read(path).unwrap(),shot);
        assert_unchanged();
        server.kill().await.unwrap();
    }).await.expect("bounded chat attachment fixture");
}

#[tokio::test(flavor = "multi_thread")]
async fn web_roots_deliver_exact_resources_without_host_listener_and_observe_ignored_changes() {
    use svode_protocol::{SignalNotification, stream::StreamEnd};
    timeout(Duration::from_secs(65),async{
        let installation=Installation::isolated();
        let fixture=tempfile::tempdir().unwrap();
        let root=fixture.path().join("host-project");let foreign=fixture.path().join("foreign");
        let child_id=make_project(&root,"Web source",Some("notes")).unwrap();make_project(&foreign,"Foreign",None);
        let reports=root.join("notes/reports");fs::create_dir_all(reports.join("data")).unwrap();
        fs::write(reports.join("entry.html"),b"<meta charset=windows-1252><p>host fragment \xe9</p>").unwrap();
        fs::write(reports.join("style.css"),"body{color:red}").unwrap();
        fs::write(reports.join("data/ignored.json"),"{\"value\":1}").unwrap();
        fs::write(reports.join(".secret"),"hidden").unwrap();
        fs::write(root.join("notes/wide.html"),"wide").unwrap();
        fs::write(root.join("notes/secret.txt"),"outside").unwrap();
        fs::write(root.join(".gitignore"),"notes/reports/data/ignored.json\n").unwrap();
        #[cfg(unix)]std::os::unix::fs::symlink(root.join("notes/secret.txt"),reports.join("linked.txt")).unwrap();
        let app=root.join("notes/dash");let public=app.join("public");fs::create_dir_all(public.join("nested")).unwrap();
        let manifest=app.join("app.yaml");
        fs::write(&manifest,"runtime:\n  type: static\n  publicRoot: public\n  entry: nested/index.html\n").unwrap();
        fs::write(public.join("nested/index.html"),"<html><script src='/main.js'></script>HOST STATIC</html>").unwrap();
        fs::write(public.join("main.js"),"export const value=1;").unwrap();
        fs::write(app.join("secret.txt"),"App owner private").unwrap();
        let skill=root.join(".agents/skills/demo");fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"),"---\nname: demo\ndescription: Hosted HTML fixture\n---\nSkill").unwrap();
        fs::write(skill.join("guide.html"),"<p>Skill HTML</p>").unwrap();
        fs::write(skill.join("guide.css"),"body{}").unwrap();
        acp::install(&installation.data,installation.config(),fixture.path(),&fixture.path().join("release-turn"));
        let host=RuntimeHost::open(installation.config()).unwrap();
        let address=register(&installation,&root,"web",&host);let other=register(&installation,&foreign,"foreign",&host);
        let scope=project_scope(&address);let child=space_scope(&address,Some(child_id.clone()));
        let mut server=installation.command(&[&root,&foreign]).stdout(Stdio::null()).spawn().unwrap();
        let first=connect(&installation,&mut server).await;let second=connect(&installation,&mut server).await;
        first.set_signal_interest(scope.clone(),Capability::ContentSource,true).await.unwrap();
        second.set_signal_interest(scope.clone(),Capability::ContentSource,true).await.unwrap();
        let issue=|kind:&str,path:&str|json!({"kind":kind,"spaceId":child_id,"targetPath":path,"itemId":null});
        let source=call(&first,scope.clone(),"content_source_web_issue",issue("html","reports/entry.html")).await;
        assert_eq!(source["entry"],"entry.html");assert!(!source.to_string().contains(root.to_str().unwrap()));assert!(source.get("viewportUrl").is_none());
        let token=source["capabilityToken"].as_str().unwrap();
        call(&first,scope.clone(),"content_source_validate",json!({"capabilityToken":token})).await;
        assert!(second.call(scope.clone(),"content_source_validate",object(json!({"capabilityToken":token}))).await.is_err());
        let prepared=|token:&str,path:&str,head:bool|json!({"capabilityToken":token,"relative":path,"theme":"dark","head":head});
        async fn prepare_resource(client:&ChannelClient,scope:RequestAddress,token:&str,path:&str,head:bool)->Value{
            client.call(scope,"content_source_web_resource",object(json!({"capabilityToken":token,"relative":path,"theme":"dark","head":head}))).await
                .unwrap_or_else(|error|panic!("web resource preparation {path:?} (head={head}): {error:?}"))
        }
        let descriptor=prepare_resource(&first,scope.clone(),token,"",true).await;
        assert_eq!(descriptor["mime"],"text/html; charset=windows-1252");assert!(descriptor["ticket"].is_null());
        async fn bytes(client:&ChannelClient,scope:RequestAddress,token:&str,path:&str)->Vec<u8>{
            let descriptor=prepare_resource(client,scope.clone(),token,path,false).await;
            let mut reader=client.open_web_resource(scope,token.into(),descriptor["ticket"].as_str().unwrap().into()).await.unwrap_or_else(|error|panic!("open web resource {path:?}: {error:?}"));
            let mut bytes=vec![];while let Some(chunk)=reader.read().await.unwrap_or_else(|error|panic!("read web resource {path:?}: {error:?}")){bytes.extend(chunk);}
            assert_eq!(bytes.len() as u64,descriptor["length"].as_u64().unwrap());bytes
        }
        let fragment=bytes(&first,scope.clone(),token,"").await;
        assert_eq!(fragment.len() as u64,descriptor["length"].as_u64().unwrap());
        assert!(String::from_utf8_lossy(&fragment).contains("data-theme=\"dark\""));assert!(fragment.contains(&0xe9));
        assert_eq!(bytes(&first,scope.clone(),token,"style.css").await,b"body{color:red}");
        for path in ["/etc/hosts","../secret.txt",".secret","linked.txt"]{
            assert!(first.call(scope.clone(),"content_source_web_resource",object(prepared(token,path,false))).await.is_err());
        }
        assert!(second.call(scope.clone(),"content_source_web_resource",object(prepared(token,"",false))).await.is_err());
        assert!(first.call(project_scope(&other),"content_source_web_resource",object(prepared(token,"",false))).await.is_err());
        let wide=call(&first,scope.clone(),"content_source_web_issue",issue("html","wide.html")).await;
        assert!(first.call(scope.clone(),"content_source_web_resource",object(prepared(wide["capabilityToken"].as_str().unwrap(),"secret.txt",false))).await.is_err());
        let static_source=call(&first,scope.clone(),"content_source_web_issue",issue("static_app","dash")).await;
        let static_token=static_source["capabilityToken"].as_str().unwrap();assert_eq!(static_source["entry"],"nested/index.html");
        assert_eq!(bytes(&first,scope.clone(),static_token,"main.js").await,b"export const value=1;");
        let static_entry=bytes(&first,scope.clone(),static_token,"").await;assert!(String::from_utf8_lossy(&static_entry).contains("HOST STATIC"));assert!(!String::from_utf8_lossy(&static_entry).contains("data-theme"));
        assert!(first.call(scope.clone(),"content_source_web_resource",object(prepared(static_token,"../secret.txt",false))).await.is_err());
        assert_eq!(call(&first,scope.clone(),"content_source_html_app_directory",json!({"spaceId":child_id,"targetPath":"dash/public/nested/index.html"})).await,"dash");
        let catalog=call(&first,child.clone(),"agent_context_get_items",json!({})).await;
        let skill_id=catalog["items"].as_array().unwrap().iter().find(|v|v["kind"]=="skill"&&v["name"]=="demo").unwrap()["id"].clone();
        let skill_request=json!({"kind":"skill_html","spaceId":child_id,"itemId":skill_id,"targetPath":"guide.html"});
        assert!(second.call(scope.clone(),"content_source_web_issue",object(skill_request.clone())).await.is_err());
        let skill_source=call(&first,scope.clone(),"content_source_web_issue",skill_request).await;let skill_token=skill_source["capabilityToken"].as_str().unwrap();
        assert_eq!(bytes(&first,scope.clone(),skill_token,"guide.css").await,b"body{}");
        // An allowed but ignored resource changes while its stream has
        // withheld all credit. No provider/Git user setup involved.
        let old=prepare_resource(&first,scope.clone(),token,"data/ignored.json",false).await;
        let old_ticket=old["ticket"].as_str().unwrap();
        let mut stalled=first.open_web_resource(scope.clone(),token.into(),old_ticket.into()).await.unwrap();
        assert!(first.open_web_resource(scope.clone(),token.into(),old_ticket.into()).await.is_err());
        tokio::time::sleep(Duration::from_millis(350)).await;
        fs::write(reports.join("data/ignored.json"),"{\"value\":22}").unwrap();
        timeout(Duration::from_secs(8),async{
            loop{if let SignalNotification::Changed{address,name,evidence}=first.next_signal().await.unwrap(){if address==scope&&name=="content:web-changed"&&evidence["capabilityToken"]==token{assert_eq!(evidence["invalid"],false);break;}}}
        }).await.expect("ignored resource watcher publishes only the issued token");
        timeout(Duration::from_secs(2),stalled.failed()).await.expect("zero-credit invalidation retires old stream");
        assert!(matches!(stalled.read().await,Err(ChannelError::StreamClosed(StreamEnd::SourceFailed))));drop(stalled);
        assert_eq!(bytes(&first,scope.clone(),token,"data/ignored.json").await,b"{\"value\":22}");
        assert!(timeout(Duration::from_millis(300),second.next_signal()).await.is_err(),"another consumer must not receive token");
        // Manifest retarget cannot expand the source to owner or a child root.
        fs::write(&manifest,"runtime:\n  type: static\n  publicRoot: .\n  entry: secret.txt\n").unwrap();
        assert!(first.call(scope.clone(),"content_source_web_resource",object(prepared(static_token,"secret.txt",true))).await.is_err());
        call(&first,scope.clone(),"content_source_revoke",json!({"capabilityToken":token})).await;
        assert!(first.call(scope.clone(),"content_source_web_resource",object(prepared(token,"",true))).await.is_err());
        // Retire an idle Skill serving by changing its catalogue proof, not its HTML/CSS bytes.
        fs::remove_file(skill.join("SKILL.md")).unwrap();
        let refreshed=call(&first,child.clone(),"agent_context_refresh_items",json!({})).await;
        assert!(!refreshed["items"].as_array().unwrap().iter().any(|v|v["kind"]=="skill"&&v["name"]=="demo"));
        timeout(Duration::from_secs(8),async{
            loop{if let SignalNotification::Changed{name,evidence,..}=first.next_signal().await.unwrap(){if name=="content:web-changed"&&evidence["capabilityToken"]==skill_token&&evidence["invalid"]==true{break;}}}
        }).await.expect("idle Skill proof invalidation");
        assert_eq!(fs::read(skill.join("guide.css")).unwrap(),b"body{}");
        assert!(first.call(scope.clone(),"content_source_web_resource",object(prepared(skill_token,"guide.css",true))).await.is_err());
        // Registration loss with the same directory bytes also revokes idle root.
        let wide_token=wide["capabilityToken"].as_str().unwrap();
        let config=svode_core::space_config::read(&root).unwrap();let mut removed=config.clone();removed.spaces=Some(vec![]);
        svode_core::space_config::write(&root,&removed).unwrap();
        timeout(Duration::from_secs(8),async{
            loop{if let SignalNotification::Changed{name,evidence,..}=first.next_signal().await.unwrap(){if name=="content:web-changed"&&evidence["capabilityToken"]==wide_token&&evidence["invalid"]==true{break;}}}
        }).await.expect("idle registered Space invalidation");
        assert_eq!(fs::read(root.join("notes/wide.html")).unwrap(),b"wide");
        svode_core::space_config::write(&root,&config).unwrap();
        assert!(first.call(scope.clone(),"content_source_web_resource",object(prepared(wide_token,"",true))).await.is_err());
        assert!(first.call(scope.clone(),"content_source_validate",object(json!({"capabilityToken":wide_token}))).await.is_err());
        first.disconnect();drop(first);
        let fresh=connect(&installation,&mut server).await;
        assert!(fresh.call(scope,"content_source_web_resource",object(prepared(skill_token,"guide.css",true))).await.is_err());
        server.kill().await.unwrap();
    }).await.expect("isolated R2 web resource owner fixture");
}

/// The export consumer requests the viewer's original content capability,
/// not the HTML viewport or a single capped playback range. Compare the
/// complete bounded transfer to the synthetic host bytes, without buffering
/// the file in the fixture either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_export_exact_original_bytes_through_real_host() {
    use std::io::{Read, Seek, SeekFrom, Write};
    use svode_protocol::range::{FULL_RESPONSE_LIMIT, RANGE_RESPONSE_LIMIT};
    timeout(Duration::from_secs(50), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("source");
        let other = fixture.path().join("other");
        let child_id = make_project(&project, "Export source", Some("notes")).unwrap();
        make_project(&other, "Other", None);
        let notes = project.join("notes");
        let total = FULL_RESPONSE_LIMIT + 2048;
        let track = notes.join("track.wav");
        let mut disk = fs::File::create(&track).unwrap();
        disk.write_all(b"RIFF\x24\x00\x00\x00WAVEfmt ").unwrap();
        disk.set_len(total).unwrap();
        for (index, offset) in (RANGE_RESPONSE_LIMIT..total)
            .step_by(RANGE_RESPONSE_LIMIT as usize)
            .enumerate()
        {
            disk.seek(SeekFrom::Start(offset)).unwrap();
            disk.write_all(&[(index + 1) as u8]).unwrap();
        }
        disk.seek(SeekFrom::Start(total - 4)).unwrap();
        disk.write_all(b"tail").unwrap();
        drop(disk);
        let html = b"<meta charset=windows-1252><a href='image.png'>original \xe9</a>";
        let pdf = b"%PDF exact original export fixture";
        let office = b"PK\x03\x04 synthetic Office source bytes";
        let mut image = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        image.extend_from_slice(&64u32.to_be_bytes());
        image.extend_from_slice(&48u32.to_be_bytes());
        image.extend_from_slice(&[8, 6, 0, 0, 0]);
        fs::write(notes.join("entry.html"), html).unwrap();
        fs::write(notes.join("document.pdf"), pdf).unwrap();
        fs::write(notes.join("report.docx"), office).unwrap();
        fs::write(notes.join("photo.png"), &image).unwrap();
        fs::write(
            notes.join("missing.pdf"),
            "version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 42\n",
        )
        .unwrap();
        let host = RuntimeHost::open(installation.config()).unwrap();
        let address = register(&installation, &project, "export", &host);
        let other_address = register(&installation, &other, "other", &host);
        let scope = project_scope(&address);
        let mut server = installation
            .command(&[&project, &other])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let first = connect(&installation, &mut server).await;
        let second = connect(&installation, &mut server).await;
        let issue =
            |kind: &str, path: &str| json!({"kind":kind,"spaceId":child_id,"targetPath":path});
        for (kind, name, expected) in [
            ("document", "entry.html", html.as_slice()),
            ("document", "document.pdf", pdf.as_slice()),
            ("document", "report.docx", office.as_slice()),
            ("image", "photo.png", image.as_slice()),
        ] {
            let descriptor = call(
                &first,
                scope.clone(),
                "content_source_issue",
                issue(kind, name),
            )
            .await;
            assert_eq!(
                read_content_bytes(
                    &first,
                    scope.clone(),
                    descriptor["capabilityToken"].as_str().unwrap()
                )
                .await
                .unwrap(),
                expected
            );
        }
        assert!(
            first
                .call(
                    scope.clone(),
                    "content_source_issue",
                    object(issue("document", "missing.pdf"))
                )
                .await
                .is_err()
        );
        let descriptor = call(
            &first,
            scope.clone(),
            "content_source_issue",
            issue("playback", "track.wav"),
        )
        .await;
        assert_eq!(descriptor["sizeBytes"], total);
        let token = descriptor["capabilityToken"].as_str().unwrap();
        assert!(
            second
                .open_range_bytes(scope.clone(), Capability::ContentSource, token.into(), 0, 1)
                .await
                .is_err()
        );
        assert!(
            first
                .open_range_bytes(
                    project_scope(&other_address),
                    Capability::ContentSource,
                    token.into(),
                    0,
                    1
                )
                .await
                .is_err()
        );
        let mut disk = fs::File::open(&track).unwrap();
        let mut offset = 0;
        while offset < total {
            let len = (total - offset).min(RANGE_RESPONSE_LIMIT);
            let mut stream = first
                .open_range_bytes(
                    scope.clone(),
                    Capability::ContentSource,
                    token.into(),
                    offset,
                    len,
                )
                .await
                .unwrap();
            assert_eq!(stream.length(), Some(len));
            let mut received = 0;
            while let Some((bytes, confirmation)) = stream.read_unconfirmed().await.unwrap() {
                let mut exact = vec![0; bytes.len()];
                disk.read_exact(&mut exact).unwrap();
                assert_eq!(bytes, exact);
                received += bytes.len() as u64;
                confirmation.confirm();
            }
            assert_eq!(received, len);
            offset += received;
        }
        assert_eq!(offset, total);
        assert_eq!(disk.read(&mut [0u8; 1]).unwrap(), 0);
        call(
            &first,
            scope.clone(),
            "content_source_validate",
            json!({"capabilityToken":token}),
        )
        .await;
        // A later copy cannot silently combine ranges of two generations.
        let replacement = notes.join("replacement.wav");
        fs::copy(&track, &replacement).unwrap();
        let mut changed = fs::OpenOptions::new()
            .write(true)
            .open(&replacement)
            .unwrap();
        changed.seek(SeekFrom::Start(total - 4)).unwrap();
        changed.write_all(b"next").unwrap();
        drop(changed);
        fs::rename(replacement, &track).unwrap();
        assert!(
            first
                .open_range_bytes(
                    scope.clone(),
                    Capability::ContentSource,
                    token.into(),
                    RANGE_RESPONSE_LIMIT,
                    1
                )
                .await
                .is_err()
        );
        assert!(
            first
                .call(
                    scope,
                    "content_source_validate",
                    object(json!({"capabilityToken":token}))
                )
                .await
                .is_err()
        );
        server.kill().await.unwrap();
    })
    .await
    .expect("bounded full original export fixture");
}

/// Two physical installations deliberately use the same provider namespace,
/// native session id and project registration. Their work and catalogue
/// identities remain distinct; one connection never substitutes the other's
/// artifact, permission, terminal or retained history.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn linked_session_sources_keep_same_native_ids_and_work_on_their_own_machine() {
    timeout(Duration::from_secs(60),async {
        let one=Installation::isolated();let two=Installation::isolated();
        let fixture=tempfile::tempdir().unwrap();
        let a=fixture.path().join("a");let b=fixture.path().join("b");
        let child=make_project(&b,"B",Some("notes")).unwrap();make_project(&a,"A",None);
        fs::write(a.join("README.md"),"A original\n").unwrap();
        fs::write(b.join("README.md"),"B original\n").unwrap();
        let fa=fixture.path().join("provider-a");let fb=fixture.path().join("provider-b");
        fs::create_dir_all(&fa).unwrap();fs::create_dir_all(&fb).unwrap();
        let release_a=fa.join("release");let release_b=fb.join("release");fs::write(&release_a,[]).unwrap();
        let agent=acp::install(&one.data,one.config(),&fa,&release_a);
        acp::install(&two.data,two.config(),&fb,&release_b);
        let config_a:Value=serde_json::from_slice(&fs::read(one.config().join("agents.json")).unwrap()).unwrap();
        let mut config_b:Value=serde_json::from_slice(&fs::read(two.config().join("agents.json")).unwrap()).unwrap();
        config_b["customAgents"][0]["id"]=config_a["customAgents"][0]["id"].clone();
        fs::write(two.config().join("agents.json"),serde_json::to_vec(&config_b).unwrap()).unwrap();
        let ha=RuntimeHost::open(one.config()).unwrap();let hb=RuntimeHost::open(two.config()).unwrap();
        let aa=register(&one,&a,"same-record",&ha);let bb=register(&two,&b,"same-record",&hb);
        let ascope=project_scope(&aa);let bscope=project_scope(&bb);let child_scope=space_scope(&bb,Some(child));
        let mut pa=one.command(&[&a]).stdout(Stdio::null()).spawn().unwrap();
        let mut pb=two.command(&[&b]).stdout(Stdio::null()).spawn().unwrap();
        let ca=connect(&one,&mut pa).await;let cb=connect(&two,&mut pb).await;
        assert_ne!(ca.hello().machine.id,cb.hello().machine.id);
        assert_ne!(ca.hello().caller.participant_id,cb.hello().caller.participant_id);
        let start=|text:&str|object(json!({"agent":agent,"settings":[],"hold":null,"mark":null,"prompt":[{"type":"text","text":text}]}));
        let sa=ca.call_keyed(space_scope(&aa,None),"agent_runtime_start_session",start("A prompt"),ca.operation_key()).await.unwrap();
        let sb=cb.call_keyed(child_scope.clone(),"agent_runtime_start_session",start("Ask for permission"),cb.operation_key()).await.unwrap();
        assert_eq!(sa["session"],sb["session"]);assert_eq!(sa["sessionId"],sb["sessionId"]);
        let key:SessionKey=serde_json::from_value(sb["session"].clone()).unwrap();
        let mut stream=cb.follow(bscope.clone(),Capability::AgentSessions,key.origin_storage_key(),None).await.unwrap();
        let mut state=snapshot(stream.next().await.unwrap().unwrap());
        while state.pending.is_none(){if let PositionedItem::Delta{value,..}=stream.next().await.unwrap().unwrap(){assert!(state.apply(&serde_json::from_value(value).unwrap()));}}
        let pending=state.pending.as_ref().unwrap().id.clone();
        assert!(ca.follow(bscope.clone(),Capability::AgentSessions,key.origin_storage_key(),None).await.is_err());
        let list_a=call(&ca,ascope.clone(),"agent_sessions_list",json!({})).await;
        let list_b=call(&cb,bscope.clone(),"agent_sessions_list",json!({})).await;
        assert_ne!(list_a["owner"],list_b["owner"]);assert_eq!(list_a["sessions"][0]["id"],list_b["sessions"][0]["id"]);
        let pin=format!("svode-remote:{}",json!([bb.machine_id,bb.project_id,format!("catalog-session:{}",cb.hello().caller.participant_id),sb["sessionId"]]));
        call(&ca,ascope.clone(),"navigation_pin",json!({"item":{"key":{"kind":"session","sessionId":pin},"title":"B session"}})).await;
        drop(stream);cb.disconnect();
        let cb=connect(&two,&mut pb).await;
        let resumed=cb.follow(bscope.clone(),Capability::AgentSessions,key.origin_storage_key(),None).await.unwrap();
        let mut resumed=resumed;state=snapshot(resumed.next().await.unwrap().unwrap());
        assert_eq!(state.pending.as_ref().unwrap().id,pending);
        assert_eq!(call(&cb,bscope.clone(),"agent_runtime_answer",json!({"session":key,"interaction":pending,"answer":{"type":"option","optionId":"allow"}})).await["outcome"],"accepted");
        while state.turn.phase!=TurnPhase::None{if let PositionedItem::Delta{value,..}=resumed.next().await.unwrap().unwrap(){assert!(state.apply(&serde_json::from_value(value).unwrap()));}}
        assert!(serde_json::to_string(&state).unwrap().contains("Permission answered."));
        let _=cb.call_keyed(bscope.clone(),"agent_runtime_prompt",object(json!({"session":key,"prompt":[{"type":"text","text":"B follow-up"}]})),cb.operation_key()).await.unwrap();
        wait_for_file(&release_b.with_extension("entered")).await;
        assert_eq!(fs::read_to_string(release_b.with_extension("entered")).unwrap(),"B follow-up");
        call(&cb,bscope.clone(),"agent_runtime_cancel",json!({"session":key})).await;
        fs::write(&release_b,[]).unwrap();
        let terminal=cb.call_keyed(child_scope,"terminal_spawn_session",object(json!({"title":"B shell","attemptId":cb.operation_key().key,"cols":80,"rows":24})),cb.operation_key()).await.unwrap();
        assert!(call(&ca,ascope.clone(),"terminal_list",json!({})).await.as_array().unwrap().is_empty());
        call(&cb,bscope.clone(),"terminal_kill",json!({"ptyId":terminal["ptyId"]})).await;
        assert_eq!(call(&ca,ascope.clone(),"navigation_read",json!({})).await["pinned"][0]["key"]["sessionId"],pin);
        assert_eq!(fs::read_to_string(a.join("README.md")).unwrap(),"A original\n");
        assert_eq!(fs::read_to_string(release_a.with_extension("entered")).unwrap(),"A prompt");
        assert_eq!(call(&ca,space_scope(&aa,None),"read_page",json!({"path":"README.md"})).await["body"],"A original\n");
        drop(resumed);pa.kill().await.unwrap();pb.kill().await.unwrap();
    }).await.expect("bounded two-machine sessions fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_credential_plan_and_verified_receipt_follow_original_owner_and_clone() {
    timeout(Duration::from_secs(70), async {
        let fixture=tempfile::Builder::new().prefix("s14-").tempdir_in("/tmp").unwrap();
        let home=fixture.path().join("home");
        fs::create_dir(&home).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home,fs::Permissions::from_mode(0o700)).unwrap();
        let config_parent=if cfg!(target_os="macos") { home.join("Library/Application Support") } else { home.join("config") };
        fs::create_dir_all(&config_parent).unwrap();
        let config=tempfile::Builder::new().prefix("svode-auth-").tempdir_in(&config_parent).unwrap();
        let data=if cfg!(target_os="macos") { config.path().to_path_buf() } else { home.join("data").join(config.path().file_name().unwrap()) };
        fs::create_dir_all(&data).unwrap();
        let origin=fixture.path().join("origin");
        make_project(&origin,"Synthetic origin",None);
        fs::write(origin.join("Note.md"),"synthetic").unwrap();
        let run_git=|args:&[&str]| Command::new("git").arg("-C").arg(&origin).args(args).env("HOME",&home).env("GIT_CONFIG_NOSYSTEM","1").env("GIT_CONFIG_GLOBAL",home.join(".gitconfig")).status().unwrap().success();
        assert!(run_git(&["add","."]));
        assert!(run_git(&["-c","user.name=Fixture","-c","user.email=fixture@invalid.test","commit","-qm","seed"]));
        let child_origin=fixture.path().join("child-origin");fs::create_dir(&child_origin).unwrap();
        fs::write(child_origin.join("Child.md"),"synthetic child").unwrap();
        let child_git=|args:&[&str]| Command::new("git").arg("-C").arg(&child_origin).args(args).env("HOME",&home).env("GIT_CONFIG_NOSYSTEM","1").env("GIT_CONFIG_GLOBAL",home.join(".gitconfig")).status().unwrap().success();
        assert!(child_git(&["init","-q"]));assert!(child_git(&["add","."]));assert!(child_git(&["-c","user.name=Fixture","-c","user.email=fixture@invalid.test","commit","-qm","seed"]));
        let real=svode_core::page::dates::detect_git_binary().unwrap();
        let bin=fixture.path().join("bin");fs::create_dir(&bin).unwrap();
        let wrapper=bin.join("git");
        // No provider connection: the fixture's one recognized HTTPS clone
        // refuses until a genuine Git store exists, then clones local bytes.
        svode_testkit::write_executable(&wrapper,format!(r#"#!/bin/sh
if [ "$3" = clone ] && [ "$6" = https://fixture.invalid/repository.git ]; then
  if [ ! -s "$HOME/.git-credentials" ]; then echo 'Authentication failed for synthetic repository' >&2; exit 128; fi
  exec '{}' "$1" "$2" "$3" "$4" "$5" 'file://{}' "$7"
fi
if [ "$3" = clone ] && [ "$6" = https://fixture.invalid/child.git ]; then
  if ! printf 'url=https://fixture.invalid/child.git\nusername=fixture-user\n\n' | (cd "$HOME" && '{}' credential fill) >/dev/null 2>&1; then echo 'Authentication failed for synthetic child' >&2; exit 128; fi
  exec '{}' "$1" "$2" "$3" "$4" "$5" 'file://{}' "$7"
fi
if [ "$3" = submodule ] && [ "$4" = add ] && [ "$7" = https://fixture.invalid/child.git ]; then
  if ! printf 'url=https://fixture.invalid/child.git\nusername=fixture-user\n\n' | (cd "$HOME" && '{}' credential fill) >/dev/null 2>&1; then echo 'Authentication failed for synthetic child' >&2; exit 128; fi
  exec '{}' "$1" "$2" -c protocol.file.allow=always "$3" "$4" "$5" "$6" 'file://{}' "$8"
fi
exec '{}' "$@"
"#,real.display(),origin.display(),real.display(),real.display(),child_origin.display(),real.display(),real.display(),child_origin.display(),real.display())).unwrap();
        let inherited=std::env::var_os("PATH").unwrap_or_default();
        let path=std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&inherited))).unwrap();
        let installation=Installation { _home:None,config,data,environment:vec![("HOME".into(),home.as_os_str().into()),("XDG_CONFIG_HOME".into(),home.join("config").into_os_string()),("XDG_DATA_HOME".into(),home.join("data").into_os_string()),("GIT_CONFIG_GLOBAL".into(),home.join(".gitconfig").into_os_string()),("GIT_CONFIG_NOSYSTEM".into(),"1".into()),("PATH".into(),path)] };
        let (mut process,local)=start_empty_demand(&installation).await;
        let device=|name:&str| DeviceIdentity{id:RuntimeHost::open(tempfile::tempdir().unwrap().path()).unwrap().identity().owner().device_id,name:name.into()};
        let a=device("First");let b=device("Second");
        let (first,_first_bridge)=open_owner_bridge(&installation,&a,Some(&local.hello().machine),SUPPORTED_GENERATIONS).await;
        let first=first.unwrap();
        first.confirm_owner_profile(&ParticipantProfile{name:"Fixture".into(),email:"fixture@invalid.test".into()}).await.unwrap();
        let (second,_second_bridge)=open_owner_bridge(&installation,&b,Some(&local.hello().machine),SUPPORTED_GENERATIONS).await;
        let second=second.unwrap();
        let target=fixture.path().join("clone");
        let url="https://fixture.invalid/repository.git";
        // Bare OS-local Interface uses the same credential owner but not a
        // paired device's profile or another connection's refusal receipt.
        let local_target=fixture.path().join("local-auth-clone");
        let local_params=json!({"targetPath":local_target,"remoteUrl":url});
        let local_attempt=json!({"url":url,"targetPath":local_target,"progressId":null});
        let refused=local.call_keyed(RequestAddress::Host,"project_clone",object(local_attempt.clone()),local.operation_key()).await.unwrap_err();
        assert!(matches!(refused,ChannelError::Operation(RuntimeError::Operation{ref code,..}) if code=="git_auth_required"));
        let local_plan=call(&local,RequestAddress::Host,"git_credential_plan_clone",local_params.clone()).await;
        assert_eq!(local_plan["machineName"],json!(local.hello().machine.name));
        let second_local=LocalControl::new(installation.config(),"local-provision-credentials").join_only().await.unwrap().unwrap();
        assert!(second_local.call(RequestAddress::Host,"git_credential_plan_clone",object(local_params.clone())).await.is_err());
        let mut local_save=local_params;local_save["planId"]=local_plan["planId"].clone();local_save["username"]=json!("fixture-user");local_save["password"]=json!("synthetic-token");
        assert!(second_local.call(RequestAddress::Host,"git_credential_save_clone",object(local_save.clone())).await.is_err());
        assert!(first.call(RequestAddress::Host,"git_credential_save_clone",object(local_save)).await.is_err());
        assert!(!local_target.exists());
        assert!(!home.join(".git-credentials").exists());
        let parameters=json!({"targetPath":target,"remoteUrl":url});
        assert!(first.call(RequestAddress::Host,"git_credential_plan_clone",object(parameters.clone())).await.is_err());
        let attempt=json!({"url":url,"targetPath":target,"progressId":null});
        let refused=first.call_keyed(RequestAddress::Host,"project_clone",object(attempt.clone()),first.operation_key()).await.unwrap_err();
        assert!(matches!(refused,ChannelError::Operation(RuntimeError::Operation{ref code,..}) if code=="git_auth_required"),"unexpected clone outcome");
        assert!(!target.exists());
        let plan=call(&first,RequestAddress::Host,"git_credential_plan_clone",parameters.clone()).await;
        assert_eq!(plan["machineName"],json!(local.hello().machine.name));
        assert_eq!(plan["storage"]["kind"],"file");
        assert_eq!(plan["storage"]["storagePath"],json!(home.canonicalize().unwrap().join(".git-credentials")));
        assert!(!home.join(".git-credentials").exists());
        let id=plan["planId"].clone();
        let mut save=parameters.clone();save["planId"]=id.clone();save["username"]=json!("fixture-user");save["password"]=json!("synthetic-token");
        assert!(second.call(RequestAddress::Host,"git_credential_save_clone",object(save.clone())).await.is_err());
        let mut foreign=save.clone();foreign["targetPath"]=json!(fixture.path().join("decoy"));
        assert!(first.call(RequestAddress::Host,"git_credential_save_clone",object(foreign)).await.is_err());
        assert!(!home.join(".git-credentials").exists());
        assert!(first.call(RequestAddress::Host,"git_credential_save_clone",object(save)).await.is_ok());
        let file=home.join(".git-credentials");
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777,0o600);
        let mut check=parameters;check["planId"]=id;
        assert_eq!(call(&second,RequestAddress::Host,"git_credential_check_clone",check.clone()).await,"unknown");
        drop(first);
        let (again,_again_bridge)=open_owner_bridge(&installation,&a,Some(&local.hello().machine),SUPPORTED_GENERATIONS).await;
        let again=again.unwrap();
        assert_eq!(call(&again,RequestAddress::Host,"git_credential_check_clone",check).await,"saved");
        let cloned=again.call_keyed(RequestAddress::Host,"project_clone",object(attempt),again.operation_key()).await.unwrap();
        assert!(cloned["id"].is_string());
        assert!(target.join("Note.md").is_file());
        assert_eq!(registry::read(installation.config()).unwrap().spaces.len(),1);
        // A new explicit local key after the known refusal may now clone
        // with the actual host credential; no unknown outcome is retried.
        let local_clone=local.call_keyed(RequestAddress::Host,"project_clone",object(local_attempt),local.operation_key()).await.unwrap();
        assert_ne!(local_clone["id"],cloned["id"]);
        assert_eq!(fs::read_to_string(local_target.join("Note.md")).unwrap(),"synthetic");
        assert_eq!(registry::read(installation.config()).unwrap().spaces.len(),2);
        // The independent child-clone portion operates in a genuine local
        // writable parent, not on the root clone's read-only file origin.
        assert!(Command::new(&real).arg("-C").arg(&target).args(["remote","remove","origin"]).env("HOME",&home).env("GIT_CONFIG_NOSYSTEM","1").env("GIT_CONFIG_GLOBAL",home.join(".gitconfig")).status().unwrap().success());
        let project=ProjectAddress{machine_id:again.hello().machine.id,project_id:cloned["id"].as_str().unwrap().into()};
        again.call_keyed(RequestAddress::Host,svode_protocol::routing::names::SELECT_OPERATION,object(json!({"kind":"registered","address":project})),again.operation_key()).await.unwrap();
        // A superproject's local helper is deliberately not inherited by the
        // newly cloned remote transport context.
        assert!(Command::new(&real).arg("-C").arg(&target).args(["config","credential.helper","!exit 99"]).env("HOME",&home).env("GIT_CONFIG_NOSYSTEM","1").env("GIT_CONFIG_GLOBAL",home.join(".gitconfig")).status().unwrap().success());
        let child_attempt=json!({"url":"https://fixture.invalid/child.git","targetPath":"child","gitType":"submodule","progressId":null});
        let scope=project_scope(&project);
        let access=call(&again,space_scope(&project,None),"repository_access_verify",json!({})).await;
        assert_eq!(access["status"],"local");
        let refused=again.call_keyed(scope.clone(),"git_clone_space",object(child_attempt.clone()),again.operation_key()).await.unwrap_err();
        assert!(matches!(refused,ChannelError::Operation(RuntimeError::Operation{ref code,..}) if code=="git_auth_required"),"unexpected child clone outcome: {refused:?}");
        let child_params=json!({"targetPath":"child","gitType":"submodule","remoteUrl":"https://fixture.invalid/child.git"});
        let child_plan=call(&again,scope.clone(),"git_credential_plan_child",child_params.clone()).await;
        assert_eq!(child_plan["storage"]["kind"],"file");
        let mut child_save=child_params;child_save["planId"]=child_plan["planId"].clone();child_save["username"]=json!("fixture-user");child_save["password"]=json!("synthetic-token");
        assert!(again.call(scope.clone(),"git_credential_save_child",object(child_save)).await.is_ok());
        again.call_keyed(scope,"git_clone_space",object(child_attempt),again.operation_key()).await.unwrap();
        assert!(target.join("child/Child.md").is_file());
        process.kill().await.unwrap();
    }).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn personal_session_file_sources_follow_exact_host_item_owner_and_generation() {
    timeout(Duration::from_secs(60), async {
        let fixture = tempfile::Builder::new().prefix("svode-session-html-").tempdir().unwrap();
        // The broad HTML observation includes the installation's parent.
        // Concurrent tests may write other installations there; keep that
        // root isolated so only this scenario can revise its resources.
        let home_a = tempfile::Builder::new().prefix("swh-a-").tempdir_in("/tmp").unwrap();
        let home_b = tempfile::Builder::new().prefix("swh-b-").tempdir_in("/tmp").unwrap();
        let one = Installation::isolated_in(home_a.path());
        let two = Installation::isolated_in(home_b.path());
        let make = |name: &str, installation: &Installation, bytes: &[u8]| {
            let base = fixture.path().join(name);
            fs::create_dir_all(base.join("outside")).unwrap();
            let project=base.join("project");
            make_project(&project,name,Some("child"));
            fs::write(project.join("Inside.pdf"),b"%PDF owned project").unwrap();
            let outside=base.join("outside");
            fs::write(outside.join("Report.pdf#final.pdf"),bytes).unwrap();
            fs::write(outside.join("Report.pdf"),b"%PDF decoy same prefix").unwrap();
            fs::write(outside.join("ready.html"),format!("<html><link rel='stylesheet' href='nested/style.css'>HOST {name}</html>")).unwrap();
            fs::create_dir_all(outside.join("nested")).unwrap();
            fs::write(outside.join("nested/style.css"),format!("/* {name} */")).unwrap();
            fs::write(outside.join("nested/large.css"),vec![b'x';4*1024*1024]).unwrap();
            fs::create_dir_all(outside.join(".hidden")).unwrap();
            fs::write(outside.join(".hidden/hidden.html"),"<p>hidden</p>").unwrap();
            #[cfg(unix)] std::os::unix::fs::symlink(outside.join("ready.html"),outside.join("alias.html")).unwrap();
            #[cfg(unix)] std::os::unix::fs::symlink(project.join("Inside.pdf"),outside.join("linked.pdf")).unwrap();
            let large=outside.join("large.html");fs::write(&large,b"<html>").unwrap();fs::OpenOptions::new().write(true).open(large).unwrap().set_len(svode_runtime::content_source::html_encoding::HTML_DOCUMENT_LIMIT+1).unwrap();
            fs::write(project.join("index.html"),"<p>Project root</p>").unwrap();
            fs::write(project.join("secret.css"),"private").unwrap();
            fs::write(project.join("child/index.html"),"<p>Space root</p>").unwrap();
            fs::write(project.join("child/secret.css"),"private child").unwrap();
            fs::create_dir_all(project.join("app/public")).unwrap();
            fs::write(project.join("app/app.yaml"),"runtime:\n  type: static\n  publicRoot: public\n  entry: index.html\n").unwrap();
            fs::write(project.join("app/public/index.html"),"<p>App</p>").unwrap();
            // A synthetic file outside the registered project, in the same
            // narrow directory as the private runtime config child.
            let config_entry=installation.config().parent().unwrap().join(format!("{}.html",installation.id().to_string_lossy()));
            fs::write(&config_entry,"<p>Config boundary fixture</p>").unwrap();
            fs::write(installation.config().join("fixture-private.css"),"private config").unwrap();
            fs::write(base.join("config-boundary-path.txt"),url::Url::from_file_path(&config_entry).unwrap().as_str()).unwrap();
            fs::write(outside.join("lfs.pdf"),format!("version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1024\n","a".repeat(64))).unwrap();
            let track=outside.join("track.wav");
            fs::write(&track,b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x40\x1f\x00\x00\x80\x3e\x00\x00\x02\x00\x10\x00data\x04\x00\x00\x00abcd").unwrap();
            fs::OpenOptions::new().write(true).open(&track).unwrap().set_len(4*1024*1024).unwrap();
            let agent=acp::install(&installation.data,installation.config(),&base,&base.join("unused-release"));
            svode_testkit::write_executable(&base.join("test-acp"),include_str!("fixtures/session-source-agent.py")).unwrap();
            (project,outside,agent)
        };
        let (a, ao, agent) = make("A",&one,b"%PDF machine A");
        let (b, bo, _) = make("B",&two,b"%PDF machine B");
        let foreign=fixture.path().join("foreign");make_project(&foreign,"Foreign",None);
        let config_a:Value=serde_json::from_slice(&fs::read(one.config().join("agents.json")).unwrap()).unwrap();
        let mut config_b:Value=serde_json::from_slice(&fs::read(two.config().join("agents.json")).unwrap()).unwrap();
        config_b["customAgents"][0]["id"]=config_a["customAgents"][0]["id"].clone();
        fs::write(two.config().join("agents.json"),serde_json::to_vec(&config_b).unwrap()).unwrap();
        let ha=RuntimeHost::open(one.config()).unwrap();let hb=RuntimeHost::open(two.config()).unwrap();
        let aa=register(&one,&a,"same-record",&ha);let bb=register(&two,&b,"same-record",&hb);
        let foreign_address=register(&two,&foreign,"foreign",&hb);
        let mut pa=one.command(&[&a]).stdout(Stdio::null()).spawn().unwrap();
        let mut pb=two.command(&[&b,&foreign]).stdout(Stdio::null()).spawn().unwrap();
        let ca=connect(&one,&mut pa).await;let cb=connect(&two,&mut pb).await;
        let ascope=project_scope(&aa);let bscope=project_scope(&bb);
        let sa=ca.call_keyed(space_scope(&aa,None),"agent_runtime_start_session",object(json!({"agent":agent,"settings":[],"hold":null,"mark":null,"prompt":[{"type":"text","text":"Show fixture"},{"type":"file","path":"Inside.pdf","name":"Inside.pdf"}]})),ca.operation_key()).await.unwrap();
        let sb=cb.call_keyed(space_scope(&bb,None),"agent_runtime_start_session",object(json!({"agent":agent,"settings":[],"hold":null,"mark":null,"prompt":[{"type":"text","text":"Show fixture"},{"type":"file","path":"Inside.pdf","name":"Inside.pdf"}]})),cb.operation_key()).await.unwrap();
        assert_eq!(sa["session"],sb["session"]);
        let key:SessionKey=serde_json::from_value(sa["session"].clone()).unwrap();
        let mut streams=(ca.follow(ascope.clone(),Capability::AgentSessions,key.origin_storage_key(),None).await.unwrap(),cb.follow(bscope.clone(),Capability::AgentSessions,key.origin_storage_key(),None).await.unwrap());
        async fn complete(stream: &mut svode_runtime::channel::PositionedStream<'_>) -> svode_agents::activity::SessionSnapshot {
            let mut state=snapshot(stream.next().await.unwrap().unwrap());
            while state.turn.phase!=TurnPhase::None || !state.items.iter().any(|item|item.summary.contains("Document")) {
                if let PositionedItem::Delta{value,..}=stream.next().await.unwrap().unwrap(){assert!(state.apply(&serde_json::from_value(value).unwrap()));}
            }
            state
        }
        let ia=complete(&mut streams.0).await; let ib=complete(&mut streams.1).await;
        let item=|state:&svode_agents::activity::SessionSnapshot| state.items.iter().find(|item|item.summary.contains("Document")).unwrap().id.clone();
        let issue=|state:&svode_agents::activity::SessionSnapshot, client:&ChannelClient,literal:&str| json!({"session":key,"expectedParticipant":client.hello().caller.participant_id,"reference":{"kind":"activity","item":{"itemId":item(state),"selector":{"kind":"text","syntax":"link","literal":literal}}}});
        let ra=issue(&ia,&ca,"../outside/Report.pdf%23final.pdf");let rb=issue(&ib,&cb,"../outside/Report.pdf%23final.pdf");
        let da=call(&ca,ascope.clone(),"content_source_session_issue",ra.clone()).await;
        let db=call(&cb,bscope.clone(),"content_source_session_issue",rb.clone()).await;
        assert_eq!(db["displayName"],"Report.pdf#final.pdf");
        assert!(db["sourcePath"].is_null() && db["sourceSpaceRelative"].is_null());
        assert_eq!(read_content_bytes(&ca,ascope.clone(),da["capabilityToken"].as_str().unwrap()).await.unwrap(),b"%PDF machine A");
        let token=db["capabilityToken"].as_str().unwrap();
        assert_eq!(read_content_bytes(&cb,bscope.clone(),token).await.unwrap(),b"%PDF machine B");
        assert!(ca.open_bytes(ascope.clone(),Capability::ContentSource,token.into()).await.is_err());
        assert!(cb.call(project_scope(&foreign_address),"content_source_session_issue",object(rb.clone())).await.is_err());
        assert!(ca.call(ascope.clone(),"content_source_session_issue",object(rb.clone())).await.is_err());
        let mut wrong=rb.clone();wrong["reference"]["item"]["itemId"]=json!("unissued");
        assert!(cb.call(bscope.clone(),"content_source_session_issue",object(wrong)).await.is_err());
        let mut wrong=rb.clone();wrong["session"]["sessionId"]=json!("unrelated");
        assert!(cb.call(bscope.clone(),"content_source_session_issue",object(wrong)).await.is_err());
        assert!(cb.call(bscope.clone(),"content_source_session_issue",object(issue(&ib,&cb,"../outside/Report.pdf"))).await.is_err());
        let (tool, location)=ib.items.iter().find_map(|item| {
            let svode_agents::activity::ItemKind::ToolCall{locations,..}=&item.kind else{return None};
            locations.iter().find(|location|Path::new(&location.path).canonicalize().ok()==bo.join("Report.pdf").canonicalize().ok()).map(|location|(item,location.path.clone()))
        }).unwrap_or_else(||panic!("actual tool location missing: {:?}",ib.items));
        let located=call(&cb,bscope.clone(),"content_source_session_issue",json!({"session":key,"expectedParticipant":cb.hello().caller.participant_id,"reference":{"kind":"activity","item":{"itemId":tool.id,"selector":{"kind":"tool_location","path":location}}}})).await;
        assert_eq!(read_content_bytes(&cb,bscope.clone(),located["capabilityToken"].as_str().unwrap()).await.unwrap(),b"%PDF decoy same prefix");
        let (user, uri)=ib.items.iter().find_map(|item|{
            let svode_agents::activity::ItemKind::UserMessage{segments}=&item.kind else{return None};
            segments.iter().find_map(|segment|if let svode_agents::activity::MessageSegment::Link{uri,..}=segment{Some((item,uri))}else{None})
        }).expect("structured user attachment");
        let user_file=call(&cb,bscope.clone(),"content_source_session_issue",json!({"session":key,"expectedParticipant":cb.hello().caller.participant_id,"reference":{"kind":"activity","item":{"itemId":user.id,"selector":{"kind":"user_link","uri":uri}}}})).await;
        assert_eq!(read_content_bytes(&cb,bscope.clone(),user_file["capabilityToken"].as_str().unwrap()).await.unwrap(),b"%PDF owned project");

        let track=call(&cb,bscope.clone(),"content_source_session_issue",issue(&ib,&cb,"../outside/track.wav")).await;
        let track_token=track["capabilityToken"].as_str().unwrap();
        assert_eq!(track["family"],"audio");
        assert_eq!(read_content_range(&cb,bscope.clone(),track_token,0,12).await.unwrap(),b"RIFF\x24\x00\x00\x00WAVE");
        let mut stalled=cb.open_range_bytes(bscope.clone(),Capability::ContentSource,track_token.into(),0,4*1024*1024).await.unwrap();
        let replacement=bo.join("new.wav");
        fs::copy(bo.join("track.wav"),&replacement).unwrap();
        fs::rename(replacement,bo.join("track.wav")).unwrap();
        // No extra credit while the source changes; the host releases the
        // transfer rather than waiting for a reader of the stale generation.
        tokio::time::sleep(Duration::from_millis(450)).await;
        timeout(Duration::from_secs(3),async {
            loop { match stalled.read().await {
                Err(ChannelError::StreamClosed(svode_protocol::stream::StreamEnd::SourceFailed))=>break,
                Ok(Some(_))=>{}, other=>panic!("stale session stream completed: {other:?}")
            }}
        }).await.expect("zero-credit session replacement");
        assert!(cb.open_range_bytes(bscope.clone(),Capability::ContentSource,track_token.into(),0,1).await.is_err());
        drop(stalled);

        for literal in ["../outside/ready.html","../outside/missing.pdf","../outside/lfs.pdf"] {
            assert!(cb.call(bscope.clone(),"content_source_session_issue",object(issue(&ib,&cb,literal))).await.is_err(),"{literal}");
        }
        // Session HTML uses the same proof as ordinary files, but a separate
        // isolated web origin. Raw bytes can only borrow that web revision.
        let open_html=|state:&svode_agents::activity::SessionSnapshot,client:&ChannelClient,literal:&str| issue(state,client,literal);
        let wa=call(&ca,ascope.clone(),"content_source_session_web_issue",open_html(&ia,&ca,"../outside/ready.html")).await;
        let wb=call(&cb,bscope.clone(),"content_source_session_web_issue",open_html(&ib,&cb,"../outside/ready.html")).await;
        let wt=wb["capabilityToken"].as_str().unwrap();let at=wa["capabilityToken"].as_str().unwrap();
        assert_ne!(wt,at);assert_eq!(wb["entry"],"ready.html");assert!(wb.get("viewportUrl").is_none());
        let raw=|token:&str|json!({"capabilityToken":token});
        let raw_a=call(&ca,ascope.clone(),"content_source_session_web_raw",raw(at)).await;
        let raw_b=call(&cb,bscope.clone(),"content_source_session_web_raw",raw(wt)).await;
        let bt=raw_b["capabilityToken"].as_str().unwrap();
        assert_eq!(raw_b["format"],"html");assert_eq!(raw_b["displayName"],"ready.html");
        assert_eq!(read_content_bytes(&ca,ascope.clone(),raw_a["capabilityToken"].as_str().unwrap()).await.unwrap(),fs::read(ao.join("ready.html")).unwrap());
        assert_eq!(read_content_bytes(&cb,bscope.clone(),bt).await.unwrap(),fs::read(bo.join("ready.html")).unwrap());
        assert!(ca.call(ascope.clone(),"content_source_session_web_raw",object(raw(wt))).await.is_err());
        assert!(cb.call(bscope.clone(),"content_source_session_web_raw",object(raw(bt))).await.is_err());
        assert!(cb.call(project_scope(&foreign_address),"content_source_session_web_issue",object(open_html(&ib,&cb,"../outside/ready.html"))).await.is_err());
        assert!(ca.call(ascope.clone(),"content_source_session_web_issue",object(open_html(&ib,&cb,"../outside/ready.html"))).await.is_err());
        let mut wrong=open_html(&ib,&cb,"../outside/ready.html");wrong["reference"]["item"]["itemId"]=json!("missing-item");
        assert!(cb.call(bscope.clone(),"content_source_session_web_issue",object(wrong)).await.is_err());
        let mut wrong=open_html(&ib,&cb,"../outside/ready.html");wrong["session"]["sessionId"]=json!("foreign-session");
        assert!(cb.call(bscope.clone(),"content_source_session_web_issue",object(wrong)).await.is_err());
        let resource=|token:&str,path:&str,head:bool|json!({"capabilityToken":token,"relative":path,"theme":"dark","head":head});
        async fn html_bytes(c:&ChannelClient,scope:RequestAddress,token:&str,path:&str)->Vec<u8>{
            let d=call(c,scope.clone(),"content_source_web_resource",json!({"capabilityToken":token,"relative":path,"theme":"dark","head":false})).await;
            let mut stream=c.open_web_resource(scope,token.into(),d["ticket"].as_str().unwrap().into()).await.unwrap();let mut bytes=vec![];
            while let Some(block)=stream.read().await.unwrap(){bytes.extend(block);}bytes
        }
        let served=String::from_utf8(html_bytes(&cb,bscope.clone(),wt,"").await).unwrap();assert!(served.contains("HOST B")&&served.contains("data-theme=\"dark\""));
        assert_eq!(html_bytes(&cb,bscope.clone(),wt,"nested/style.css").await,b"/* B */");
        for denied in [".hidden/hidden.html","../Report.pdf","linked.pdf"] {
            assert!(cb.call(bscope.clone(),"content_source_web_resource",object(resource(wt,denied,false))).await.is_err(),"{denied}");
        }
        for literal in ["index.html","child/index.html"] {
            let broad=call(&cb,bscope.clone(),"content_source_session_web_issue",open_html(&ib,&cb,literal)).await;
            assert!(cb.call(bscope.clone(),"content_source_web_resource",object(resource(broad["capabilityToken"].as_str().unwrap(),"secret.css",false))).await.is_err());
        }
        for literal in ["../outside/alias.html","../outside/large.html"] {
            assert!(cb.call(bscope.clone(),"content_source_session_web_issue",object(open_html(&ib,&cb,literal))).await.is_err(),"{literal}");
        }
        assert_eq!(call(&cb,bscope.clone(),"content_source_session_html_preview",open_html(&ib,&cb,"../outside/ready.html")).await,true);
        for literal in ["../outside/.hidden/hidden.html","app/public/index.html"] {
            assert_eq!(call(&cb,bscope.clone(),"content_source_session_html_preview",open_html(&ib,&cb,literal)).await,false);
        }
        let config_literal=fs::read_to_string(b.parent().unwrap().join("config-boundary-path.txt")).unwrap();
        let config_web=call(&cb,bscope.clone(),"content_source_session_web_issue",open_html(&ib,&cb,&config_literal)).await;
        let config_token=config_web["capabilityToken"].as_str().unwrap();
        let private=format!("{}/fixture-private.css",two.id().to_string_lossy());
        assert!(cb.call(bscope.clone(),"content_source_web_resource",object(resource(config_token,&private,false))).await.is_err());
        let config_raw=call(&cb,bscope.clone(),"content_source_session_web_raw",raw(config_token)).await;
        fs::write(two.config().join("fixture-private.css"),"private config changed").unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(cb.call(bscope.clone(),"content_source_validate",object(raw(config_raw["capabilityToken"].as_str().unwrap()))).await.is_ok(),"denied resource does not invalidate admitted document");
        // A second opening has independent token/root lifetime.
        let another=call(&cb,bscope.clone(),"content_source_session_web_issue",open_html(&ib,&cb,"../outside/ready.html")).await;
        let other=another["capabilityToken"].as_str().unwrap();assert_ne!(other,wt);
        let prepared=call(&cb,bscope.clone(),"content_source_web_resource",resource(wt,"nested/large.css",false)).await;
        let mut stalled=cb.open_web_resource(bscope.clone(),wt.into(),prepared["ticket"].as_str().unwrap().into()).await.unwrap();
        fs::write(bo.join("ready.html"),"<html>HOST B changed</html>").unwrap();
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(cb.call(bscope.clone(),"content_source_validate",object(raw(bt))).await.is_err());
        timeout(Duration::from_secs(3),async{loop{match stalled.read().await{Err(ChannelError::StreamClosed(_))=>break,Ok(Some(_))=>{},other=>panic!("stale web stream: {other:?}")}}}).await.unwrap();
        let changed=call(&cb,bscope.clone(),"content_source_session_web_raw",raw(wt)).await;
        assert_eq!(read_content_bytes(&cb,bscope.clone(),changed["capabilityToken"].as_str().unwrap()).await.unwrap(),b"<html>HOST B changed</html>");
        call(&cb,bscope.clone(),"content_source_revoke",raw(wt)).await;
        assert!(cb.call(bscope.clone(),"content_source_session_web_raw",object(raw(wt))).await.is_err());
        assert!(read_content_bytes(&cb,bscope.clone(),changed["capabilityToken"].as_str().unwrap()).await.is_err());
        assert!(html_bytes(&cb,bscope.clone(),other,"").await.starts_with(b"<html"));
        for (project,installation) in [(&a,&one),(&b,&two)] {
            let literal=fs::read_to_string(project.parent().unwrap().join("config-boundary-path.txt")).unwrap();
            let entry=url::Url::parse(&literal).unwrap().to_file_path().unwrap();
            assert!(entry.starts_with(installation.config().parent().unwrap()));fs::remove_file(entry).unwrap();
        }
        fs::write(bo.join("new.pdf"),b"%PDF changed").unwrap();fs::rename(bo.join("new.pdf"),bo.join("Report.pdf#final.pdf")).unwrap();
        assert!(cb.call(bscope.clone(),"content_source_validate",object(json!({"capabilityToken":token}))).await.is_err());
        assert!(read_content_bytes(&cb,bscope.clone(),token).await.is_err());
        let fresh=call(&cb,bscope.clone(),"content_source_session_issue",issue(&ib,&cb,"../outside/track.wav")).await;
        let fresh=fresh["capabilityToken"].as_str().unwrap();
        call(&cb,bscope.clone(),"content_source_revoke",json!({"capabilityToken":fresh})).await;
        assert!(cb.open_range_bytes(bscope.clone(),Capability::ContentSource,fresh.into(),0,1).await.is_err());
        assert_eq!(fs::read(ao.join("Report.pdf#final.pdf")).unwrap(),b"%PDF machine A");
        // A pre-origin historical session still needs its exact personal
        // catalogue row and unambiguous registered cwd, not just a SessionKey.
        // Simulate that legacy state using only this isolated installation.
        let bound=one.config().join("session-origins")
            .join(ca.hello().machine.id.to_string())
            .join(ca.hello().caller.participant_id.to_string()).join("bound");
        let records:Vec<_>=fs::read_dir(bound).unwrap().map(|entry|entry.unwrap().path()).collect();
        assert_eq!(records.len(),1);
        fs::rename(&records[0],fixture.path().join("fixture-origin-record")).unwrap();
        let prior=da["capabilityToken"].as_str().unwrap();
        assert!(ca.call(ascope.clone(),"content_source_validate",object(json!({"capabilityToken":prior}))).await.is_err());
        let legacy=call(&ca,ascope.clone(),"content_source_session_issue",ra).await;
        assert_eq!(read_content_bytes(&ca,ascope.clone(),legacy["capabilityToken"].as_str().unwrap()).await.unwrap(),b"%PDF machine A");
        drop(streams);pa.kill().await.unwrap();pb.kill().await.unwrap();
    }).await.expect("bounded personal session source fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn queue_server_advances_one_work_at_a_time_without_clients() {
    timeout(Duration::from_secs(60), exercise_queue())
        .await
        .expect("queue process budget");
}

async fn exercise_queue() {
    let installation = Installation::isolated();
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let project = root.join("project");
    make_project(&project, "Queue", None);
    let agent = acp::install(&installation.data, installation.config(), root, root);
    svode_testkit::write_executable(
        &root.join("test-acp"),
        include_str!("fixtures/queue-agent.py"),
    )
    .unwrap();
    let host = RuntimeHost::open(installation.config()).unwrap();
    let address = register(&installation, &project, "queue", &host);
    let scope = project_scope(&address);
    let mut server = installation
        .command(&[&project])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let first = connect(&installation, &mut server).await;
    let second = connect(&installation, &mut server).await;
    let started = first
        .call_keyed(
            space_scope(&address, None),
            "agent_runtime_start_session",
            object(
                json!({"agent":agent,"settings":[],"prompt":[{"type":"text","text":"initial"}]}),
            ),
            first.operation_key(),
        )
        .await
        .unwrap();
    let key: SessionKey = serde_json::from_value(started["session"].clone()).unwrap();
    let turn = started["turnId"].clone();
    let release = |n, reason: &str| {
        fs::write(root.join("release"), reason).unwrap();
        fs::rename(root.join("release"), root.join(format!("release-{n}"))).unwrap();
    };
    let entered = |n| root.join(format!("turn-{n}"));
    wait_for_file(&entered(1)).await;
    let mut stream = first
        .follow(
            scope.clone(),
            Capability::AgentSessions,
            format!("queue:{}", key.origin_storage_key()),
            None,
        )
        .await
        .unwrap();
    assert!(
        matches!(stream.next().await.unwrap(),Some(PositionedItem::Snapshot{value,..}) if value["rows"]==json!([]))
    );
    let op = |action: Value| json!({"session":key,"request":{"operation":first.operation_key().key,"expectedTurn":turn,"action":action}});
    let enqueue = |text: &str| {
        op(json!({"kind":"enqueue","message":{"parts":[{"type":"text","text":text}]}}))
    };
    use self::send_queue as send;
    let a = enqueue("A");
    let row = a["request"]["operation"].clone();
    for (client, message) in [
        (&first, a.clone()),
        (&second, a),
        (&second, enqueue("B")),
        (&first, enqueue("C")),
    ] {
        let reply = send(client, &scope, message).await.unwrap();
        assert_eq!(reply["applied"], true, "{reply:?}");
    }
    let edit = send(
        &second,
        &scope,
        op(json!({"kind":"edit","row":row,"version":1})),
    )
    .await
    .unwrap();
    assert_eq!(edit["snapshot"]["rows"].as_array().unwrap().len(), 3);
    assert_eq!(edit["snapshot"]["rows"][0]["editing"], true);
    assert_eq!(
        send(
            &first,
            &scope,
            op(json!({"kind":"cancel_edit","row":row,"version":2}))
        )
        .await
        .unwrap()["applied"],
        false
    );
    assert!(matches!(
        stream.next().await.unwrap(),
        Some(PositionedItem::Delta { .. })
    ));
    drop(stream);
    release(1, "end_turn");

    async fn works(client: &ChannelClient) -> Vec<u64> {
        let status: LifecycleStatus = serde_json::from_value(
            call(client, RequestAddress::Host, STATUS_OPERATION, json!({})).await,
        )
        .unwrap();
        status
            .work
            .iter()
            .filter(|w| matches!(w.work, Work::AgentTurn { .. }))
            .map(|w| w.id)
            .collect()
    }
    while !works(&second).await.is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!entered(2).exists());
    let save = json!({"session":key,"request":{"operation":second.operation_key().key,"expectedTurn":null,"action":{"kind":"save","row":row,"version":2,"message":{"parts":[{"type":"text","text":"edited A"}]}}}});
    assert_eq!(send(&second, &scope, save).await.unwrap()["applied"], true);
    drop(first);
    drop(second);
    let mut ids = std::collections::HashSet::new();
    for (n, text) in [(2, "edited A"), (3, "B"), (4, "C")] {
        wait_for_file(&entered(n)).await;
        assert_eq!(fs::read_to_string(entered(n)).unwrap(), text);
        let client = connect(&installation, &mut server).await;
        let work = works(&client).await;
        assert_eq!(work.len(), 1);
        assert!(ids.insert(work[0]));
        let snapshot = call(
            &client,
            scope.clone(),
            "agent_runtime_queue_snapshot",
            json!({"session":key}),
        )
        .await;
        assert_eq!(snapshot["rows"].as_array().unwrap().len(), 4 - n);
        drop(client);
        release(n, "end_turn");
    }
    let client = connect(&installation, &mut server).await;
    async fn idle(client: &ChannelClient) {
        while !works(client).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let request = |turn: Value, action: Value| json!({"session":key,"request":{"operation":client.operation_key().key,"expectedTurn":turn,"action":action}});
    let next = |turn: Value| {
        request(
            turn,
            json!({"kind":"enqueue","message":{"parts":[{"type":"text","text":"waiting"}]}}),
        )
    };
    let manual = || {
        client.call_keyed(
            scope.clone(),
            "agent_runtime_prompt",
            object(json!({"session":key,"prompt":[{"type":"text","text":"manual"}]})),
            client.operation_key(),
        )
    };
    let read = || {
        call(
            &client,
            scope.clone(),
            "agent_runtime_queue_snapshot",
            json!({"session":key}),
        )
    };
    idle(&client).await;
    assert!(!entered(5).exists());
    assert_eq!(
        send(&client, &scope, next(turn.clone())).await.unwrap()["applied"],
        false
    );
    let fifth = manual().await.unwrap();
    wait_for_file(&entered(5)).await;
    let editor = connect(&installation, &mut server).await;
    let pending = next(fifth.clone());
    let row = pending["request"]["operation"].clone();
    assert_eq!(
        send(&client, &scope, pending).await.unwrap()["applied"],
        true
    );
    assert_eq!(
        send(
            &editor,
            &scope,
            request(fifth.clone(), json!({"kind":"edit","row":row,"version":1}))
        )
        .await
        .unwrap()["applied"],
        true
    );
    drop(editor);
    while read().await["paused"]["kind"] != "editor_lost" {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    release(5, "end_turn");
    idle(&client).await;
    assert!(!entered(6).exists());
    let sixth = manual().await.unwrap();
    wait_for_file(&entered(6)).await;
    let paused = read().await;
    assert_eq!(paused["paused"]["kind"], "editor_lost");
    let resume = |expected: Value, paused: &Value| {
        request(
            expected,
            json!({"kind":"resume","revision":paused["revision"]}),
        )
    };
    assert_eq!(
        send(&client, &scope, resume(sixth.clone(), &paused))
            .await
            .unwrap()["applied"],
        true
    );
    assert_eq!(
        send(&client, &scope, request(fifth, json!({"kind":"stop"})))
            .await
            .unwrap()["applied"],
        false
    );
    assert_eq!(
        send(&client, &scope, request(sixth, json!({"kind":"stop"})))
            .await
            .unwrap()["applied"],
        true
    );
    release(6, "end_turn");
    idle(&client).await;
    assert_eq!(read().await["paused"]["kind"], "stopped");
    assert!(!entered(7).exists());
    manual().await.unwrap();
    wait_for_file(&entered(7)).await;
    release(7, "end_turn");
    idle(&client).await;
    let paused = read().await;
    assert_eq!(paused["paused"]["kind"], "stopped");
    assert!(!entered(8).exists());
    let resume = resume(Value::Null, &paused);
    for _ in 0..2 {
        assert_eq!(
            send(&client, &scope, resume.clone()).await.unwrap()["applied"],
            true
        );
    }
    wait_for_file(&entered(8)).await;
    assert_eq!(fs::read_to_string(entered(8)).unwrap(), "waiting");
    release(8, "end_turn");
    idle(&client).await;
    assert_eq!(read().await["rows"], json!([]));
    assert!(!entered(9).exists());
    let ninth = manual().await.unwrap();
    wait_for_file(&entered(9)).await;
    assert_eq!(
        send(&client, &scope, next(ninth.clone())).await.unwrap()["applied"],
        true
    );
    let mut activity = client
        .follow(
            scope.clone(),
            Capability::AgentSessions,
            key.origin_storage_key(),
            None,
        )
        .await
        .unwrap();
    let mut state = snapshot(activity.next().await.unwrap().unwrap());
    release(9, "permission");
    while state.pending.is_none() {
        if let PositionedItem::Delta { value, .. } = activity.next().await.unwrap().unwrap() {
            assert!(state.apply(&serde_json::from_value(value).unwrap()));
        }
    }
    assert_eq!(
        send(&client, &scope, next(ninth.clone())).await.unwrap()["applied"],
        false
    );
    assert_eq!(read().await["waitingFor"], ninth);
    assert!(!entered(10).exists());
    let pending = state.pending.unwrap().id;
    let answer = call(
        &client,
        scope.clone(),
        "agent_runtime_answer",
        json!({"session":key,"interaction":pending,"answer":{"type":"option","optionId":"allow"}}),
    )
    .await;
    assert_eq!(answer["outcome"], "accepted");
    drop(activity);
    wait_for_file(&entered(10)).await;
    let mut activity = client
        .follow(
            scope.clone(),
            Capability::AgentSessions,
            key.origin_storage_key(),
            None,
        )
        .await
        .unwrap();
    let current = snapshot(activity.next().await.unwrap().unwrap());
    drop(activity);
    let tenth = json!(current.turn.turn_id.unwrap());
    assert_eq!(
        send(&client, &scope, next(tenth)).await.unwrap()["applied"],
        true
    );
    release(10, "refusal");
    idle(&client).await;
    let paused = loop {
        let q = read().await;
        if !q["paused"].is_null() {
            break q;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(paused["paused"]["reason"], "refusal");
    assert_eq!(paused["rows"].as_array().unwrap().len(), 1);
    let remove = |version| {
        request(
            Value::Null,
            json!({"kind":"remove","row":paused["rows"][0]["id"],"version":version}),
        )
    };
    assert_eq!(
        send(&client, &scope, remove(2)).await.unwrap()["applied"],
        false
    );
    assert_eq!(
        send(&client, &scope, remove(1)).await.unwrap()["applied"],
        true
    );
    assert_eq!(read().await["paused"], Value::Null);
    assert!(!entered(11).exists());
    let eleventh = manual().await.unwrap();
    wait_for_file(&entered(11)).await;
    let uploader = connect(&installation, &mut server).await;
    let attempt = uploader.operation_key().key;
    let text = "private queued file message";
    let parts = json!([{"type":"text","text":text},{"type":"device","slot":0,"name":"lost.txt"}]);
    let intent = json!({"target":{"kind":"existing","session":key},"parts":parts,"files":[{"name":"lost.txt","sizeBytes":3}],"settings":[]});
    let prepared = call(
        &uploader,
        scope.clone(),
        "session_attachments_prepare",
        json!({"attempt":attempt,"intent":intent}),
    )
    .await;
    uploader
        .upload_bytes(
            scope.clone(),
            Capability::SessionAttachments,
            prepared["uploadTokens"][0].as_str().unwrap().into(),
            std::io::Cursor::new(b"abc"),
            3,
            std::future::pending(),
        )
        .await
        .unwrap();
    let staged = installation
        .config()
        .join("session-attachments")
        .join(host.identity().machine.id.to_string())
        .join(host.identity().owner().participant_id.to_string())
        .join(attempt.to_string());
    let file = staged.join("files/0/lost.txt");
    let payload = request(
        eleventh.clone(),
        json!({"kind":"enqueue","message":{"attempt":attempt,"parts":parts}}),
    );
    assert_eq!(
        send(&uploader, &scope, payload).await.unwrap()["applied"],
        true
    );
    drop(uploader);
    assert!(
        !fs::read_to_string(staged.join("manifest.json"))
            .unwrap()
            .contains(text)
    );
    fs::remove_file(file).unwrap();
    let lost = read().await;
    let replacement = request(
        eleventh,
        json!({"kind":"send","mode":"replace","source":{"kind":"row","row":lost["rows"][0]["id"],"version":1}}),
    );
    assert_eq!(
        send(&client, &scope, replacement).await.unwrap()["reason"]["kind"],
        "send_failed"
    );
    release(11, "end_turn");
    idle(&client).await;
    assert!(!root.join("cancel-11").exists());
    let failed = loop {
        let q = read().await;
        if !q["paused"].is_null() {
            break q;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(failed["paused"]["kind"], "send_failed");
    assert_eq!(failed["rows"][0]["message"]["parts"], parts);
    assert!(!entered(12).exists());
    assert!(works(&client).await.is_empty());
    call(
        &client,
        scope.clone(),
        "agent_runtime_release_session",
        json!({"session":key}),
    )
    .await;
    let rejected = request(
        Value::Null,
        json!({"kind":"resume","revision":failed["revision"]}),
    );
    assert_eq!(
        send(&client, &scope, rejected).await.unwrap()["applied"],
        false
    );
    assert_eq!(read().await["rows"], failed["rows"]);
    let instance = client.hello().instance_id;
    stop_test_installation(client, &mut server).await;
    assert!(!entered(12).exists());

    // The provider deliberately reuses the native identifier. Neither the
    // old queue nor its attachment ownership is restored from disk.
    let mut restarted = installation
        .command(&[&project])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let client = connect(&installation, &mut restarted).await;
    assert_ne!(instance, client.hello().instance_id);
    let reopened = client
        .call_keyed(
            space_scope(&address, None),
            "agent_runtime_start_session",
            object(json!({"agent":agent,"settings":[],"prompt":[{"type":"text","text":"fresh"}]})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(reopened["session"], json!(key));
    assert_eq!(
        call(
            &client,
            scope.clone(),
            "agent_runtime_queue_snapshot",
            json!({"session":key})
        )
        .await["rows"],
        json!([])
    );
    let checked = call(
        &client,
        scope,
        "session_attachments_check",
        json!({"attempt":attempt}),
    )
    .await;
    assert_eq!(checked["status"], "not_sent");
    stop_test_installation(client, &mut restarted).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn queue_server_selects_one_message_and_fences_replacements() {
    timeout(Duration::from_secs(60), exercise_selection())
        .await
        .expect("queue selection budget");
}

async fn exercise_selection() {
    use svode_agents::{adapters::adapter_pin, host::AgentSetupHost};
    use svode_core::agent_adapters::AgentAdapterKind;
    use svode_protocol::OperationOutcome;
    use svode_testkit::write_executable;
    let installation = Installation::isolated();
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let project = root.join("project");
    make_project(&project, "Selection", None);
    let agent = AgentAdapterKind::Codex;
    let setup = AgentSetupHost::new(&installation.data, installation.config().to_owned());
    for kind in AgentAdapterKind::ALL {
        setup.set_choice(kind.as_str(), kind == agent).unwrap();
    }
    // Route the pinned adapter launch into an isolated scripted ACP peer.
    let pin = adapter_pin(agent).unwrap();
    let dir = installation
        .data
        .join("agent-adapters")
        .join(agent.as_str())
        .join(pin.version);
    let entry = dir.join("node_modules").join(pin.package).join(pin.entry);
    fs::create_dir_all(entry.parent().unwrap()).unwrap();
    fs::write(&entry, include_str!("fixtures/queue-agent.py")).unwrap();
    fs::write(
        dir.join("svode-adapter.json"),
        json!({"package":pin.package,"version":pin.version}).to_string(),
    )
    .unwrap();
    write_executable(&root.join("codex"), "#!/bin/sh\necho codex-cli 0.166.0\n").unwrap();
    write_executable(&root.join("node"),&format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo v{}.0.0; exit; fi\nexec python3 \"$1\" '{}' '{}' '{}'\n",pin.node_major, root.display(),pin.package,pin.version)).unwrap();
    let shell = root.join("shell");
    write_executable(&shell,"#!/bin/sh\ncase \"$*\" in *SVODE_ENV*) printf '\\0SVODE_ENV\\0'; /usr/bin/env -0 ;; *SVODE_PATH*) printf '\\0SVODE_PATH\\0%s\\0' \"$PATH\" ;; esac\n").unwrap();
    let host = RuntimeHost::open(installation.config()).unwrap();
    let address = register(&installation, &project, "selection", &host);
    let scope = project_scope(&address);
    let path = std::env::join_paths(
        std::iter::once(root.to_owned())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut server = installation
        .command(&[&project])
        .env("SHELL", shell)
        .env("PATH", path)
        .spawn()
        .unwrap();
    let first = connect(&installation, &mut server).await;
    let second = connect(&installation, &mut server).await;
    let started = first
        .call_keyed(
            space_scope(&address, None),
            "agent_runtime_start_session",
            object(
                json!({"agent":"codex","settings":[],"prompt":[{"type":"text","text":"initial"}]}),
            ),
            first.operation_key(),
        )
        .await
        .unwrap();
    let session = &started["session"];
    let turn = &started["turnId"];
    assert!(turn.is_string(), "{started}");
    let release = |n, reason: &str| {
        fs::write(root.join("release"), reason).unwrap();
        fs::rename(root.join("release"), root.join(format!("release-{n}"))).unwrap();
    };
    let entered = |n| root.join(format!("turn-{n}"));
    wait_for_file(&entered(1)).await;
    let read = || {
        call(
            &first,
            scope.clone(),
            "agent_runtime_queue_snapshot",
            json!({"session":session}),
        )
    };
    assert_eq!(read().await["steerTurn"], *turn);
    let request = |turn: &Value, action: Value| json!({"session":session,"request":{"operation":first.operation_key().key,"expectedTurn":turn,"action":action}});
    let message = |text: &str| json!({"parts":[{"type":"text","text":text}]});
    let draft = |text: &str| json!({"kind":"draft","message":message(text)});
    let row = |item: &Value| json!({"kind":"row","row":item["id"],"version":item["version"]});
    let select = |turn: &Value, mode: &str, source: Value| {
        request(turn, json!({"kind":"send","mode":mode,"source":source}))
    };
    let send = |data: Value| send_queue(&first, &scope, data);
    let enqueue = |turn: &Value, text: &str| {
        send(request(
            turn,
            json!({"kind":"enqueue","message":message(text)}),
        ))
    };
    for text in ["A", "B", "C"] {
        assert_eq!(enqueue(turn, text).await.unwrap()["applied"], true);
    }
    let rows = |s: &Value| {
        s["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                r["message"]["parts"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    let b = row(&read().await["rows"][1]);
    let injected = send(select(turn, "steer", b)).await.unwrap();
    assert_eq!(injected["turnId"], *turn, "{injected}");
    assert_eq!(rows(&injected["snapshot"]), ["A", "C"]);
    let clarify = select(turn, "steer", draft("clarify"));
    let mut key = first.operation_key();
    key.key = serde_json::from_value(clarify["request"]["operation"].clone()).unwrap();
    let answer = send(clarify.clone()).await.unwrap();
    assert_eq!(answer["applied"], true);
    assert_eq!(send_queue(&second, &scope, clarify).await.unwrap(), answer);
    assert!(
        matches!(second.operation_outcome(scope.clone(),"agent_runtime_queue",key).await.unwrap(),OperationOutcome::Completed{value} if value==answer)
    );
    assert_eq!(
        fs::read_to_string(root.join("injections")).unwrap(),
        "B\nclarify\n"
    );
    assert!(!root.join("cancels").exists());
    // The automatic driver must wait for the replacement's own receipt.
    let replace = select(turn, "replace", draft("replacement"));
    let (result, ()) = tokio::join!(send(replace.clone()), async {
        wait_for_file(&root.join("cancel-1")).await;
        assert!(!entered(2).exists());
        assert_eq!(
            send_queue(&second, &scope, select(turn, "replace", draft("duplicate")))
                .await
                .unwrap()["applied"],
            false
        );
        release(1, "end_turn");
    });
    let result = result.unwrap();
    assert_eq!(result["applied"], true, "{result}");
    assert_eq!(send(replace).await.unwrap(), result);
    assert_eq!(result["snapshot"]["waitingFor"], result["turnId"]);
    assert_eq!(rows(&result["snapshot"]), ["A", "C"]);
    wait_for_file(&entered(2)).await;
    assert_eq!(fs::read_to_string(entered(2)).unwrap(), "replacement");
    let two = &result["turnId"];
    enqueue(two, "ambiguous").await.unwrap();
    let ambiguous = row(&read().await["rows"][2]);
    let lost = send(select(two, "steer", ambiguous)).await.unwrap();
    assert_eq!(lost["reason"]["kind"], "unconfirmed");
    assert_eq!(lost["snapshot"]["rows"][2]["uncertain"], true);
    let unsupported = send(select(two, "steer", draft("unsupported")))
        .await
        .unwrap();
    assert_eq!(unsupported["reason"]["kind"], "unsupported");
    release(2, "end_turn");
    let idle = || async {
        loop {
            let state: LifecycleStatus = serde_json::from_value(
                call(&first, RequestAddress::Host, STATUS_OPERATION, json!({})).await,
            )
            .unwrap();
            if !state
                .work
                .iter()
                .any(|w| matches!(w.work, Work::AgentTurn { .. }))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    idle().await;
    let snapshot = read().await;
    let early = send(select(&Value::Null, "prompt", row(&snapshot["rows"][1])))
        .await
        .unwrap();
    assert_eq!(rows(&early["snapshot"]), ["A", "ambiguous"]);
    assert_eq!(early["snapshot"]["paused"], snapshot["paused"]);
    wait_for_file(&entered(3)).await;
    assert_eq!(fs::read_to_string(entered(3)).unwrap(), "C");
    let three = &early["turnId"];
    let selected = row(&early["snapshot"]["rows"][0]);
    let (result, ()) = tokio::join!(send(select(three, "replace", selected)), async {
        wait_for_file(&root.join("cancel-3")).await;
        assert_eq!(
            send_queue(&second, &scope, request(three, json!({"kind":"stop"})))
                .await
                .unwrap()["applied"],
            true
        );
        release(3, "cancelled");
    });
    assert_eq!(result.unwrap()["applied"], false);
    idle().await;
    assert!(!entered(4).exists());
    let fourth = send(select(
        &Value::Null,
        "prompt",
        row(&read().await["rows"][0]),
    ))
    .await
    .unwrap();
    wait_for_file(&entered(4)).await;
    let four = &fourth["turnId"];
    let snapshot = &fourth["snapshot"];
    assert_eq!(rows(snapshot), ["ambiguous"]);
    assert_eq!(
        send(request(
            four,
            json!({"kind":"resume","revision":snapshot["revision"]})
        ))
        .await
        .unwrap()["applied"],
        false
    );
    let mut retry = row(&snapshot["rows"][0]);
    assert_eq!(
        send(select(four, "replace", retry.clone())).await.unwrap()["applied"],
        false
    );
    retry["confirmDuplicate"] = json!(true);
    let (result, ()) = tokio::join!(send(select(four, "replace", retry)), async {
        wait_for_file(&root.join("cancel-4")).await;
        release(4, "refusal");
    });
    assert_eq!(result.unwrap()["reason"]["reason"], "refusal");
    idle().await;
    assert!(!entered(5).exists());
    assert_eq!(
        fs::read_to_string(root.join("cancels")).unwrap(),
        "1\n3\n4\n"
    );
    assert_eq!(rows(&read().await), ["ambiguous"]);
    let mut retry = row(&read().await["rows"][0]);
    retry["confirmDuplicate"] = json!(true);
    let fifth = send(select(&Value::Null, "prompt", retry)).await.unwrap();
    let five = &fifth["turnId"];
    wait_for_file(&entered(5)).await;
    assert_eq!(fs::read_to_string(entered(5)).unwrap(), "ambiguous");
    for text in ["A", "B", "C"] {
        assert_eq!(enqueue(five, text).await.unwrap()["applied"], true);
    }
    let b = row(&read().await["rows"][1]);
    assert_eq!(
        send(select(four, "replace", b.clone())).await.unwrap()["applied"],
        false
    );
    let (result, ()) = tokio::join!(send(select(five, "replace", b)), async {
        wait_for_file(&root.join("cancel-5")).await;
        assert!(!entered(6).exists());
        release(5, "cancelled");
    });
    let result = result.unwrap();
    assert_eq!(rows(&result["snapshot"]), ["A", "C"]);
    for (n, text) in [(6, "B"), (7, "A"), (8, "C")] {
        wait_for_file(&entered(n)).await;
        assert_eq!(fs::read_to_string(entered(n)).unwrap(), text);
        release(n, "end_turn");
    }
    idle().await;
    assert!(rows(&read().await).is_empty());
    assert_eq!(
        fs::read_to_string(root.join("cancels")).unwrap(),
        "1\n3\n4\n5\n"
    );
    drop(second);
    stop_test_installation(first, &mut server).await;
}

async fn send_queue(
    client: &ChannelClient,
    scope: &RequestAddress,
    payload: Value,
) -> Result<Value, ChannelError> {
    let mut operation = client.operation_key();
    operation.key = serde_json::from_value(payload["request"]["operation"].clone()).unwrap();
    client
        .call_keyed(
            scope.clone(),
            "agent_runtime_queue",
            object(payload),
            operation,
        )
        .await
}

#[cfg(target_os = "linux")]
mod df423e {
    use super::*;
    use svode_testkit::write_executable;

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn df423e_ordinary() {
        probe("ordinary").await
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn df423e_high() {
        probe("high").await
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn df423e_exhaustion() {
        probe("exhaustion").await
    }

    fn git(repo: &Path, args: &[&str]) {
        let o = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?} {o:?}");
    }
    fn count(pid: u32) -> usize {
        fs::read_dir(format!("/proc/{pid}/fd")).unwrap().count()
    }
    async fn actor(client: &ChannelClient) -> Value {
        loop {
            if let SignalNotification::Changed { name, evidence, .. } =
                client.next_signal().await.unwrap()
            {
                if name == "actors:invalidated" && evidence["repositoryId"].is_string() {
                    return evidence;
                }
            }
        }
    }
    fn wrapper(file: &Path, exe: &Path, log: &Path) {
        write_executable(
            file,
            format!(
                r#"#!/usr/bin/python3
import os,resource,sys
fds = []
for fd in sorted(map(int, os.listdir('/proc/self/fd'))):
    try:
        os.fstat(fd)
        fds.append(fd)
    except OSError:
        pass
soft,hard=resource.getrlimit(resource.RLIMIT_NOFILE)
with open('{}','a') as out:
    print('soft',soft,'hard',hard,'fds',fds,file=out)
os.execv('{1}', ['{1}'] + sys.argv[1:])
"#,
                log.display(),
                exe.display()
            ),
        )
        .unwrap();
    }
    async fn probe(mode: &str) {
        let dir = tempfile::Builder::new()
            .prefix("sv-")
            .tempdir_in("/tmp")
            .unwrap();
        let base = dir.path();
        let mut installation = Installation::isolated_in(base);
        let release = base.join("finish");
        let project = base.join("A");
        let agent = if mode == "high" {
            installation
                .environment
                .push(("DF423_HIGH".into(), "1".into()));
            installation
                .environment
                .push(("DF423_LIMIT".into(), "4096".into()));
            let script = acp::install(&installation.data, installation.config(), base, &release);
            fs::rename(base.join("test-acp"), base.join("peer")).unwrap();
            wrapper(
                &base.join("test-acp"),
                &base.join("peer"),
                &base.join("agent-in"),
            );
            let real_git = Command::new("which").arg("git").output().unwrap();
            wrapper(
                &base.join("git"),
                Path::new(String::from_utf8_lossy(&real_git.stdout).trim()),
                &base.join("git-in"),
            );
            installation.environment.push((
                "PATH".into(),
                std::env::join_paths(
                    std::iter::once(base.to_owned())
                        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                )
                .unwrap(),
            ));
            script
        } else {
            String::new()
        };
        if mode == "exhaustion" {
            installation
                .environment
                .push(("DF423_EXHAUST".into(), base.as_os_str().into()));
            installation
                .environment
                .push(("DF423_LIMIT".into(), "256".into()));
        }
        installation
            .environment
            .push(("DF423_LOG".into(), "1".into()));
        let log = || fs::read_to_string(installation.config().join("probe.log")).unwrap();
        let host = RuntimeHost::open(installation.config()).unwrap();
        let mut projects = Vec::new();
        for (name, n) in [("A", 5), ("B", 4), ("C", 4)] {
            if name != "A" && mode != "ordinary" {
                break;
            }
            let root = base.join(name);
            make_project(&root, name, None);
            let mut ids = vec![None];
            if mode == "ordinary" {
                for i in 1..=n {
                    let child = format!("child{i}");
                    scaffold::scaffold(
                        &root.join(&child),
                        &child,
                        "",
                        "",
                        scaffold::Storage::Inherited,
                    )
                    .unwrap();
                    ids.push(Some(
                        scaffold::connect_child(&root, &child, &child, "", None)
                            .unwrap()
                            .id,
                    ));
                }
            }
            git(&root, &["config", "--local", "user.name", "Test"]);
            git(
                &root,
                &["config", "--local", "user.email", "first@example.test"],
            );
            git(&root, &["config", "--local", "commit.gpgsign", "false"]);
            svode_core::git::ops::ensure_svode_gitignore(&root).unwrap();
            svode_core::git::policy::write_user_policy(&root, &Default::default()).unwrap();
            fs::write(root.join("README.md"), format!("Project {name}")).unwrap();
            git(&root, &["add", "--all"]);
            git(&root, &["commit", "-qm", "Base"]);
            let bare = base.join(format!("{name}.git"));
            fs::create_dir(&bare).unwrap();
            git(&bare, &["init", "--bare", "-q"]);
            git(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);
            git(&root, &["push", "-u", "origin", "HEAD"]);
            register(&installation, &root, name, &host);
            projects.push((root, ids));
        }
        let (mut server, first) = start_empty_demand(&installation).await;
        let pid = server.id().unwrap();
        let instance = first.hello().instance_id;
        let limits = fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
        let limit = limits
            .lines()
            .find(|line| line.starts_with("Max open files"))
            .unwrap();
        eprintln!(
            "DF423 {mode} PID={pid} instance={instance} {limit} start={}",
            count(pid)
        );
        if mode != "ordinary" {
            assert_eq!(
                limit.split_whitespace().nth(3).unwrap(),
                if mode == "high" { "4096" } else { "256" }
            );
        }
        let control = LocalControl::new(installation.config(), "linux-423e");
        let bridge = || {
            local::connect_agent_with_context(
                installation.config(),
                Placement::Standalone,
                "probe",
                svode_protocol::AgentHelloContext {
                    project_path: Some(project.to_string_lossy().into_owned()),
                    ..Default::default()
                },
            )
        };
        if mode == "exhaustion" {
            open_local_project(&first, &project).await.unwrap();
            let existing = bridge().await.unwrap();
            assert_eq!(existing.hello().instance_id, instance);
            assert!(!existing.agent_catalogue().await.unwrap().is_empty());
            tokio::time::sleep(Duration::from_secs(2)).await;
            fs::write(base.join("fill"), []).unwrap();
            timeout(Duration::from_secs(5), async {
                while !log().contains("DF423 exhausted") {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            eprintln!("DF423 exhausted count={}", count(pid));
            let (ic, ac) = tokio::join!(
                timeout(Duration::from_millis(700), control.join_only()),
                timeout(Duration::from_millis(700), bridge())
            );
            eprintln!(
                "DF423 attempts interface_timeout={} agent_timeout={} log={}",
                ic.is_err(),
                ac.is_err(),
                log()
            );
            assert!(
                log().contains("Interface error Some(24)")
                    && log().contains("Agent error Some(24)")
            );
            assert_eq!(status(&first).await.unwrap().instance_id, instance);
            assert!(!existing.agent_catalogue().await.unwrap().is_empty());
            fs::write(base.join("release"), []).unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
            let fresh = control.join_only().await.unwrap().unwrap();
            let recovered = bridge().await.unwrap();
            assert_eq!(fresh.hello().instance_id, instance);
            assert_eq!(recovered.hello().instance_id, instance);
            assert!(!recovered.agent_catalogue().await.unwrap().is_empty());
            assert_eq!(status(&first).await.unwrap().instance_id, instance);
            assert!(!existing.agent_catalogue().await.unwrap().is_empty());
            eprintln!(
                "DF423 recovered old and new Interface and Agent {instance} FD={}",
                count(pid)
            );
        } else {
            for (step, idx) in [0, 1, 2, 0, 0, 0, 0].into_iter().enumerate() {
                let (root, ids) = &projects[idx];
                let client = control.join_only().await.unwrap().unwrap();
                assert_eq!(client.hello().instance_id, instance);
                let address = open_local_project(&client, root).await.unwrap();
                let target = space_scope(&address, None);
                if step == 0 {
                    client
                        .set_signal_interest(project_scope(&address), Capability::Actors, true)
                        .await
                        .unwrap();
                }
                if step < 6 {
                    for id in ids {
                        let scope = space_scope(&address, id.clone());
                        client
                            .set_signal_interest(scope.clone(), Capability::Pages, true)
                            .await
                            .unwrap();
                        call(&client, scope, "watch_space", json!({})).await;
                        if step == 0 && id.is_none() {
                            let before = timeout(Duration::from_secs(15), actor(&client))
                                .await
                                .unwrap();
                            while timeout(Duration::from_millis(450), actor(&client))
                                .await
                                .is_ok()
                            {}
                            git(
                                root,
                                &["config", "--local", "user.email", "changed@example.test"],
                            );
                            let after = timeout(Duration::from_secs(15), actor(&client))
                                .await
                                .unwrap();
                            eprintln!(
                                "DF423 Git config actor {} -> {}",
                                before["repositoryId"], after["repositoryId"]
                            );
                            assert_eq!(before["repositoryId"], after["repositoryId"]);
                        }
                    }
                }
                let tree = call(&client, target.clone(), "list_tree_children", json!({})).await;
                assert!(tree.is_array());
                let read = call(
                    &client,
                    target.clone(),
                    "read_page",
                    json!({"path":"README.md"}),
                )
                .await;
                eprintln!(
                    "DF423 step={step} Hello {:?} spaces={} FD={} read={:?}",
                    client.hello().instance_id,
                    ids.len(),
                    count(pid),
                    read["body"]
                );
                assert!(read["body"].as_str().unwrap().contains("Project"));
                if step == 6 {
                    client.close().await.unwrap();
                    break;
                }
                if step >= 3 || mode == "high" {
                    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
                    let ongoing = running.clone();
                    let sampler = std::thread::spawn(move || {
                        let mut peak = count(pid);
                        while ongoing.load(std::sync::atomic::Ordering::Relaxed) {
                            peak = peak.max(count(pid));
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        peak
                    });
                    let sync = call(
                        &client,
                        target.clone(),
                        "git_sync",
                        json!({"background":false}),
                    )
                    .await;
                    running.store(false, std::sync::atomic::Ordering::Relaxed);
                    let peak = sampler.join().unwrap();
                    eprintln!("DF423 git_sync {:?} peak={peak}", sync["type"]);
                    assert_eq!(sync["type"], "success", "{sync:?}");
                }
                if mode == "high" {
                    let peer = bridge().await.unwrap();
                    assert_eq!(peer.hello().instance_id, instance);
                    assert!(!peer.agent_catalogue().await.unwrap().is_empty());
                    let started=client.call_keyed(target.clone(),"agent_runtime_start_session",
                        object(json!({"agent":agent,"settings":[],"prompt":[{"type":"text","text":"High FD"}]})),client.operation_key()).await.unwrap();
                    assert_eq!(started["outcome"], "started");
                    let session: SessionKey =
                        serde_json::from_value(started["session"].clone()).unwrap();
                    let mut activity = client
                        .follow(
                            project_scope(&address),
                            Capability::AgentSessions,
                            session.origin_storage_key(),
                            None,
                        )
                        .await
                        .unwrap();
                    wait_for_file(&release.with_extension("entered")).await;
                    fs::write(&release, []).unwrap();
                    timeout(Duration::from_secs(10), async {
                        loop {
                            let item = activity.next().await.unwrap().unwrap();
                            let value = match item {
                                PositionedItem::Snapshot { value, .. }
                                | PositionedItem::Delta { value, .. } => value,
                                PositionedItem::Gap => continue,
                            };
                            if value.to_string().contains("After disconnect.") {
                                break;
                            }
                        }
                    })
                    .await
                    .expect("ACP response");
                    eprintln!("DF423 ACP response received, Agent catalogue available {instance}");
                    for path in ["agent-in", "git-in"] {
                        let reports = fs::read_to_string(base.join(path)).unwrap();
                        let unique = reports.lines().collect::<std::collections::BTreeSet<_>>();
                        eprintln!(
                            "DF423 {path} {} entries {unique:?}",
                            reports.lines().count()
                        );
                        assert!(
                            !unique.is_empty()
                                && unique.iter().all(|line| line.starts_with("soft 4096 "))
                        );
                    }
                    let data = log();
                    eprintln!("DF423 high log={data}");
                    for endpoint in ["Interface", "Agent"] {
                        let tag = format!("DF423 {endpoint} accepted ");
                        assert!(
                            data.lines()
                                .filter_map(|line| line.strip_prefix(&tag))
                                .any(|fd| fd.parse::<usize>().unwrap() >= 1024)
                        );
                    }
                    break;
                }
                for id in ids {
                    call(
                        &client,
                        space_scope(&address, id.clone()),
                        "unwatch_space",
                        json!({}),
                    )
                    .await;
                }
                client.close().await.unwrap();
                tokio::time::sleep(Duration::from_secs(2)).await;
                eprintln!("DF423 Home step={step} FD={}", count(pid));
                assert_eq!(status(&first).await.unwrap().instance_id, instance);
            }
        }
        drop(first);
        let result = timeout(Duration::from_secs(18), server.wait())
            .await
            .unwrap()
            .unwrap();
        let data = log();
        eprintln!("DF423 {mode} exit={result:?} stderr={data}");
        assert!(result.success() && !data.contains("panicked"));
        if mode != "exhaustion" {
            assert!(!data.contains("error Some(24)") && !data.contains("Too many open files"));
        }
    }
}
