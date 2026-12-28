//! Native Windows proof of the actual standalone placement, not a pipe mock.
#![cfg(windows)]

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::os::windows::{
    ffi::OsStringExt,
    io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_core::project::{registry, scaffold};
use svode_core::runtime::{device, identity::DeviceIdentity};
use svode_protocol::{
    Capability, ClientClass, ClientHello, ProjectAddress, Projection, Rejection, RequestAddress,
    RuntimeError, SUPPORTED_GENERATIONS, stream::PositionedItem,
};
use svode_runtime::channel::{ChannelClient, ChannelError, PositionedStream};
use svode_runtime::identity::RuntimeHost;
use svode_runtime::lifecycle::{
    BootStart, LoginSurvival, RuntimeMode, StopOutcome, Supervisor, Work,
};
use svode_runtime::local::control::{request_stop, status};
use svode_runtime::local::{self, LocalError, LocalOwner, Placement, control::LocalControl};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

use windows_sys::Win32::{
    Foundation::{ERROR_PIPE_BUSY, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Pipes::GetNamedPipeServerProcessId,
        Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess,
            WaitForSingleObject,
        },
    },
};

const BINARY: &str = env!("CARGO_BIN_EXE_svode-server");

fn server_binary() -> PathBuf {
    std::env::var_os("SVODE_TEST_SERVER")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(BINARY))
        .canonicalize()
        .unwrap()
}

struct Installation {
    config: tempfile::TempDir,
    data: PathBuf,
}

impl Installation {
    fn isolated() -> Self {
        let config_base = device::config_dir().unwrap();
        let config_base = config_base.parent().unwrap();
        fs::create_dir_all(config_base).unwrap();
        let config = tempfile::Builder::new()
            .prefix("svode-fixture-")
            .tempdir_in(config_base)
            .unwrap();
        let data = device::data_dir()
            .unwrap()
            .parent()
            .unwrap()
            .join(config.path().file_name().unwrap());
        fs::create_dir_all(&data).unwrap();
        Self { config, data }
    }

    fn config(&self) -> &Path {
        self.config.path()
    }

    async fn seed_server_profile(&self) {
        let host = std::sync::Arc::new(RuntimeHost::open(self.config()).unwrap());
        LocalOwner::elect_for_test(&host).unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(server_binary());
        command
            .arg("--fixture-foreground")
            .env(
                device::PRODUCT_IDENTIFIER_ENV,
                self.config().file_name().unwrap(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        command
    }
}

impl Drop for Installation {
    fn drop(&mut self) {
        if self.data != self.config() {
            let _ = fs::remove_dir_all(&self.data);
        }
    }
}

fn make_project(path: &Path, body: &str) {
    scaffold::scaffold(path, "Same project name", "", "", scaffold::Storage::Own).unwrap();
    fs::write(path.join("README.md"), body).unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
}

fn register(
    installation: &Installation,
    host: &RuntimeHost,
    path: &Path,
    id: &str,
) -> ProjectAddress {
    registry::add(installation.config(), id, path.to_str().unwrap()).unwrap();
    host.local_project_address(id.into())
}

fn space(project: &ProjectAddress) -> RequestAddress {
    RequestAddress::Space {
        project: project.clone(),
        space_id: None,
    }
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

async fn open(client: &ChannelClient, path: &Path) -> Result<ProjectAddress, ChannelError> {
    let value = client
        .call_keyed(
            RequestAddress::Host,
            svode_protocol::routing::names::OPEN_OPERATION,
            object(json!({"path": path})),
            client.operation_key(),
        )
        .await?;
    Ok(serde_json::from_value(value).unwrap())
}

async fn page(client: &ChannelClient, address: &ProjectAddress) -> Result<Value, ChannelError> {
    client
        .call(
            space(address),
            "read_page",
            object(json!({"path":"README.md"})),
        )
        .await
}

async fn ready(control: &LocalControl) -> ChannelClient {
    timeout(Duration::from_secs(30), async {
        loop {
            match control.join_only().await {
                Ok(Some(client)) => return client,
                Ok(None) | Err(local::control::ControlError::OwnerUnavailable) => {}
                Err(error) => panic!("invalid installation or handshake: {error:?}"),
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("standalone server reaches its private Interface")
}

/// Run only in a disposable, freshly created account. Both the server and
/// LocalControl resolve the real known folder and the effective token.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an empty disposable Windows profile and the native companion binaries"]
async fn installed_windows_update_transfers_the_private_interface_after_confirmed_stop() {
    use svode_install::{
        DesktopRuntime, Layout, Ownership, RUNTIME_BINARIES, SERVER_BINARY, VERSION,
        effective_home, prepare_immutable_desktop_first_open, prepare_immutable_desktop_ownership,
        select_installed_server,
    };

    let home = effective_home().unwrap();
    assert_eq!(
        PathBuf::from(std::env::var_os("SVODE_TEST_EMPTY_INSTALL_HOME").unwrap()),
        home
    );
    let layout = Layout::user().unwrap();
    assert_eq!(layout.root(), home.join(".svode"));
    let config = device::installed_config_dir(&home).unwrap();
    assert_eq!(config, device::config_dir().unwrap());
    assert_eq!(config, device::data_dir().unwrap());
    assert!(config.starts_with(&home));
    for path in [&config, layout.root(), &home.join(".svode-locks")] {
        assert_eq!(
            fs::symlink_metadata(path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().join("project");
    make_project(&project, "Installed Desktop");
    let binaries = fixture.path().join("bin");
    let payload = fixture.path().join(svode_install::PAYLOAD);
    fs::create_dir(&binaries).unwrap();
    fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
    let manifest = payload.join(".claude-plugin/plugin.json");
    let server = server_binary();
    for name in RUNTIME_BINARIES {
        let file = format!("{name}.exe");
        let source = if name == SERVER_BINARY {
            server.clone()
        } else {
            server.with_file_name(&file)
        };
        fs::copy(source, binaries.join(file)).unwrap();
    }
    let desktop = DesktopRuntime {
        binaries: &binaries,
        payload: &payload,
        version: VERSION,
    };
    fs::write(&manifest, br#"{"name":"svode","revision":1}"#).unwrap();
    let digest = desktop.immutable_image_sha256().unwrap();
    prepare_immutable_desktop_first_open(&layout, &desktop, &digest).unwrap();
    let active = select_installed_server(&layout).unwrap();
    // The synthetic binary bundle lacks a native Desktop source. Selecting
    // it alone must never create a profile or publish the election file.
    let refused = timeout(
        Duration::from_secs(30),
        Command::new(&active)
            .arg("--installed-on-demand")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!refused.success());
    assert!(!config.exists());
    let _directory = svode_install::OwnedAppConfigDirectory::create_new(&config).unwrap();
    registry::initialize_new_registry(&config).unwrap();
    LocalOwner::elect_for_test(&RuntimeHost::open(&config).unwrap()).unwrap();
    LocalOwner::verify_server_start(&config).unwrap();
    let mut first = Command::new(&active)
        .arg("--installed-on-demand")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let control = LocalControl::installed(&config, "windows-installed-update");
    let client = ready(&control).await;
    let instance = client.hello().instance_id;
    let machine = client.hello().machine.id;
    let address = open(&client, &project).await.unwrap();
    let empty = status(&client).await.unwrap();
    assert!(empty.work.is_empty());
    let _terminal = spawn_terminal(&client, &address).await;
    let live = status(&client).await.unwrap();
    assert_eq!(live.work.len(), 1);
    drop(client);

    // Replace bytes in place at the same version. Neither detaching the
    // Desktop nor replaying an older inventory may stop the accepted work.
    fs::write(&manifest, br#"{"name":"svode","revision":2}"#).unwrap();
    // A newer Desktop fails admission, but can still stage the image
    // and request confirmation through the incumbent's own CLI.
    let next = SUPPORTED_GENERATIONS.max + 1;
    let incompatible = svode_protocol::Generations {
        min: next,
        max: next,
    };
    assert!(matches!(
        ChannelClient::connect(local::connect(&config).await.unwrap(), ClientHello {
            generations: incompatible,
            client_class: ClientClass::Desktop,
            build: "next".into(),
        }).await,
        Err(ChannelError::Rejected(Rejection::IncompatibleGenerations { client, runtime }))
            if client == incompatible && runtime == SUPPORTED_GENERATIONS
    ));
    let replacement = desktop.immutable_image_sha256().unwrap();
    assert_ne!(replacement, digest);
    assert!(matches!(
        prepare_immutable_desktop_ownership(&layout, &desktop, &replacement).unwrap(),
        Ownership::Pending { .. }
    ));
    let candidate = layout.install_status().unwrap().pending.unwrap().id;
    let report = Command::new(&active).arg("status").output().await.unwrap();
    assert!(report.status.success(), "{report:?}");
    let report: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(report["work"], json!(live.work));
    let token = report["updateConfirmation"].as_str().unwrap();
    let stale = Command::new(&active)
        .args([
            "update",
            "--confirm",
            &format!("{candidate}:{}", empty.confirmation),
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(stale.status.code(), Some(2), "{stale:?}");
    assert!(
        !layout
            .install_status()
            .unwrap()
            .pending
            .unwrap()
            .confirmation_queued
    );
    assert_eq!(select_installed_server(&layout).unwrap(), active);
    let retained = ready(&control).await;
    assert_eq!(retained.hello().instance_id, instance);
    let current = status(&retained).await.unwrap();
    assert_eq!(current.work, live.work);
    let confirmed = Command::new(&active)
        .args(["update", "--confirm", token])
        .output()
        .await
        .unwrap();
    assert!(confirmed.status.success(), "{confirmed:?}");
    drop(retained);

    let exit = timeout(Duration::from_secs(60), first.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(exit.success(), "installed handoff failed: {exit}");
    let updated = ready(&control).await;
    assert_ne!(updated.hello().instance_id, instance);
    assert_eq!(updated.hello().machine.id, machine);
    assert!(status(&updated).await.unwrap().work.is_empty());
    assert_eq!(open(&updated, &project).await.unwrap(), address);
    assert_eq!(
        page(&updated, &address).await.unwrap()["body"],
        "Installed Desktop"
    );
    let installed = layout.install_status().unwrap();
    assert_eq!(installed.active_id, Some(candidate));
    assert!(installed.pending.is_none());
    assert_ne!(select_installed_server(&layout).unwrap(), active);
    assert!(matches!(
        request_stop(&updated, None).await.unwrap(),
        StopOutcome::Stopping
    ));
}

async fn elect_two(installation: &Installation, control: &LocalControl) -> (Child, ChannelClient) {
    let mut a = installation.command().spawn().unwrap();
    let mut b = installation.command().spawn().unwrap();
    let client = ready(control).await;
    let (winner, mut loser) = timeout(Duration::from_secs(20), async {
        loop {
            if let Some(result) = a.try_wait().unwrap() {
                assert!(result.success(), "concurrent start refused a known owner");
                assert!(b.try_wait().unwrap().is_none());
                break (b, a);
            }
            if let Some(result) = b.try_wait().unwrap() {
                assert!(result.success(), "concurrent start refused a known owner");
                assert!(a.try_wait().unwrap().is_none());
                break (a, b);
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("only one foreground contender continues serving");
    let mut report = String::new();
    loser
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut report)
        .await
        .unwrap();
    assert!(report.contains(&client.hello().instance_id.to_string()));
    (winner, client)
}

/// A physically competing owner from a separate process, not a second server.
/// The parent only uses this in its own disposable installation.
#[test]
fn fixture_foreign_owner() {
    let Some(config) = std::env::var_os("SVODE_TEST_FOREIGN_CONFIG") else {
        return;
    };
    let project = PathBuf::from(std::env::var_os("SVODE_TEST_FOREIGN_PROJECT").unwrap());
    let ready = PathBuf::from(std::env::var_os("SVODE_TEST_FOREIGN_READY").unwrap());
    let host = RuntimeHost::open(Path::new(&config)).unwrap();
    let owner = LocalOwner::embedded(&host).unwrap();
    let _lease = owner.claim_project(&project).unwrap();
    fs::write(ready, b"owned").unwrap();
    loop {
        std::thread::park();
    }
}

fn project_records(config: &Path) -> HashSet<PathBuf> {
    fs::read_dir(config.join(".rt"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("p-")
                && path.extension().is_some_and(|ext| ext == "owner")
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn actual_windows_server_admits_exact_copies_and_recovers_only_after_owner_exit() {
    timeout(Duration::from_secs(110), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let a = fixture.path().join("a");
        let b = fixture.path().join("b");
        let busy = fixture.path().join("busy");
        make_project(&a, "First copy body");
        make_project(&b, "Second copy body");
        make_project(&busy, "Unavailable copy");
        let host = RuntimeHost::open(installation.config()).unwrap();
        let first = register(&installation, &host, &a, "first");
        let second = register(&installation, &host, &b, "second");
        let busy_address = register(&installation, &host, &busy, "busy");
        let before = fs::read(registry::file(installation.config())).unwrap();
        installation.seed_server_profile().await;
        let observer = LocalOwner::embedded(&host).unwrap();
        let control = LocalControl::new(installation.config(), "windows-fixture");
        assert!(control.join_only().await.unwrap().is_none());

        let (mut server, client) = elect_two(&installation, &control).await;
        let old = client.hello().instance_id;
        let other_client = control.join_only().await.unwrap().unwrap();
        assert_eq!(other_client.hello().instance_id, old);
        assert_eq!(client.caller_identity(), host.identity().owner());
        assert_eq!(client.hello().machine.id, host.identity().machine.id);
        assert_eq!(client.hello().projection, Projection::Interface);
        assert_eq!(control.status().await.unwrap().unwrap().guarantees.supervisor, Supervisor::Foreground);
        assert!(observer.instance_alive(old).unwrap());
        assert!(client.hello().capabilities.contains(&Capability::LocalProjectOpen));
        assert!(client.hello().capabilities.contains(&Capability::ProjectProvisioning));
        assert!(!client.hello().capabilities.contains(&Capability::ProjectSelection));

        // A private OS-local channel does not imply the SSH owner-device projection.
        let result = ChannelClient::connect_owner(
            local::connect(installation.config()).await.unwrap(),
            ClientHello {
                generations: SUPPORTED_GENERATIONS,
                client_class: ClientClass::Desktop,
                build: "windows-fixture".into(),
            },
            DeviceIdentity { id: host.identity().instance_id, name: "foreign device".into() },
            None,
        ).await;
        assert!(matches!(result, Err(ChannelError::Rejected(Rejection::OwnerIdentityUnavailable))));

        for (path, address) in [(&a, &first), (&b, &second)] {
            assert!(!path.join(".svode/index.db").exists());
            assert!(matches!(page(&client, address).await, Err(ChannelError::Operation(RuntimeError::AddressDenied))));
            assert!(observer.project_owner(path).unwrap().is_none());
        }
        let case_alias = fixture.path().join("A");
        let alias = if case_alias.is_dir() { case_alias } else { a.join(".") };
        assert_eq!(open(&client, &alias).await.unwrap(), first);
        assert_eq!(page(&client, &first).await.unwrap()["body"], "First copy body");
        assert!(matches!(page(&other_client, &second).await, Err(ChannelError::Operation(RuntimeError::AddressDenied))));
        assert_eq!(open(&other_client, &b).await.unwrap(), second);
        assert_eq!(page(&other_client, &second).await.unwrap()["body"], "Second copy body");
        assert_eq!(open(&other_client, &a).await.unwrap(), first);
        for path in [&a, &b] {
            assert!(path.join(".svode/index.db").is_file());
            assert!(matches!(observer.claim_project(path), Err(LocalError::ProjectOwned(owner)) if owner.instance_id == old && owner.placement == Placement::Standalone));
        }

        let records = project_records(installation.config());
        let marker = fixture.path().join("foreign-ready");
        let mut foreign = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fixture_foreign_owner"])
            .env("SVODE_TEST_FOREIGN_CONFIG", installation.config())
            .env("SVODE_TEST_FOREIGN_PROJECT", &busy)
            .env("SVODE_TEST_FOREIGN_READY", &marker)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn().unwrap();
        timeout(Duration::from_secs(20), async {
            while !marker.is_file() {
                assert!(foreign.try_wait().unwrap().is_none());
                sleep(Duration::from_millis(25)).await;
            }
        }).await.unwrap();
        assert!(matches!(open(&client, &busy).await, Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "project_runtime_owned"));
        let new_records = project_records(installation.config());
        let evidence = new_records.difference(&records).collect::<Vec<_>>();
        assert_eq!(evidence.len(), 1);
        // Only the test's own private owner record is invalidated. The native
        // process still owns its mandatory lease, so admission must fail closed.
        fs::write(evidence[0], b"").unwrap();
        assert!(matches!(open(&client, &busy).await, Err(ChannelError::Operation(RuntimeError::Operation { code, .. })) if code == "project_runtime_ownership_unavailable"));
        assert!(!busy.join(".svode/index.db").exists());
        assert_eq!(fs::read(registry::file(installation.config())).unwrap(), before);
        foreign.kill().await.unwrap();
        assert_eq!(open(&client, &busy).await.unwrap(), busy_address);
        assert_eq!(page(&client, &busy_address).await.unwrap()["body"], "Unavailable copy");
        assert_eq!(fs::read(registry::file(installation.config())).unwrap(), before);

        // The OS releases the physical leases after an actual process crash,
        // not after a disconnected client or stale owner evidence.
        drop(other_client);
        assert!(observer.instance_alive(old).unwrap());
        server.kill().await.unwrap();
        assert!(!observer.instance_alive(old).unwrap());
        assert!(observer.project_owner(&a).unwrap().is_none());
        assert!(control.join_only().await.unwrap().is_none());
        assert!(page(&client, &first).await.is_err());
        drop(client);

        let mut restarted = installation.command().spawn().unwrap();
        let next = ready(&control).await;
        assert_ne!(next.hello().instance_id, old);
        assert_eq!(next.hello().machine.id, host.identity().machine.id);
        assert!(matches!(page(&next, &first).await, Err(ChannelError::Operation(RuntimeError::AddressDenied))));
        assert_eq!(open(&next, &a).await.unwrap(), first);
        assert_eq!(open(&next, &b).await.unwrap(), second);
        assert_eq!(page(&next, &first).await.unwrap()["body"], "First copy body");
        assert_eq!(page(&next, &second).await.unwrap()["body"], "Second copy body");
        drop(next);
        assert!(matches!(control.stop(None).await.unwrap(), Some(StopOutcome::Stopping)));
        assert!(timeout(Duration::from_secs(20), restarted.wait()).await.unwrap().unwrap().success());
        assert!(control.join_only().await.unwrap().is_none());
        assert!(!installation.config().join(".rt/service.json").exists());
    }).await.expect("bounded real Windows server fixture");
}

/// An independent client process, not a task in the parent test's runtime.
/// It uses the actual Desktop-equivalent control API and leaves only after
/// the parent releases it, while an admitted server-owned PTY may be live.
#[tokio::test(flavor = "multi_thread")]
async fn fixture_on_demand_client() {
    let Some(receipt) = std::env::var_os("SVODE_TEST_ON_DEMAND_RECEIPT") else {
        return;
    };
    let release = PathBuf::from(std::env::var_os("SVODE_TEST_ON_DEMAND_RELEASE").unwrap());
    let config = device::config_dir().unwrap();
    assert!(
        config
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("svode-fixture-")
    );
    let control = LocalControl::new(config, "windows-on-demand-fixture");
    let binary = server_binary();
    assert!(matches!(
        control.start_or_join(Path::new("svode-server.exe")).await,
        Err(local::control::ControlError::InvalidBootstrap)
    ));
    let channel = control.start_or_join(&binary).await.unwrap();
    let report = status(&channel).await.unwrap();
    assert_eq!(report.guarantees.mode, RuntimeMode::OnDemand);
    assert_eq!(report.guarantees.supervisor, Supervisor::Detached);
    assert_eq!(report.guarantees.last_logout, LoginSurvival::Unknown);
    assert_eq!(report.guarantees.boot_start, BootStart::NotStarted);
    fs::write(receipt, serde_json::to_vec(&report).unwrap()).unwrap();
    timeout(Duration::from_secs(55), async {
        while !release.is_file() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("parent releases independent client");
    drop(channel);
}

fn spawn_on_demand_client(installation: &Installation, receipt: &Path, release: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "fixture_on_demand_client", "--nocapture"])
        .env(
            device::PRODUCT_IDENTIFIER_ENV,
            installation.config().file_name().unwrap(),
        )
        .env("SVODE_TEST_SERVER", server_binary())
        .env("SVODE_TEST_ON_DEMAND_RECEIPT", receipt)
        .env("SVODE_TEST_ON_DEMAND_RELEASE", release)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn client_receipt(child: &mut Child, path: &Path) -> Value {
    timeout(Duration::from_secs(35), async {
        loop {
            if let Ok(bytes) = fs::read(path)
                && let Ok(value) = serde_json::from_slice(&bytes)
            {
                return value;
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "explicit client failed before receiving a verified server"
            );
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("independent explicit client becomes ready")
}

async fn verified_server_pid(
    installation: &Installation,
    control: &LocalControl,
    expected: &ChannelClient,
) -> u32 {
    let pipe = local::connect(installation.config()).await.unwrap();
    let mut pid = 0;
    // SAFETY: the pipe handle and output pointer remain valid for the call.
    assert_ne!(
        unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) },
        0
    );
    let peer = ChannelClient::connect(
        pipe,
        ClientHello {
            generations: SUPPORTED_GENERATIONS,
            client_class: ClientClass::Desktop,
            build: "windows-on-demand-fixture".into(),
        },
    )
    .await
    .unwrap();
    control.verify(&peer).await.unwrap();
    assert_eq!(peer.hello().instance_id, expected.hello().instance_id);
    drop(peer);
    pid
}

/// Retain a native process handle for the exact private, authenticated test
/// server. The scope/name alone never authorize termination: first verify R2
/// identity and the actual pinned image, then retain the non-reused handle.
/// On test failure only this disposable process is cleaned up.
struct FixtureProcess {
    pid: u32,
    handle: OwnedHandle,
}

impl FixtureProcess {
    async fn observe(
        installation: &Installation,
        control: &LocalControl,
        expected: &ChannelClient,
    ) -> Self {
        Self::observe_binary(installation, control, expected, &server_binary()).await
    }

    async fn observe_binary(
        installation: &Installation,
        control: &LocalControl,
        expected: &ChannelClient,
        executable: &Path,
    ) -> Self {
        let pid = verified_server_pid(installation, control, expected).await;
        // SAFETY: a process object opened by PID is an owned handle; the
        // following image check ensures that our test targets its own binary.
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                pid,
            )
        };
        assert!(!raw.is_null(), "cannot observe fixture process {pid}");
        // SAFETY: OpenProcess returned a valid owned handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut image = vec![0u16; 32768];
        let mut len = image.len() as u32;
        // SAFETY: image is a writable buffer of len UTF-16 code units.
        assert_ne!(
            unsafe {
                QueryFullProcessImageNameW(handle.as_raw_handle(), 0, image.as_mut_ptr(), &mut len)
            },
            0
        );
        let path = PathBuf::from(OsString::from_wide(&image[..len as usize]));
        assert_eq!(
            path.canonicalize().unwrap(),
            executable.canonicalize().unwrap()
        );
        println!(
            "fixture server PID={pid} INSTANCE={}",
            expected.hello().instance_id
        );
        Self { pid, handle }
    }

    fn alive(&self) -> bool {
        // SAFETY: wait on a live, owned process handle without blocking.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => true,
            WAIT_OBJECT_0 => false,
            other => panic!("cannot inspect fixture process {}: {other}", self.pid),
        }
    }

    fn crash(&self) {
        assert!(self.alive());
        // SAFETY: the retained handle identifies only the authenticated,
        // exact image of the isolated test server; no PID lookup or reuse.
        assert_ne!(
            unsafe { TerminateProcess(self.handle.as_raw_handle(), 101) },
            0
        );
    }

    async fn exited(&self, expected: u32) {
        timeout(Duration::from_secs(20), async {
            while self.alive() {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("fixture process actually exits");
        let mut code = 0;
        // SAFETY: the handle remains open after exit and the pointer valid.
        assert_ne!(
            unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &mut code) },
            0
        );
        assert_eq!(code, expected);
    }
}

impl Drop for FixtureProcess {
    fn drop(&mut self) {
        // Failure cleanup must not leave the detached fixture process. This
        // is the verified handle above; ordinary teardown tests use R2 Stop.
        // SAFETY: the handle is retained until the end of this destructor.
        unsafe {
            if WaitForSingleObject(self.handle.as_raw_handle(), 0) == WAIT_TIMEOUT {
                TerminateProcess(self.handle.as_raw_handle(), 101);
                WaitForSingleObject(self.handle.as_raw_handle(), 5000);
            }
        }
    }
}

fn project_scope(project: &ProjectAddress) -> RequestAddress {
    RequestAddress::Project {
        project: project.clone(),
    }
}

async fn spawn_terminal(client: &ChannelClient, address: &ProjectAddress) -> String {
    let terminal = client
        .call_keyed(
            space(address),
            "terminal_spawn",
            object(json!({"cols":80,"rows":24})),
            client.operation_key(),
        )
        .await
        .unwrap();
    assert_eq!(terminal["instanceId"], json!(client.hello().instance_id));
    assert_eq!(terminal["projectAddress"], json!(address));
    assert_eq!(terminal["live"], true);
    println!(
        "fixture terminal shell={:?} cwd={:?}",
        terminal["shell"], terminal["cwd"]
    );
    terminal["ptyId"].as_str().unwrap().to_owned()
}

async fn terminal_grant(
    client: &ChannelClient,
    address: &ProjectAddress,
    pty: &str,
    view: &mut PositionedStream<'_>,
    screen: &mut FixtureScreen,
) -> Value {
    let snapshot = timeout(Duration::from_secs(12), view.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let PositionedItem::Snapshot { value, .. } = snapshot else {
        panic!("terminal attachment did not start with a snapshot");
    };
    assert_eq!(value["live"], true);
    assert_eq!(value["gap"], false);
    let mut buffered = value["chunks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|chunk| chunk["data"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let grant = if !value["writer"]["grant"].is_null() {
        value["writer"]["grant"].clone()
    } else {
        client
            .call(
                project_scope(address),
                "terminal_takeover",
                object(json!({
                    "ptyId":pty,"attachment":value["attachmentId"]
                })),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(12), async {
            loop {
                match view.next().await.unwrap().unwrap() {
                    PositionedItem::Delta { value, .. }
                    | PositionedItem::Snapshot { value, .. }
                        if !value["writer"]["grant"].is_null() =>
                    {
                        return value["writer"]["grant"].clone();
                    }
                    PositionedItem::Delta { value, .. } if value["type"] == "output" => {
                        buffered.push(value["data"].as_str().unwrap().to_owned());
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("returned terminal attachment owns a writer grant")
    };
    for data in buffered {
        fixture_output(client, address, pty, &grant, screen, &data).await;
    }
    grant
}

async fn terminal_write(
    client: &ChannelClient,
    address: &ProjectAddress,
    pty: &str,
    grant: &Value,
    command: &str,
) {
    client
        .call(
            project_scope(address),
            "terminal_write",
            object(json!({
                "ptyId":pty,"grant":grant,"data":command
            })),
        )
        .await
        .unwrap();
}

/// The native fixture acts as a tiny terminal viewer for the real ConPTY.
/// ConPTY emits a cursor-position request (CSI 6n) before presenting its
/// first prompt, and waits for the terminal's response. Parsing only the
/// relevant cursor controls also allows a later request across chunk splits.
struct FixtureScreen {
    row: u16,
    col: u16,
    escape: String,
    prompt_seen: bool,
}

impl Default for FixtureScreen {
    fn default() -> Self {
        Self {
            row: 1,
            col: 1,
            escape: String::new(),
            prompt_seen: false,
        }
    }
}

impl FixtureScreen {
    fn consume(&mut self, data: &str) -> Vec<String> {
        let mut replies = Vec::new();
        for ch in data.chars() {
            if self.escape.is_empty() {
                match ch {
                    '\x1b' => self.escape.push(ch),
                    '\r' => self.col = 1,
                    '\n' => self.row = (self.row + 1).min(24),
                    '\x08' => self.col = self.col.saturating_sub(1).max(1),
                    ch if !ch.is_control() => {
                        if ch == '>' {
                            self.prompt_seen = true;
                        }
                        if self.col == 80 {
                            self.col = 1;
                            self.row = (self.row + 1).min(24);
                        } else {
                            self.col += 1;
                        }
                    }
                    _ => {}
                }
                continue;
            }
            self.escape.push(ch);
            if self.escape.starts_with("\x1b[") {
                if self.escape.len() > 2 && ('@'..='~').contains(&ch) {
                    let params = &self.escape[2..self.escape.len() - 1];
                    let mut numbers = params
                        .split(';')
                        .map(|p| p.parse::<u16>().unwrap_or(1).max(1));
                    let first = numbers.next().unwrap_or(1);
                    match ch {
                        'n' if params == "6" => {
                            replies.push(format!("\x1b[{};{}R", self.row, self.col));
                        }
                        'H' | 'f' => {
                            self.row = first.min(24);
                            self.col = numbers.next().unwrap_or(1).min(80);
                        }
                        'A' => self.row = self.row.saturating_sub(first).max(1),
                        'B' => self.row = self.row.saturating_add(first).min(24),
                        'C' => self.col = self.col.saturating_add(first).min(80),
                        'D' => self.col = self.col.saturating_sub(first).max(1),
                        'G' => self.col = first.min(80),
                        'd' => self.row = first.min(24),
                        _ => {}
                    }
                    self.escape.clear();
                }
            } else if self.escape.starts_with("\x1b]") {
                if ch == '\x07' || self.escape.ends_with("\x1b\\") {
                    self.escape.clear();
                }
            } else if self.escape.len() >= 2 {
                self.escape.clear();
            }
            assert!(self.escape.len() <= 4096, "bounded fixture escape record");
        }
        replies
    }
}

#[test]
fn fixture_cursor_query_survives_chunk_splits() {
    let mut screen = FixtureScreen::default();
    assert!(screen.consume("\x1b[6").is_empty());
    assert_eq!(screen.consume("n"), ["\x1b[1;1R"]);
    assert_eq!(screen.consume("\x1b[4;8H>\x1b[6n"), ["\x1b[4;9R"]);
    assert!(screen.prompt_seen);
}

async fn fixture_output(
    client: &ChannelClient,
    address: &ProjectAddress,
    pty: &str,
    grant: &Value,
    screen: &mut FixtureScreen,
    data: &str,
) {
    let excerpt: String = data.chars().take(2048).collect();
    println!("fixture PTY output {excerpt:?}");
    for reply in screen.consume(data) {
        println!("fixture viewer replies to live ConPTY cursor request {reply:?}");
        terminal_write(client, address, pty, grant, &reply).await;
    }
}

async fn fixture_item(
    client: &ChannelClient,
    address: &ProjectAddress,
    pty: &str,
    grant: &Value,
    screen: &mut FixtureScreen,
    item: PositionedItem,
) {
    match item {
        PositionedItem::Delta { value, .. } if value["type"] == "output" => {
            fixture_output(
                client,
                address,
                pty,
                grant,
                screen,
                value["data"].as_str().unwrap(),
            )
            .await
        }
        PositionedItem::Snapshot { value, .. } => {
            assert_eq!(value["gap"], false);
            for chunk in value["chunks"].as_array().unwrap() {
                fixture_output(
                    client,
                    address,
                    pty,
                    grant,
                    screen,
                    chunk["data"].as_str().unwrap(),
                )
                .await;
            }
        }
        _ => {}
    }
}

async fn wait_shell_prompt(
    client: &ChannelClient,
    address: &ProjectAddress,
    pty: &str,
    grant: &Value,
    view: &mut PositionedStream<'_>,
    screen: &mut FixtureScreen,
) {
    timeout(Duration::from_secs(12), async {
        while !screen.prompt_seen {
            let item = view.next().await.unwrap().expect("native shell output");
            fixture_item(client, address, pty, grant, screen, item).await;
        }
    })
    .await
    .expect("native shell produces its prompt after cursor negotiation");
}

async fn shell_marker(
    client: &ChannelClient,
    address: &ProjectAddress,
    pty: &str,
    grant: &Value,
    view: &mut PositionedStream<'_>,
    screen: &mut FixtureScreen,
    path: &Path,
    expected: &str,
) {
    // cmd.exe and PowerShell use different default encodings. The actual
    // shell writes a disposable project file, not just a PTY echo. Continue
    // polling the byte-channel output as a real terminal client would.
    let wide = expected
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    let written = async {
        loop {
            if let Ok(bytes) = fs::read(path)
                && (bytes
                    .windows(expected.len())
                    .any(|part| part == expected.as_bytes())
                    || bytes.windows(wide.len()).any(|part| part == wide))
            {
                return;
            }
            sleep(Duration::from_millis(25)).await;
        }
    };
    let output = async {
        loop {
            let item = view
                .next()
                .await
                .unwrap()
                .expect("fixture shell output while waiting for marker");
            fixture_item(client, address, pty, grant, screen, item).await;
        }
    };
    tokio::select! {
        result = timeout(Duration::from_secs(12), written) => {
            assert!(
                result.is_ok(),
                "server-owned shell marker {expected} missing, exists={}, length={:?}",
                path.exists(),
                fs::metadata(path).ok().map(|meta| meta.len())
            );
        }
        _ = output => unreachable!("fixture transcript ends only with an error"),
    }
}

async fn wait_client_exit(child: &mut Child) {
    assert!(
        timeout(Duration::from_secs(10), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

async fn start_fixture_client(
    installation: &Installation,
    control: &LocalControl,
    dir: &Path,
    tag: &str,
) -> (FixtureProcess, ChannelClient) {
    let receipt = dir.join(format!("{tag}-ready"));
    let release = dir.join(format!("{tag}-release"));
    let mut child = spawn_on_demand_client(installation, &receipt, &release);
    let observed = client_receipt(&mut child, &receipt).await;
    let channel = control.join_only().await.unwrap().unwrap();
    assert_eq!(observed["instanceId"], json!(channel.hello().instance_id));
    let process = FixtureProcess::observe(installation, control, &channel).await;
    fs::write(release, b"leave").unwrap();
    wait_client_exit(&mut child).await;
    (process, channel)
}

/// Run in an ordinary interactive account for the actual Desktop-equivalent
/// proof. Session 0 is a useful additional regression but not that proof.
#[tokio::test(flavor = "multi_thread")]
async fn actual_windows_on_demand_clients_detach_keep_pty_and_stop_or_retire() {
    timeout(Duration::from_secs(150), async {
        let installation = Installation::isolated();
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("active");
        make_project(&project, "On-demand fixture");
        registry::add(installation.config(), "active", project.to_str().unwrap()).unwrap();
        let control = LocalControl::new(installation.config(), "windows-on-demand-fixture");
        assert!(control.join_only().await.unwrap().is_none());
        assert!(control.status().await.unwrap().is_none());
        assert!(control.stop(None).await.unwrap().is_none());
        assert!(!installation.config().join(".rt").exists());
        assert!(!installation.config().join("runtime-identity.json").exists());
        assert!(!project.join(".svode/index.db").exists());
        installation.seed_server_profile().await;

        let release = fixture.path().join("both-release");
        let receipt_a = fixture.path().join("a-ready");
        let receipt_b = fixture.path().join("b-ready");
        let mut a = spawn_on_demand_client(&installation, &receipt_a, &release);
        let mut b = spawn_on_demand_client(&installation, &receipt_b, &release);
        let a_report = client_receipt(&mut a, &receipt_a).await;
        let b_report = client_receipt(&mut b, &receipt_b).await;
        assert_eq!(a_report["instanceId"], b_report["instanceId"]);
        let channel = control.join_only().await.unwrap().unwrap();
        assert_eq!(a_report["instanceId"], json!(channel.hello().instance_id));
        let first_instance = channel.hello().instance_id;
        let machine = channel.hello().machine.id;
        let server = FixtureProcess::observe(&installation, &control, &channel).await;
        assert!(!project.join(".svode/index.db").exists());
        let address = open(&channel, &project).await.unwrap();
        assert_eq!(
            page(&channel, &address).await.unwrap()["body"],
            "On-demand fixture"
        );
        let empty = status(&channel).await.unwrap();
        assert!(empty.work.is_empty());
        let pty = spawn_terminal(&channel, &address).await;
        let mut view = channel
            .follow(
                project_scope(&address),
                Capability::Terminals,
                pty.clone(),
                None,
            )
            .await
            .unwrap();
        let mut screen = FixtureScreen::default();
        let grant = terminal_grant(&channel, &address, &pty, &mut view, &mut screen).await;
        wait_shell_prompt(&channel, &address, &pty, &grant, &mut view, &mut screen).await;
        terminal_write(
            &channel,
            &address,
            &pty,
            &grant,
            "echo BEFORE_DETACH > before-detach.txt\r",
        )
        .await;
        shell_marker(
            &channel,
            &address,
            &pty,
            &grant,
            &mut view,
            &mut screen,
            &project.join("before-detach.txt"),
            "BEFORE_DETACH",
        )
        .await;
        let work = status(&channel).await.unwrap().work;
        assert_eq!(work.len(), 1);
        assert!(
            matches!(&work[0].work, Work::Operation { operation, .. } if operation == "terminal")
        );

        // Every client connection and both independent launcher processes
        // go away; only the accepted PTY work survives the idle interval.
        let resume = view.resume_position();
        drop(view);
        drop(channel);
        fs::write(&release, b"leave").unwrap();
        wait_client_exit(&mut a).await;
        wait_client_exit(&mut b).await;
        sleep(Duration::from_millis(4500)).await;
        assert!(
            server.alive(),
            "on-demand process must outlive its launching clients"
        );
        let returned = control.join_only().await.unwrap().unwrap();
        assert_eq!(returned.hello().instance_id, first_instance);
        assert_eq!(status(&returned).await.unwrap().work, work);
        assert_eq!(
            verified_server_pid(&installation, &control, &returned).await,
            server.pid
        );

        let listed = returned
            .call(project_scope(&address), "terminal_list", Map::new())
            .await
            .unwrap();
        assert_eq!(listed[0]["ptyId"], pty);
        assert_eq!(listed[0]["live"], true);
        let mut view = returned
            .follow(
                project_scope(&address),
                Capability::Terminals,
                pty.clone(),
                resume,
            )
            .await
            .unwrap();
        let grant = terminal_grant(&returned, &address, &pty, &mut view, &mut screen).await;
        terminal_write(
            &returned,
            &address,
            &pty,
            &grant,
            "echo AFTER_DETACH > after-detach.txt\r",
        )
        .await;
        shell_marker(
            &returned,
            &address,
            &pty,
            &grant,
            &mut view,
            &mut screen,
            &project.join("after-detach.txt"),
            "AFTER_DETACH",
        )
        .await;
        let refused = request_stop(&returned, Some(empty.confirmation))
            .await
            .unwrap();
        let StopOutcome::NeedsConfirmation { status: still_live } = refused else {
            panic!("stale confirmation may not stop retained work");
        };
        assert_eq!(still_live.work, work);
        terminal_write(&returned, &address, &pty, &grant, "exit\r").await;
        timeout(Duration::from_secs(12), async {
            let settled = async {
                loop {
                    if status(&returned).await.unwrap().work.is_empty() {
                        return;
                    }
                    sleep(Duration::from_millis(30)).await;
                }
            };
            let pump = async {
                while let Some(item) = view.next().await.unwrap() {
                    fixture_item(&returned, &address, &pty, &grant, &mut screen, item).await;
                }
            };
            tokio::pin!(settled);
            tokio::select! {
                _ = &mut settled => {},
                _ = pump => settled.await,
            }
        })
        .await
        .expect("actual shell exit settles work");
        let ended = returned
            .call(project_scope(&address), "terminal_list", Map::new())
            .await
            .unwrap();
        assert_eq!(ended[0]["ptyId"], pty);
        assert_eq!(
            ended[0]["live"], false,
            "reader publishes the ended PTY before idle"
        );
        drop(view);
        drop(returned);
        server.exited(0).await;
        assert!(control.join_only().await.unwrap().is_none());
        assert!(control.status().await.unwrap().is_none());
        assert!(control.stop(None).await.unwrap().is_none());
        println!("fixture idle exit PASS, no passive restart");

        // Explicit retry creates a new instance, with the same installation
        // identity and a new exact confirmation for accepted live work.
        let (second_process, second) =
            start_fixture_client(&installation, &control, fixture.path(), "second").await;
        assert_ne!(second.hello().instance_id, first_instance);
        assert_eq!(second.hello().machine.id, machine);
        assert!(status(&second).await.unwrap().work.is_empty());
        assert_eq!(open(&second, &project).await.unwrap(), address);
        let _pty = spawn_terminal(&second, &address).await;
        let StopOutcome::NeedsConfirmation {
            status: stop_status,
        } = request_stop(&second, None).await.unwrap()
        else {
            panic!("Stop must enumerate live work");
        };
        assert_eq!(stop_status.work.len(), 1);
        assert!(matches!(
            request_stop(&second, Some(still_live.confirmation))
                .await
                .unwrap(),
            StopOutcome::NeedsConfirmation { .. }
        ));
        assert!(matches!(
            request_stop(&second, Some(stop_status.confirmation))
                .await
                .unwrap(),
            StopOutcome::Stopping
        ));
        drop(second);
        second_process.exited(0).await;
        assert!(control.join_only().await.unwrap().is_none());
        println!("fixture exact Stop PASS");

        let (crashed_process, crashed) =
            start_fixture_client(&installation, &control, fixture.path(), "crash").await;
        let crashed_instance = crashed.hello().instance_id;
        crashed_process.crash();
        crashed_process.exited(101).await;
        assert!(status(&crashed).await.is_err());
        drop(crashed);
        assert!(control.join_only().await.unwrap().is_none());
        assert!(control.status().await.unwrap().is_none());
        assert!(control.stop(None).await.unwrap().is_none());
        let (restarted_process, restarted) =
            start_fixture_client(&installation, &control, fixture.path(), "restart").await;
        assert_ne!(restarted.hello().instance_id, crashed_instance);
        assert_eq!(restarted.hello().machine.id, machine);
        assert!(status(&restarted).await.unwrap().work.is_empty());
        assert_eq!(open(&restarted, &project).await.unwrap(), address);
        assert_eq!(
            page(&restarted, &address).await.unwrap()["body"],
            "On-demand fixture"
        );
        assert!(matches!(
            request_stop(&restarted, None).await.unwrap(),
            StopOutcome::Stopping
        ));
        drop(restarted);
        restarted_process.exited(0).await;
        assert!(control.join_only().await.unwrap().is_none());
        assert!(!installation.config().join(".rt/service.json").exists());
        println!("fixture crash + explicit restart PASS; no service registration");
    })
    .await
    .expect("bounded real on-demand Windows fixture");
}

async fn service_command(installation: &Installation, args: &[&str]) -> std::process::Output {
    timeout(
        Duration::from_secs(45),
        Command::new(server_binary())
            .arg("--fixture-service")
            .arg(installation.config().file_name().unwrap())
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("bounded fixture service control")
    .unwrap()
}

async fn service_ok(installation: &Installation, args: &[&str]) -> String {
    let output = service_command(installation, args).await;
    assert!(
        output.status.success(),
        "fixture service {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

async fn service_report(installation: &Installation) -> Value {
    serde_json::from_str(&service_ok(installation, &["status"]).await).unwrap()
}

fn package_image(installation: &Installation, slot: &str) -> PathBuf {
    installation
        .config()
        .join(".rt/fixture-packages")
        .join(slot)
        .join("svode-server.exe")
}

fn print_permanent_diagnostics(installation: &Installation) {
    use std::io::Read;
    for name in [
        "fixture-manager-errors.log",
        "fixture-manager-trace.log",
        "fixture-server.log",
    ] {
        let path = installation.config().join(".rt").join(name);
        match fs::File::open(&path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(16 * 1024).read_to_end(&mut bytes).unwrap();
                eprintln!(
                    "{name} contents ({} bytes): {}",
                    bytes.len(),
                    String::from_utf8_lossy(&bytes)
                );
            }
            Err(error) => eprintln!("{name} unavailable: {error}"),
        }
    }
}

fn fixture_pending_hello(error: &local::control::ControlError) -> bool {
    matches!(error, local::control::ControlError::Timeout(_))
        || matches!(error, local::control::ControlError::Transport(LocalError::Unavailable(cause))
            if cause.raw_os_error() == Some(ERROR_PIPE_BUSY as i32))
}

async fn first_permanent(installation: &Installation, control: &LocalControl) -> ChannelClient {
    let result = timeout(Duration::from_secs(30), async {
        loop {
            match control.join_only().await {
                Ok(Some(client)) => return Ok(client),
                Ok(None) | Err(local::control::ControlError::OwnerUnavailable) => {}
                // Pipe binding precedes enrollment and the actual accept
                // loop. A timed out hello or a busy pipe is transient
                // *only* while the known installation election remains
                // held. Never launch or trust an unverified peer, and keep
                // the total deadline.
                Err(error) if fixture_pending_hello(&error) => {
                    if !local::server_lease_held(installation.config()).await? {
                        return Err(error);
                    }
                    println!("fixture handshake pending with held owner lease");
                }
                Err(error) => return Err(error),
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if !matches!(result, Ok(Ok(_))) {
        eprintln!(
            "fixture server lease held: {:?}",
            local::server_lease_held(installation.config()).await
        );
        print_permanent_diagnostics(installation);
    }
    result
        .expect("isolated service reaches verified local Interface")
        .expect("isolated service handshake")
}

async fn next_permanent(
    installation: &Installation,
    control: &LocalControl,
    old: &str,
) -> ChannelClient {
    let result = timeout(Duration::from_secs(40), async {
        loop {
            match control.join_only().await {
                Ok(Some(client)) if client.hello().instance_id.to_string() != old => {
                    assert_eq!(
                        status(&client).await.unwrap().guarantees.mode,
                        RuntimeMode::Permanent
                    );
                    return client;
                }
                Ok(_) | Err(local::control::ControlError::OwnerUnavailable) => {}
                Err(error) if fixture_pending_hello(&error) => {
                    if !local::server_lease_held(installation.config())
                        .await
                        .unwrap()
                    {
                        panic!("permanent handoff channel without owner lease: {error:?}");
                    }
                    println!("fixture handoff hello pending with held owner lease");
                }
                Err(error) => panic!("permanent handoff channel: {error:?}"),
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    if result.is_err() {
        eprintln!(
            "fixture server lease held: {:?}",
            local::server_lease_held(installation.config()).await
        );
        print_permanent_diagnostics(installation);
    }
    result.expect("verified next permanent instance")
}

async fn wait_service_ready(installation: &Installation) {
    timeout(Duration::from_secs(30), async {
        loop {
            let report = service_report(installation).await;
            if report["registration"] == "ready" && report["runtime"].is_null() {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("manager reports ready after normal Stop");
}

/// An exact local test executable, not a user shell or profile. Its only
/// listener is the private loopback readiness endpoint required by process
/// Apps. The fixture removes itself on expiry or owner disappearance.
#[test]
fn fixture_permanent_app_child() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let Ok(port) = std::env::var("SVODE_PERMANENT_APP_PORT") else {
        return;
    };
    let port: u16 = port.parse().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::write("app-ready", b"fixture child ready").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    while std::time::Instant::now() < deadline && Path::new("app.yaml").is_file() {
        match listener.accept() {
            Ok((mut socket, _)) => {
                let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));
                let mut request = [0_u8; 1024];
                let _ = socket.read(&mut request);
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("fixture readiness endpoint: {error}"),
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn prepare_permanent_app(project: &Path) {
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let owner = project.join("app");
    fs::create_dir(&owner).unwrap();
    let argv = json!([
        std::env::current_exe().unwrap(),
        "--exact",
        "fixture_permanent_app_child",
        "--nocapture"
    ]);
    fs::write(owner.join("app.yaml"), format!("runtime:\n  type: process\n  start:\n    argv: {argv}\n  url: http://127.0.0.1:{port}\nenvironment:\n  SVODE_PERMANENT_APP_PORT: \"{port}\"\n")).unwrap();
}

async fn permanent_app_control(
    client: &ChannelClient,
    address: &ProjectAddress,
    action: &str,
) -> Value {
    client
        .call_keyed(
            project_scope(address),
            "app_process_control_host",
            object(json!({"spaceId":null,"ownerPath":"app","action":action})),
            client.operation_key(),
        )
        .await
        .unwrap()
}

async fn start_permanent_app(client: &ChannelClient, address: &ProjectAddress, project: &Path) {
    let accepted = permanent_app_control(client, address, "start").await;
    assert_eq!(
        accepted["status"], "process",
        "accepted fixture App: {accepted:?}"
    );
    timeout(Duration::from_secs(14), async {
        loop {
            let readback = client
                .call(
                    project_scope(address),
                    "app_process_status",
                    object(json!({"spaceId":null,"ownerPath":"app"})),
                )
                .await
                .unwrap();
            if readback["phase"] == "ready" && readback["managed"] == true {
                return;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("actual non-shell fixture App becomes ready");
    assert_eq!(
        fs::read(project.join("app/app-ready")).unwrap(),
        b"fixture child ready"
    );
    assert!(!status(client).await.unwrap().work.is_empty());
}

/// This test is deliberately not part of an ordinary cargo test. The host
/// owner must explicitly authorize the isolated interactive Task Scheduler
/// fixture; it expires even if the test runner is interrupted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires owner-authorized Windows interactive Limited fixture task registration"]
async fn actual_windows_permanent_fixture_handoff_and_remove() {
    timeout(Duration::from_secs(230), async {
        let installation = Installation::isolated();
        println!(
            "Windows fixture identifier {}",
            installation.config().file_name().unwrap().to_string_lossy()
        );
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().join("project");
        make_project(&project, "Permanent package fixture");
        prepare_permanent_app(&project);
        // The manifest has only a literal environment value, no Variable
        // or Secret references, so the runtime never consults the OS store.
        registry::add(installation.config(), "active", project.to_str().unwrap()).unwrap();
        let control = LocalControl::new(installation.config(), "windows-permanent-fixture");
        assert!(control.join_only().await.unwrap().is_none());
        installation.seed_server_profile().await;
        service_ok(&installation, &["enable", "v1"]).await;
        let first = first_permanent(&installation, &control).await;
        let first_instance = first.hello().instance_id;
        let machine = first.hello().machine.id;
        let first_process = FixtureProcess::observe_binary(
            &installation,
            &control,
            &first,
            &package_image(&installation, "v1"),
        )
        .await;
        let facts = status(&first).await.unwrap().guarantees;
        assert_eq!(facts.supervisor, Supervisor::TaskScheduler);
        assert_eq!(facts.mode, RuntimeMode::Permanent);
        assert_eq!(facts.last_logout, LoginSurvival::No);
        assert_eq!(facts.boot_start, BootStart::AfterLogin);
        assert_eq!(
            service_report(&installation).await["registration"],
            "running"
        );
        drop(first);
        sleep(Duration::from_millis(4500)).await;
        assert!(
            first_process.alive(),
            "registered permanent fixture stays alive beyond idle grace"
        );
        let first = control.join_only().await.unwrap().unwrap();
        assert_eq!(first.hello().instance_id, first_instance);
        let address = open(&first, &project).await.unwrap();
        start_permanent_app(&first, &address, &project).await;
        let prior = status(&first).await.unwrap().confirmation;
        service_ok(&installation, &["stage", "v2"]).await;
        // No queued confirmation and actual native App keeps the old owner.
        sleep(Duration::from_millis(1000)).await;
        let report = service_report(&installation).await;
        assert_eq!(report["installation"]["active"], "v1");
        assert_eq!(report["installation"]["candidate"], "v2");
        assert_eq!(report["installation"]["retiring"], false);
        assert_eq!(
            control
                .join_only()
                .await
                .unwrap()
                .unwrap()
                .hello()
                .instance_id,
            first_instance
        );
        assert!(first_process.alive());
        permanent_app_control(&first, &address, "stop").await;
        drop(first);
        let second = next_permanent(&installation, &control, &first_instance.to_string()).await;
        first_process.exited(0).await;
        assert_eq!(second.hello().machine.id, machine);
        let second_instance = second.hello().instance_id;
        let second_process = FixtureProcess::observe_binary(
            &installation,
            &control,
            &second,
            &package_image(&installation, "v2"),
        )
        .await;
        assert_eq!(
            service_report(&installation).await["installation"]["active"],
            "v2"
        );
        let second_address = open(&second, &project).await.unwrap();
        assert_eq!(second_address, address);
        assert_eq!(
            page(&second, &address).await.unwrap()["body"],
            "Permanent package fixture"
        );
        assert!(status(&second).await.unwrap().work.is_empty());
        println!("fixture live-work staged handoff PASS");

        start_permanent_app(&second, &address, &project).await;
        service_ok(&installation, &["stage", "bad-bytes"]).await;
        // The private, staged fixture image is deliberately invalidated
        // while work holds the former owner. It must not be executed.
        fs::write(
            package_image(&installation, "bad-bytes"),
            b"invalid fixture package",
        )
        .unwrap();
        service_ok(&installation, &["confirm", "bad-bytes", &prior]).await;
        permanent_app_control(&second, &address, "stop").await;
        timeout(Duration::from_secs(15), async {
            loop {
                let report = service_report(&installation).await;
                assert_eq!(report["installation"]["active"], "v2");
                if report["installation"]["error"].is_string() {
                    return;
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        assert!(second_process.alive());
        assert_eq!(second.hello().instance_id, second_instance);
        println!("fixture invalid candidate refused before publication PASS");

        // Interrupt an otherwise valid staged handoff at the durable Booting
        // point with the old runtime already stopped; the next actual
        // manager must restore the previous selection before admitting work.
        start_permanent_app(&second, &address, &project).await;
        service_ok(&installation, &["stage", "interrupted"]).await;
        assert_eq!(
            service_report(&installation).await["installation"]["active"],
            "v2"
        );
        let current = status(&second).await.unwrap();
        assert!(matches!(
            request_stop(&second, Some(current.confirmation))
                .await
                .unwrap(),
            StopOutcome::Stopping
        ));
        drop(second);
        second_process.exited(0).await;
        wait_service_ready(&installation).await;
        let contender = timeout(Duration::from_secs(5), installation.command().output())
            .await
            .expect("bounded direct fixture refusal")
            .unwrap();
        assert!(!contender.status.success());
        assert!(control.join_only().await.unwrap().is_none());
        let lock = local::lock_startup(installation.config()).await.unwrap();
        assert!(
            !local::server_lease_held(installation.config())
                .await
                .unwrap()
        );
        let installer =
            svode_install::windows_fixture::FixtureInstall::at(lock.directory()).unwrap();
        assert_eq!(
            installer.reserve(|_| true, || false).unwrap().as_deref(),
            Some("interrupted")
        );
        assert!(installer.begin_boot().unwrap());
        assert_eq!(installer.status().unwrap().active, "interrupted");
        drop(lock);
        service_ok(&installation, &["start"]).await;
        let restored = next_permanent(&installation, &control, &second_instance.to_string()).await;
        let restored_process = FixtureProcess::observe_binary(
            &installation,
            &control,
            &restored,
            &package_image(&installation, "v2"),
        )
        .await;
        let report = service_report(&installation).await;
        assert_eq!(report["installation"]["active"], "v2");
        assert!(report["installation"]["error"].is_string());
        assert_eq!(restored.hello().machine.id, machine);
        assert_eq!(open(&restored, &project).await.unwrap(), address);
        println!("fixture interrupted candidate rollback and actual prior package recovery PASS");

        start_permanent_app(&restored, &address, &project).await;
        assert_eq!(
            service_command(&installation, &["disable"])
                .await
                .status
                .code(),
            Some(2)
        );
        assert!(restored_process.alive());
        let current = status(&restored).await.unwrap();
        service_ok(
            &installation,
            &["disable", "--confirm", &current.confirmation],
        )
        .await;
        restored_process.exited(0).await;
        let report = service_report(&installation).await;
        assert_eq!(report["registration"], "absent");
        assert_eq!(report["installation"]["enabled"], false);
        assert!(control.join_only().await.unwrap().is_none());
        println!("fixture user-level exact removal PASS");
    })
    .await
    .expect("bounded permanent Windows fixture");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn df423f_windows() {
    fn git(path: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {}: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn count(process: &FixtureProcess) -> u32 {
        use windows_sys::Win32::System::Threading::GetProcessHandleCount;
        let mut handles = 0;
        // SAFETY: this is the authenticated process's live query handle with a writable result.
        assert_ne!(
            unsafe { GetProcessHandleCount(process.handle.as_raw_handle(), &mut handles) },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        assert!(handles > 0);
        handles
    }

    async fn signal(
        client: &ChannelClient,
        target: &RequestAddress,
        expected: &str,
        seconds: u64,
    ) -> bool {
        timeout(Duration::from_secs(seconds), async {
            loop {
                match client.next_signal().await.unwrap() {
                    svode_protocol::SignalNotification::Changed { address, name, .. } => {
                        println!(
                            "DF423F client received {name}, requested scope matched={}",
                            &address == target
                        );
                        if &address == target && name == expected {
                            break;
                        }
                    }
                    svode_protocol::SignalNotification::Refresh => {
                        println!("DF423F client Refresh")
                    }
                }
            }
        })
        .await
        .is_ok()
    }

    async fn call(client: &ChannelClient, scope: RequestAddress, op: &str, params: Value) -> Value {
        client
            .call(scope, op, object(params))
            .await
            .unwrap_or_else(|e| panic!("{op} failed: {e:?}"))
    }

    let fixture = tempfile::tempdir().unwrap();
    let installation = Installation::isolated();
    let host = RuntimeHost::open(installation.config()).unwrap();
    let mut projects = Vec::new();
    for (name, children) in [("A", 5), ("B", 4), ("C", 4)] {
        let root = fixture.path().join(name);
        make_project(&root, &format!("Project {name}"));
        let mut ids = vec![None];
        for i in 1..=children {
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
        git(&root, &["config", "--local", "user.name", "Test"]);
        git(
            &root,
            &["config", "--local", "user.email", "first@example.test"],
        );
        git(&root, &["config", "--local", "commit.gpgsign", "false"]);
        svode_core::git::ops::ensure_svode_gitignore(&root).unwrap();
        svode_core::git::policy::write_user_policy(&root, &Default::default()).unwrap();
        git(&root, &["add", "--all"]);
        git(&root, &["commit", "-qm", "Base"]);
        let bare = fixture.path().join(format!("{name}.git"));
        fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare", "-q"]);
        git(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&root, &["push", "-u", "origin", "HEAD"]);
        let address = register(&installation, &host, &root, name);
        projects.push((root, ids, address));
    }
    installation.seed_server_profile().await;
    let control = LocalControl::new(installation.config(), "windows-df423f");
    let mut server = installation
        .command()
        .env("SVODE_DF423_TRACE", "1")
        .spawn()
        .unwrap();
    let first = ready(&control).await;
    let instance = first.hello().instance_id;
    let process = FixtureProcess::observe(&installation, &control, &first).await;
    assert_eq!(server.id(), Some(process.pid));
    println!(
        "DF423F --fixture-foreground Interface PID={} instance={instance}",
        process.pid
    );
    let mut homes = Vec::new();
    let mut actor_event = false;
    let mut git_event = false;
    for (step, index) in [0, 1, 2, 0, 0, 0].into_iter().enumerate() {
        let (root, ids, expected) = &projects[index];
        let client = control.join_only().await.unwrap().unwrap();
        assert_eq!(client.hello().instance_id, instance);
        let address = open(&client, root).await.unwrap();
        assert_eq!(&address, expected);
        if step == 0 {
            client
                .set_signal_interest(project_scope(&address), Capability::Actors, true)
                .await
                .unwrap();
        }
        let scopes = ids
            .iter()
            .map(|id| RequestAddress::Space {
                project: address.clone(),
                space_id: id.clone(),
            })
            .collect::<Vec<_>>();
        for (i, scope) in scopes.iter().enumerate() {
            client
                .set_signal_interest(scope.clone(), Capability::Pages, true)
                .await
                .unwrap();
            if step == 0 && i == 0 {
                client
                    .set_signal_interest(scope.clone(), Capability::Git, true)
                    .await
                    .unwrap();
            }
            call(&client, scope.clone(), "watch_space", json!({})).await;
            if step == 0 && i == 0 {
                let project = project_scope(&address);
                let initial = signal(&client, &project, "actors:invalidated", 6).await;
                println!("DF423F initial actors={initial}");
                timeout(Duration::from_secs(10), async {
                    while timeout(Duration::from_millis(750), client.next_signal())
                        .await
                        .is_ok()
                    {}
                })
                .await
                .expect("quiet period");
                println!("DF423F changing user.email");
                git(
                    root,
                    &["config", "--local", "user.email", "changed@example.test"],
                );
                actor_event = signal(&client, &project, "actors:invalidated", 6).await;
                println!("DF423F user.email actors={actor_event}, changing HEAD");
                git(root, &["commit", "--allow-empty", "-qm", "DF423F HEAD"]);
                git_event = signal(&client, scope, "git:committed", 8).await;
                println!("DF423F external HEAD git:committed={git_event}");
            }
        }
        assert!(
            call(&client, space(&address), "list_tree_children", json!({}))
                .await
                .is_array()
        );
        assert!(
            page(&client, &address).await.unwrap()["body"]
                .as_str()
                .unwrap()
                .contains("Project")
        );
        println!(
            "DF423F step={step} project={index} watch_space={} tree+README OK HANDLE={}",
            ids.len(),
            count(&process)
        );
        if step >= 3 {
            let report = call(
                &client,
                space(&address),
                "git_sync",
                json!({"background":false}),
            )
            .await;
            assert_eq!(
                report["type"], "success",
                "Git sync result {:?}",
                report["type"]
            );
            println!("DF423F Git {} success", step - 2);
        }
        for scope in scopes {
            call(&client, scope, "unwatch_space", json!({})).await;
        }
        client.close().await.unwrap();
        sleep(Duration::from_secs(2)).await;
        let handles = count(&process);
        assert_eq!(status(&first).await.unwrap().instance_id, instance);
        println!("DF423F Home after 2s step={step} HANDLE={handles}");
        if step >= 2 {
            homes.push(handles);
        }
    }
    println!("DF423F warm baseline+3 Home HANDLE={homes:?}");
    let (a, _, address) = &projects[0];
    let last = control.join_only().await.unwrap().unwrap();
    assert_eq!(last.hello().instance_id, instance);
    assert_eq!(&open(&last, a).await.unwrap(), address);
    assert!(
        call(&last, space(address), "list_tree_children", json!({}))
            .await
            .is_array()
    );
    assert_eq!(page(&last, address).await.unwrap()["body"], "Project A");
    println!("DF423F new Interface Hello + tree + README same instance");
    let agent = local::connect_agent_with_context(
        installation.config(),
        Placement::Standalone,
        "windows-df423f",
        svode_protocol::AgentHelloContext {
            project_path: Some(a.to_str().unwrap().into()),
            caller_cwd: Some(a.to_str().unwrap().into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(agent.hello().instance_id, instance);
    let catalog = agent.agent_catalogue().await.unwrap();
    assert!(
        catalog
            .iter()
            .any(|tool| tool.definition["name"] == "read_page")
    );
    println!(
        "DF423F Agent bridge same instance, catalogue={} includes read_page",
        catalog.len()
    );
    agent.close().await.unwrap();
    last.close().await.unwrap();
    assert!(matches!(
        request_stop(&first, None).await.unwrap(),
        StopOutcome::Stopping
    ));
    process.exited(0).await;
    assert!(server.wait().await.unwrap().success());
    println!("DF423F clean Stop, exit 0");
    assert!(
        actor_event || git_event,
        "No Git change delivered on the Interface"
    );
}
