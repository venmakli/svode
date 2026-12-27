#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use svode_protocol::{ClientClass, ClientHello, SUPPORTED_GENERATIONS};
use svode_runtime::ChannelRegistry;
use svode_runtime::channel::{ChannelClient, ChannelResources, serve_channel};
use svode_runtime::identity::RuntimeHost;
use svode_runtime::local::control::{ControlError, LocalControl};
use svode_runtime::local::{self, LocalError, LocalOwner, LocalStart, OwnerIdentity, Placement};
use uuid::Uuid;

const PROCESS_ENV: &str = "SVODE_LOCAL_RUNTIME_TEST_PROCESS";
const ROOT_ENV: &str = "SVODE_LOCAL_RUNTIME_TEST_ROOT";
const RESULT_ENV: &str = "SVODE_LOCAL_RUNTIME_TEST_RESULT";

#[derive(Debug, Deserialize, Serialize)]
enum Evidence {
    Listener(OwnerIdentity),
    Attached(Uuid),
    Desktop(OwnerIdentity),
    Refused(OwnerIdentity),
}

struct Fixture {
    root: tempfile::TempDir,
    host: Arc<RuntimeHost>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("svr-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::create_dir(root.path().join("project")).unwrap();
        let host = Arc::new(RuntimeHost::open(&root.path().join("config")).unwrap());
        Self { root, host }
    }

    fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }

    fn process(&self, name: &'static str, role: &str) -> TestProcess {
        TestProcess::spawn(
            Command::new(std::env::current_exe().unwrap()),
            self.root.path(),
            name,
            role,
        )
    }

    fn state_path(&self) -> PathBuf {
        self.host.config_dir().join(".rt")
    }
}

struct TestProcess {
    process: Child,
    result: PathBuf,
}

impl TestProcess {
    fn spawn(mut command: Command, root: &Path, name: &str, role: &str) -> Self {
        let result = root.join(name);
        let process = command
            .args(["--exact", "local_runtime_process"])
            .env(PROCESS_ENV, role)
            .env(ROOT_ENV, root)
            .env(RESULT_ENV, &result)
            .spawn()
            .unwrap();
        Self { process, result }
    }

    fn evidence(&mut self) -> Evidence {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(bytes) = fs::read(&self.result) {
                return serde_json::from_slice(&bytes).unwrap();
            }
            if let Some(status) = self.process.try_wait().unwrap() {
                assert!(
                    self.result.exists(),
                    "test process exited before publishing evidence: {status}"
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "test process did not publish evidence: {}",
            self.result.display()
        )
    }

    fn kill(&mut self) {
        if self.process.try_wait().unwrap().is_none() {
            self.process.kill().unwrap();
            self.process.wait().unwrap();
        }
    }
}

impl Drop for TestProcess {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn report(path: &Path, evidence: Evidence) {
    let pending = path.with_extension("pending");
    fs::write(&pending, serde_json::to_vec(&evidence).unwrap()).unwrap();
    fs::rename(pending, path).unwrap();
}

async fn handshake(stream: tokio::net::UnixStream) -> Uuid {
    let client = ChannelClient::connect(
        stream,
        ClientHello {
            generations: SUPPORTED_GENERATIONS,
            client_class: ClientClass::Desktop,
            build: "local-runtime-test".into(),
        },
    )
    .await
    .unwrap();
    assert!(client.hello().capabilities.is_empty());
    assert_eq!(
        client.hello().projection,
        svode_protocol::Projection::Interface
    );
    client.hello().instance_id
}

#[tokio::test]
async fn local_runtime_process() {
    let Ok(role) = std::env::var(PROCESS_ENV) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
    let result = PathBuf::from(std::env::var_os(RESULT_ENV).unwrap());
    let host = Arc::new(RuntimeHost::open(&root.join("config")).unwrap());
    let project = root.join("project");

    if role == "desktop" {
        let owner = LocalOwner::embedded(&host).unwrap();
        let _claim = owner.claim_project(&project).unwrap();
        report(&result, Evidence::Desktop(owner.identity()));
        std::future::pending::<()>().await;
        return;
    }

    match local::start_or_connect(host.clone()).await.unwrap() {
        LocalStart::Serve(listener) => {
            let claim = match listener.owner().claim_project(&project) {
                Ok(claim) => claim,
                Err(LocalError::ProjectOwned(owner)) => {
                    report(&result, Evidence::Refused(owner));
                    return;
                }
                Err(error) => panic!("project claim failed: {error}"),
            };
            report(&result, Evidence::Listener(listener.owner().identity()));
            let _claim = claim;
            loop {
                let (stream, connection) = listener.accept().await.unwrap();
                let host = host.clone();
                tokio::spawn(async move {
                    serve_channel(
                        stream,
                        &host,
                        &connection,
                        &ChannelRegistry::new([]),
                        "local-runtime-test",
                        |_, _, _| false,
                        ChannelResources::default(),
                    )
                    .await
                    .unwrap();
                });
            }
        }
        LocalStart::Connected(stream) => {
            report(&result, Evidence::Attached(handshake(stream).await))
        }
    }
}

fn project_file(state: &Path, project: &Path) -> PathBuf {
    let metadata = fs::metadata(project).unwrap();
    state.join(format!("p-{:x}-{:x}", metadata.dev(), metadata.ino()))
}

#[tokio::test]
async fn fresh_installation_starts_and_reconnects_under_group_writable_umask() {
    let fixture = tempfile::Builder::new()
        .prefix("svr-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = fixture.path();
    fs::create_dir(root.join("project")).unwrap();
    let config = root.join("config");
    assert!(!config.exists());

    // Both independent hosts start with a normal group-writable umask, with
    // no pre-created private config directory or process-wide umask change.
    let start = |name| {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "umask 0002; exec \"$@\"", "local-runtime-umask"])
            .arg(std::env::current_exe().unwrap());
        TestProcess::spawn(command, root, name, "start")
    };
    let mut first = start("first");
    let Evidence::Listener(owner) = first.evidence() else {
        panic!("the first process must own the fresh installation");
    };
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&config), 0o700);
    assert_eq!(mode(&config.join(".rt")), 0o700);

    let mut second = start("second");
    let Evidence::Attached(joined) = second.evidence() else {
        panic!("the second process must reconnect to the same installation");
    };
    assert_eq!(joined, owner.instance_id);
    assert!(second.process.wait().unwrap().success());
    assert_eq!(
        handshake(local::connect(&config).await.unwrap()).await,
        owner.instance_id
    );
    assert_eq!(mode(&config), 0o700);
}

#[tokio::test]
async fn processes_share_one_socket_and_recover_locks_after_sigkill() {
    let fixture = Fixture::new();
    let mut first = fixture.process("first", "start");
    let mut second = fixture.process("second", "start");
    let (listener, identity) = match (first.evidence(), second.evidence()) {
        (Evidence::Listener(owner), Evidence::Attached(joined)) => {
            assert_eq!(owner.instance_id, joined);
            (&mut first, owner)
        }
        (Evidence::Attached(joined), Evidence::Listener(owner)) => {
            assert_eq!(owner.instance_id, joined);
            (&mut second, owner)
        }
        evidence => panic!("one listener and one attachment required: {evidence:?}"),
    };
    let state = fixture.state_path();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&state), 0o700);
    assert_eq!(mode(&state.join("s")), 0o600);
    assert_eq!(mode(&state.join("d")), 0o600);
    assert_eq!(
        handshake(local::connect(fixture.host.config_dir()).await.unwrap()).await,
        identity.instance_id
    );
    let alias = fixture.root.path().join("config-alias");
    symlink(fixture.host.config_dir(), &alias).unwrap();
    assert_eq!(
        handshake(local::connect(&alias).await.unwrap()).await,
        identity.instance_id
    );
    let inspector = LocalOwner::embedded(&fixture.host).unwrap();
    assert_eq!(
        inspector.project_owner(&fixture.project()).unwrap(),
        Some(identity)
    );
    assert!(inspector.instance_alive(identity.instance_id).unwrap());
    let file = project_file(&state, &fixture.project());
    let project_inode = fs::metadata(&file).unwrap().ino();
    let election_inode = fs::metadata(state.join("d")).unwrap().ino();
    listener.kill();
    assert!(
        state.join("s").exists(),
        "SIGKILL leaves the socket pathname"
    );
    assert!(!inspector.instance_alive(identity.instance_id).unwrap());
    assert_eq!(inspector.project_owner(&fixture.project()).unwrap(), None);

    let mut restarted = fixture.process("restarted", "start");
    let Evidence::Listener(recovered) = restarted.evidence() else {
        panic!("a new process must recover the abandoned socket");
    };
    assert_ne!(recovered.instance_id, identity.instance_id);
    assert_eq!(fs::metadata(&file).unwrap().ino(), project_inode);
    assert_eq!(fs::metadata(state.join("d")).unwrap().ino(), election_inode);
    assert_eq!(
        handshake(local::connect(fixture.host.config_dir()).await.unwrap()).await,
        recovered.instance_id
    );
}

#[tokio::test]
async fn listener_shutdown_keeps_instance_elected_until_accepted_channels_close() {
    let fixture = Fixture::new();
    let LocalStart::Serve(listener) = local::start_or_connect(fixture.host.clone()).await.unwrap()
    else {
        panic!("the fixture must elect its first instance");
    };
    let instance = listener.owner().identity().instance_id;
    let _client = local::connect(fixture.host.config_dir()).await.unwrap();
    let (channel, _) = listener.accept().await.unwrap();
    drop(listener);
    let observer_host = RuntimeHost::open(fixture.host.config_dir()).unwrap();
    let observer = LocalOwner::embedded(&observer_host).unwrap();
    assert!(observer.instance_alive(instance).unwrap());
    assert!(!fixture.state_path().join("s").exists());
    let election_path = fixture.state_path().join("d");
    let election = OpenOptions::new()
        .read(true)
        .write(true)
        .open(election_path)
        .unwrap();
    assert!(matches!(
        election.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(channel);
    assert!(!observer.instance_alive(instance).unwrap());
    election.try_lock().unwrap();
}

#[tokio::test]
async fn standalone_refuses_desktop_owned_project_until_desktop_dies() {
    let fixture = Fixture::new();
    let mut desktop = fixture.process("desktop", "desktop");
    let Evidence::Desktop(owner) = desktop.evidence() else {
        panic!("embedded process did not claim the project");
    };
    assert_eq!(owner.placement, Placement::Desktop);
    let mut attempt = fixture.process("attempt", "start");
    let Evidence::Refused(refused) = attempt.evidence() else {
        panic!("standalone took a project still served by Desktop");
    };
    assert_eq!(refused, owner);
    assert!(attempt.process.wait().unwrap().success());
    desktop.kill();

    let mut retry = fixture.process("retry", "start");
    let Evidence::Listener(recovered) = retry.evidence() else {
        panic!("an explicit retry must recover the released project");
    };
    assert_eq!(recovered.placement, Placement::Standalone);
}

#[test]
fn unknown_owner_is_rejected_and_folder_aliases_share_one_claim() {
    let fixture = Fixture::new();
    let observer = LocalOwner::embedded(&fixture.host).unwrap();
    let project = fixture.project();
    assert_eq!(observer.project_owner(&project).unwrap(), None);

    let file_path = project_file(&fixture.state_path(), &project);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&file_path)
        .unwrap();
    file.try_lock().unwrap();
    fs::write(file_path, b"unreadable owner evidence").unwrap();
    assert!(matches!(
        observer.claim_project(&project),
        Err(LocalError::UnknownOwner(_))
    ));
    assert!(matches!(
        observer.project_owner(&project),
        Err(LocalError::UnknownOwner(_))
    ));
    // A concurrent fork can briefly inherit the description.
    file.unlock().unwrap();
    drop(file);

    let alias = fixture.root.path().join("alias");
    symlink(&project, &alias).unwrap();
    let own = observer.claim_project(&project).unwrap();
    let alias_claim = observer.claim_project(&alias).unwrap();
    let contender_host = RuntimeHost::open(fixture.host.config_dir()).unwrap();
    let contender = LocalOwner::embedded(&contender_host).unwrap();
    assert!(
        matches!(contender.claim_project(&alias), Err(LocalError::ProjectOwned(owner)) if owner == observer.identity())
    );
    let renamed = fixture.root.path().join("renamed");
    fs::rename(&project, &renamed).unwrap();
    assert!(matches!(
        contender.claim_project(&renamed),
        Err(LocalError::ProjectOwned(_))
    ));
    drop(own);
    assert!(matches!(
        contender.claim_project(&renamed),
        Err(LocalError::ProjectOwned(_))
    ));
    drop(alias_claim);
    assert!(contender.claim_project(&renamed).is_ok());
}

#[derive(Default)]
struct ProjectHost {
    repairs: std::sync::atomic::AtomicUsize,
}

impl svode_runtime::project_runtime::ProjectHost for ProjectHost {
    async fn repair_project(&self, _: &Path) {
        self.repairs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    async fn repair_scope(&self, _: &Path, _: &Path) {}
    async fn release_index_keys(&self, _: Vec<svode_core::index::IndexKey>) {}
    async fn space_unready(&self, _: svode_core::index::IndexKey) {}
    fn publish(&self, _: svode_runtime::signals::ProjectSignal) {}
    fn commit_creations(&self, _: &Path) {}
}

#[tokio::test]
async fn project_service_checks_the_claim_and_holds_it_through_lifecycle() {
    use std::sync::atomic::Ordering;
    use svode_runtime::error::AppError;
    use svode_runtime::project_runtime::ProjectRuntime;

    let fixture = Fixture::new();
    let runtime = ProjectRuntime::default();
    let effects = ProjectHost::default();
    let owner = LocalOwner::embedded(&fixture.host).unwrap();
    let project = fixture.project();
    let lease = owner.claim_project(&project).unwrap();
    let live_turn = lease.clone();
    let wrong = fixture.root.path().join("other-project");
    fs::create_dir(&wrong).unwrap();
    assert!(matches!(
        runtime
            .open_claimed_project(&effects, &wrong, lease.clone())
            .await,
        Err(AppError::LocalOwnership(LocalError::WrongProject(_)))
    ));
    assert_eq!(effects.repairs.load(Ordering::Relaxed), 0);
    let _project_open = runtime
        .open_claimed_project(&effects, &project, lease)
        .await;
    assert_eq!(effects.repairs.load(Ordering::Relaxed), 1);
    let canonical = project.canonicalize().unwrap();
    let repository_hold = runtime.hold_repository(&canonical).unwrap();
    let alias = fixture.root.path().join("repository-alias");
    symlink(&project, &alias).unwrap();
    let alias_hold = runtime.hold_repository(&alias).unwrap();
    let inspector_host = RuntimeHost::open(fixture.host.config_dir()).unwrap();
    let inspector = LocalOwner::embedded(&inspector_host).unwrap();
    assert!(matches!(
        inspector.claim_project(&project),
        Err(LocalError::ProjectOwned(_))
    ));

    runtime
        .close_project_if(&effects, &project, false, || false)
        .await;
    assert!(matches!(
        inspector.claim_project(&project),
        Err(LocalError::ProjectOwned(_))
    ));
    runtime.close_project(&effects, &project, false).await;
    assert!(matches!(
        inspector.claim_project(&project),
        Err(LocalError::ProjectOwned(_))
    ));
    drop(live_turn);
    drop(repository_hold);
    assert!(matches!(
        inspector.claim_project(&project),
        Err(LocalError::ProjectOwned(_))
    ));
    drop(alias_hold);
    assert!(inspector.claim_project(&project).is_ok());
}

#[tokio::test]
async fn local_control_installed_start_refuses_noninstalled_configuration_before_effects() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("noninstalled-config");
    let control = LocalControl::installed(&config, "test");
    assert!(matches!(
        control.join_only().await,
        Err(ControlError::InvalidBootstrap)
    ));
    assert!(matches!(
        control.start_or_join_installed().await,
        Err(ControlError::InvalidBootstrap)
    ));
    assert!(matches!(
        control
            .start_or_join(&std::env::current_exe().unwrap())
            .await,
        Err(ControlError::InvalidBootstrap)
    ));
    assert!(!config.exists());
}

#[tokio::test]
async fn local_control_refuses_unavailable_owner_until_its_lease_is_released() {
    let fixture = Fixture::new();
    let config = fixture.host.config_dir();
    let control = LocalControl::new(config, "test");
    let LocalStart::Serve(listener) = local::start_or_connect(fixture.host.clone()).await.unwrap()
    else {
        panic!("isolated listener")
    };
    // A missing endpoint cannot prove a runtime's owner stopped. Hold the
    // actual election lease without a reachable socket.
    fs::remove_file(fixture.state_path().join("s")).unwrap();
    assert!(matches!(
        control.join_only().await,
        Err(ControlError::OwnerUnavailable)
    ));
    assert!(matches!(
        control.status().await,
        Err(ControlError::OwnerUnavailable)
    ));
    assert!(matches!(
        control.stop(None).await,
        Err(ControlError::OwnerUnavailable)
    ));
    drop(listener);
    assert!(control.join_only().await.unwrap().is_none());
}

#[tokio::test]
async fn local_control_does_not_accept_a_handshake_for_another_local_caller() {
    use svode_core::runtime::identity::CallerIdentity;
    use svode_protocol::Projection;
    use svode_runtime::Connection;

    let fixture = Fixture::new();
    let control = LocalControl::new(fixture.host.config_dir(), "test");
    let LocalStart::Serve(listener) = local::start_or_connect(fixture.host.clone()).await.unwrap()
    else {
        panic!("isolated listener")
    };
    let host = fixture.host.clone();
    let serving = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        // Synthetic mismatched authenticated caller in an isolated fixture:
        // the client must validate the repository's existing local identity.
        let connection = Connection::authenticated(
            Projection::Interface,
            CallerIdentity {
                participant_id: host.identity().owner().participant_id,
                device_id: Uuid::new_v4(),
            },
        );
        let _ = serve_channel(
            stream,
            &host,
            &connection,
            &ChannelRegistry::new([]),
            "test",
            |_, _, _| false,
            ChannelResources::default(),
        )
        .await;
    });
    assert!(matches!(
        control.join_only().await,
        Err(ControlError::UnknownOwner)
    ));
    serving.await.unwrap();
}
