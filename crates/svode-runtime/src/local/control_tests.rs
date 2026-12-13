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
use tokio::io::AsyncReadExt;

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
    external.await.unwrap();
    assert!(lifecycle.status().stopping);
    home.abort();
    // Keep the old endpoint reachable until the reconnecting client has
    // sampled the native peer. Never complete its handshake.
    let (mut probe, _) = listener.accept().await.unwrap();
    assert_eq!(probe.read(&mut [0]).await.unwrap(), 0);
}

fn install(root: &Path) -> Layout {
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
        .authenticate(stream, Some(layout.clone()), previous)
        .await
        .unwrap();
    assert!(admitted.installed_peer.is_some());
    assert!(matches!(
        control.rejoin_after_loss(&admitted).await,
        Err(ControlError::UnknownOwner)
    ));
    let external = LocalControl::new(&control.config, "stop");
    assert_eq!(
        external.stop(None).await.unwrap(),
        Some(StopOutcome::Stopping)
    );
    admitted.closed().await;
    let probe = connect(&control.config).await.unwrap();
    // SAFETY: geteuid has no pointer arguments.
    let observed =
        super::super::unix::observe_native_peer(&probe, unsafe { libc::geteuid() }).unwrap();
    assert_eq!(observed.pid() as u32, child.id().unwrap());
    assert!(!observed.exit_probe()());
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
    timeout(Duration::from_secs(30), async {
        let (first, observed) = lose_peer(&control, &layout, None).await;
        let check = || control.check_image(&layout, &observed, None, Some(&first));
        assert!(matches!(
            check().await,
            Err(ControlError::Channel(ChannelError::Closed))
        ));
        // A passive or first join never inherits this retry evidence.
        assert!(matches!(
            control.check_image(&layout, &observed, None, None).await,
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
        let (second, other) = lose_peer(&control, &layout, Some(&first)).await;
        assert_ne!(second.hello().instance_id, instance);
        // Same installation, executable and account, different generation.
        assert!(matches!(
            control
                .check_image(&layout, &other, None, Some(&first))
                .await,
            Err(ControlError::UnknownOwner)
        ));
        assert!(matches!(
            control
                .check_image(&layout, &other, None, Some(&second))
                .await,
            Err(ControlError::Channel(ChannelError::Closed))
        ));
        // The very same bytes at the very same path do not identify the
        // physical executable observed on the previous connection.
        fs::copy(&executable, &hidden).unwrap();
        fs::rename(&hidden, &executable).unwrap();
        assert!(matches!(
            control
                .check_image(&layout, &other, None, Some(&second))
                .await,
            Err(ControlError::UnknownOwner)
        ));
        assert!(connect_existing(&control.config).await.unwrap().is_none());
    })
    .await
    .expect("bounded installed peer recovery");
}
