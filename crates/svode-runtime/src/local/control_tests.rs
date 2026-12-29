use super::*;
use crate::ChannelRegistry;
use crate::channel::{ChannelResources, serve_channel};
use crate::identity::RuntimeHost;
use crate::lifecycle::{
    BootStart, Guarantees, HostCondition, Lifecycle, LoginSurvival, OwnerAction, RuntimeMode,
    Supervisor,
};
use crate::local::{LocalStart, start_or_connect};
use std::fs;
use std::os::unix::fs::symlink;
use std::sync::Arc;
use svode_install::{Layout, PAYLOAD, RUNTIME_BINARIES, RuntimeKind, RuntimeRecord, SERVER_BINARY};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const CHILD_CONFIG: &str = "SVODE_TEST_EXIT_PEER";

#[tokio::test]
#[ignore = "only run as the selected child of the installed peer test"]
async fn installed_peer_child() {
    let config = PathBuf::from(std::env::var_os(CHILD_CONFIG).unwrap());
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
        panic!("fixture did not win the election");
    };
    let lifecycle = Lifecycle::new(
        host.identity().instance_id,
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Foreground,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::ForegroundProcess,
            action: OwnerAction::ConnectExplicitly,
        },
    );
    let serve = async || {
        let (io, caller) = listener.accept().await.unwrap();
        let host = host.clone();
        let registry = ChannelRegistry::new([]).with_lifecycle(lifecycle.clone());
        tokio::spawn(async move {
            serve_channel(
                io,
                &host,
                &caller,
                &registry,
                "exit-peer",
                |_, _, _| false,
                ChannelResources::default(),
            )
            .await
            .unwrap();
        })
    };
    let home = serve().await;
    let external = serve().await;
    lifecycle.until_shutdown().await;
    assert!(lifecycle.status().stopping);
    for channel in [home, external] {
        channel.abort();
        if let Err(error) = channel.await {
            assert!(error.is_cancelled(), "{error}");
        }
    }
    // Keep the old endpoint reachable until the reconnecting client has
    // sampled the native peer. Never complete its handshake.
    let (mut probe, _) = listener.accept().await.unwrap();
    // On macOS accept_owner skips probes that are already disconnected
    // when it checks peer credentials. Acknowledge acceptance before exit.
    probe.write_all(b"+").await.unwrap();
    assert_eq!(probe.read(&mut [0]).await.unwrap(), 0);
}

pub(in crate::local) fn install(root: &Path) -> Layout {
    let layout = Layout::at(root.join(".svode"));
    let generation = Path::new("runtimes/standalone-test-peer");
    let installed = layout.root().join(generation);
    let bin = installed.join("bin");
    let payload = installed.join(PAYLOAD);
    let plugin = payload.join(".claude-plugin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&plugin).unwrap();
    fs::write(plugin.join("plugin.json"), "{}").unwrap();
    for name in RUNTIME_BINARIES {
        if name == SERVER_BINARY {
            fs::copy(std::env::current_exe().unwrap(), bin.join(name)).unwrap();
        } else {
            svode_testkit::write_executable(bin.join(name), "#!/bin/sh\nexit 1\n").unwrap();
        }
    }
    symlink(SERVER_BINARY, bin.join(svode_install::LEGACY_SERVER_BINARY)).unwrap();
    let record = RuntimeRecord {
        kind: RuntimeKind::Standalone,
        version: svode_install::VERSION.into(),
        binaries: None,
        ssh_bridge: true,
    };
    fs::write(
        installed.join("runtime.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    // Publish the synthetic bundle directly because the test harness
    // cannot answer the installer's --version probe.
    symlink(generation, layout.root().join("current")).unwrap();
    layout
}

async fn lose_peer(
    control: &LocalControl,
    layout: &Layout,
    previous: Option<&ChannelClient>,
) -> (ChannelClient, NativeProcessObservation) {
    let executable = svode_install::select_installed_server(layout).unwrap();
    let mut command = Command::new(executable);
    command
        .args([
            "--ignored",
            "--exact",
            concat!(module_path!(), "::installed_peer_child")
                .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
                .unwrap(),
        ])
        .env(CHILD_CONFIG, &control.config)
        .env("HOME", control.config.parent().unwrap())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // On Linux a concurrent fixture can temporarily inherit a writable
    // descriptor opened while copying the executable.
    let mut child = loop {
        match command.spawn() {
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => {
                sleep(Duration::from_millis(20)).await;
            }
            result => break result.unwrap(),
        }
    };
    let stream = loop {
        if let Some(io) = connect_existing(&control.config).await.unwrap() {
            break io;
        }
        assert!(child.try_wait().unwrap().is_none());
        sleep(Duration::from_millis(10)).await;
    };
    // Use the real installed admission with only the native home lookup
    // replaced by the synthetic layout. No production config is opened.
    let admitted = control
        .authenticate(
            stream,
            Some(layout.clone()),
            previous.map_or(Join::Existing, Join::Recovery),
        )
        .await
        .unwrap();
    assert!(admitted.installed_peer.is_some());
    assert!(matches!(
        control.rejoin_after_loss(&admitted).await,
        Err(ControlError::UnknownOwner)
    ));
    let external = LocalControl::new(&control.config, "stop")
        .join_only()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        request_stop(&external, None).await.unwrap(),
        StopOutcome::Stopping
    );
    // Keep the command connection alive through Home loss. Shutdown is
    // driven by the flushed stop reply, independent of client teardown.
    admitted.closed().await;
    drop(external);
    let mut probe = connect(&control.config).await.unwrap();
    // SAFETY: geteuid has no pointer arguments.
    let observed =
        super::super::unix::observe_native_peer(&probe, unsafe { libc::geteuid() }).unwrap();
    assert_eq!(observed.pid() as u32, child.id().unwrap());
    assert!(!observed.exit_probe()());
    assert_eq!(probe.read_u8().await.unwrap(), b'+');
    probe.shutdown().await.unwrap();
    drop(probe);
    assert!(child.wait().await.unwrap().success());
    assert!(!server_lease_held(&control.config).await.unwrap());
    (admitted, observed)
}

#[tokio::test]
async fn installed_rejoin_only_retries_the_proven_exit_of_its_own_authenticated_peer() {
    let fixture = tempfile::Builder::new()
        .prefix("sv-x-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let layout = install(&root);
    let control = LocalControl::installed(root.join("config"), "home");
    // Both generations must start a real copy of this test binary. Slow
    // executable validation on the first launch must not consume the next
    // peer's time to bind, authenticate and report its own exit.
    const PER_GENERATION: Duration = Duration::from_secs(30);
    let (first, executable, hidden) = timeout(PER_GENERATION, async {
        let (first, observed) = lose_peer(&control, &layout, None).await;
        let check = || control.check_image(&layout, &observed, Some(&first));
        assert!(matches!(
            check().await,
            Err(ControlError::Channel(ChannelError::Closed))
        ));
        // A passive or first join never inherits this retry evidence.
        assert!(matches!(
            control.check_image(&layout, &observed, None).await,
            Err(ControlError::UnknownOwner)
        ));
        let instance = first.hello().instance_id;
        let lease = control.config.join(format!(".rt/i-{}", instance.simple()));
        let locked = fs::File::options()
            .read(true)
            .write(true)
            .open(&lease)
            .unwrap();
        locked.try_lock().unwrap();
        assert!(matches!(check().await, Err(ControlError::UnknownOwner)));
        drop(locked);
        let hidden = root.join("retained-lease");
        fs::rename(&lease, &hidden).unwrap();
        assert!(matches!(check().await, Err(ControlError::UnknownOwner)));
        fs::rename(&hidden, &lease).unwrap();
        let identity = control.config.join("runtime-identity.json");
        let saved = fs::read(&identity).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        value["deviceId"] = json!(uuid::Uuid::new_v4());
        fs::write(&identity, value.to_string()).unwrap();
        assert!(matches!(check().await, Err(ControlError::UnknownOwner)));
        fs::write(&identity, saved).unwrap();
        let executable = svode_install::select_installed_server(&layout).unwrap();
        let sibling = executable.with_file_name("svode-mcp");
        fs::rename(&sibling, &hidden).unwrap();
        assert!(matches!(check().await, Err(ControlError::Installation(_))));
        fs::rename(&hidden, &sibling).unwrap();
        (first, executable, hidden)
    })
    .await
    .expect("first installed peer and exit evidence");
    timeout(PER_GENERATION, async {
        let (second, other) = lose_peer(&control, &layout, Some(&first)).await;
        assert_ne!(second.hello().instance_id, first.hello().instance_id);
        // Same installation, executable and account, different generation.
        assert!(matches!(
            control.check_image(&layout, &other, Some(&first)).await,
            Err(ControlError::UnknownOwner)
        ));
        assert!(matches!(
            control.check_image(&layout, &other, Some(&second)).await,
            Err(ControlError::Channel(ChannelError::Closed))
        ));
        // The very same bytes at the very same path do not identify the
        // physical executable observed on the previous connection.
        fs::copy(&executable, &hidden).unwrap();
        fs::rename(&hidden, &executable).unwrap();
        assert!(matches!(
            control.check_image(&layout, &other, Some(&second)).await,
            Err(ControlError::UnknownOwner)
        ));
        assert!(connect_existing(&control.config).await.unwrap().is_none());
    })
    .await
    .expect("replacement installed peer and exit evidence");
}

#[tokio::test]
async fn explicit_start_reselects_the_same_waiting_image_after_owner_exit() {
    use svode_install::{
        DesktopRuntime, Ownership, ServingBundle, prepare_immutable_desktop_server,
    };
    // A concurrent fork in another test can retain an installation lock
    // between fork and exec. Isolate the entire sequence of lock assertions.
    const CHILD: &str = "SVODE_TEST_RESELECT_IMAGE";
    if std::env::var_os(CHILD).is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .env(CHILD, "1")
            .kill_on_drop(true)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        return;
    }
    let temp = tempfile::Builder::new()
        .prefix("sv-w-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = temp.path().canonicalize().unwrap();
    let layout = Layout::at(home.join(".svode"));
    let config = home.join("config");
    device::create_config_dir(&config).unwrap();
    let control = LocalControl::new(&config, "test");
    let bin = home.join("bin");
    let payload = home.join(PAYLOAD);
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
    fs::write(payload.join(".claude-plugin/plugin.json"), "{}").unwrap();
    let desktop = DesktopRuntime {
        binaries: &bin,
        payload: &payload,
        version: "1.0.0",
    };
    let marker = home.join("launched");
    let package = |name| {
        for binary in RUNTIME_BINARIES {
            svode_testkit::write_executable(
                bin.join(binary),
                format!("#!/bin/sh\nif [ \"$1\" = stdio-bridge ]; then echo {name} >> '{}'; exit 1; fi\n", marker.display()),
            ).unwrap();
        }
        desktop.immutable_image_sha256().unwrap()
    };
    let (active, _) =
        prepare_immutable_desktop_server(&layout, &desktop, &package("A"), false).unwrap();
    let ServingBundle::Installed(lease) = layout.serving_bundle(&active, None).unwrap() else {
        panic!("no lease")
    };
    let image = package("B");
    let prepare = || {
        let (_, ownership) =
            prepare_immutable_desktop_server(&layout, &desktop, &image, false).unwrap();
        let Ownership::Pending { update, .. } = ownership else {
            panic!("no pending update")
        };
        update
    };
    let staged = prepare();
    let before = layout.install_status().unwrap();
    let id = before.pending.as_ref().unwrap().id.clone();
    assert_ne!(before.active_id.as_ref(), Some(&id));
    let transaction = fs::File::open(&home).unwrap();
    transaction.try_lock().unwrap();
    assert!(
        matches!(control.join_selected(&layout, Some(&staged)).await,
        Err(ControlError::Installation(error)) if error.code == "INSTALL_BUSY")
    );
    transaction.unlock().unwrap();
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    let owner = crate::local::LocalOwner::elect_for_test(&host).unwrap();
    assert!(matches!(
        control.join_selected(&layout, Some(&staged)).await,
        Err(ControlError::OwnerUnavailable)
    ));
    drop(owner);
    assert!(
        matches!(control.join_selected(&layout, Some(&staged)).await,
        Err(ControlError::Installation(error)) if error.code == "INSTALL_BUSY")
    );
    assert_eq!(layout.install_status().unwrap(), before);
    assert!(!marker.exists());
    drop(lease);
    assert_eq!(prepare(), staged);
    let owner = crate::local::LocalOwner::elect_for_test(&host).unwrap();
    let mut owner = Some(owner);
    let mut attempts = 0;
    let result = retry_handoff(|| {
        attempts += 1;
        if attempts == 2 {
            drop(owner.take());
        }
        control.join_selected(&layout, Some(&staged))
    })
    .await;
    assert!(attempts >= 2);
    // The test executable deliberately exits before sending Ready. Publication
    // must survive that lost reply, and the original error must reach Desktop.
    assert!(
        matches!(
            result,
            Err(ControlError::Startup(startup::Failure {
                cause: Cause::Disconnected,
                ..
            }))
        ),
        "{:?}",
        result.err()
    );
    assert_eq!(fs::read_to_string(&marker).unwrap(), "B\n");
    let status = layout.install_status().unwrap();
    assert_eq!(status.active_id, Some(id));
    assert!(status.pending.is_none());
    assert!(matches!(
        prepare_immutable_desktop_server(&layout, &desktop, &image, false)
            .unwrap()
            .1,
        Ownership::Unchanged
    ));

    // Two explicit clients, one with the original pending observation and
    // one with a fresh selection, must accept the same elected replacement.
    let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
        panic!("no election")
    };
    let lifecycle = Lifecycle::new(
        host.identity().instance_id,
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Foreground,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::ForegroundProcess,
            action: OwnerAction::ConnectExplicitly,
        },
    );
    let serve = async || {
        let (io, caller) = listener.accept().await.unwrap();
        let registry = ChannelRegistry::new([]).with_lifecycle(lifecycle.clone());
        serve_channel(
            io,
            &host,
            &caller,
            &registry,
            "replacement",
            |_, _, _| false,
            ChannelResources::default(),
        )
        .await
        .unwrap();
    };
    let join = async |pending| {
        let client = control.join_selected(&layout, pending).await.unwrap();
        assert_eq!(client.hello().instance_id, host.identity().instance_id);
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(serve(), serve(), join(Some(&staged)), join(None));
    })
    .await
    .unwrap();
    assert_eq!(layout.install_status().unwrap(), status);
    assert_eq!(fs::read_to_string(marker).unwrap(), "B\n");
}
