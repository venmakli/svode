#![cfg(any(target_os = "linux", target_os = "macos"))]

#[cfg(target_os = "macos")]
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
use svode_install::{Layout, REMOTE_AGENT_BINARY, RuntimeKind, RuntimeRecord};
use svode_runtime::RuntimeError;
use svode_runtime::channel::{
    ChannelClient, ChannelError, ClientClass, ClientHello, RequestAddress, SUPPORTED_GENERATIONS,
};
use svode_runtime::identity::{ProjectAddress, RuntimeHost};
use svode_runtime::lifecycle::{
    BootStart, LifecycleStatus, RuntimeMode, STATUS_OPERATION, Supervisor,
};
use svode_runtime::local::{self, LocalOwner, Placement};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const IDENTIFIER: &str = "svode-service-test";
const BINARY: &str = env!("CARGO_BIN_EXE_svode-remote-agent");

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
        let runtime = RuntimeHost::open(&config).unwrap();
        let layout = Layout::at(home.path().join(".svode"));
        let version = layout.root().join("runtimes/fixture");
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
        let fixture = std::env::var_os("SVODE_TEST_REMOTE_AGENT").unwrap_or_else(|| BINARY.into());
        // Keep subprocesses isolated from sidecar copies made by the Desktop build.
        let binary = binaries.join(REMOTE_AGENT_BINARY);
        fs::copy(fixture, &binary).unwrap();
        if kind == RuntimeKind::Desktop {
            symlink(REMOTE_AGENT_BINARY, binaries.join("svode")).unwrap();
        }
        symlink("runtimes/fixture", layout.root().join("current")).unwrap();
        Self {
            home,
            config,
            runtime,
            binary,
        }
    }

    fn project(&self, name: &str) -> (PathBuf, ProjectAddress) {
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
        registry::add(&self.config, name, project.to_str().unwrap()).unwrap();
        (project, self.runtime.local_project_address(name.to_owned()))
    }

    async fn seed(&self, projects: &[&ProjectAddress]) {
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
        self.command()
            .arg("--serve-permanent")
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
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
    timeout(Duration::from_secs(9), async {
        while installation.project_placement(&local_path).is_some() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the unapproved project released its lease after the last client");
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
    let (owned, _) = installation.project("desktop-owned");
    let owner = LocalOwner::embedded(&installation.runtime).unwrap();
    let _lease = owner.claim_project(&owned).unwrap();
    installation.seed(&[]).await;
    let mut process = installation.serve();
    let first = installation.connect().await;
    let output = installation
        .command()
        .args(["start", "--project"])
        .arg(owned)
        .output()
        .await
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("project_runtime_owned"));
    assert_eq!(
        installation.control(&["service", "status"]).await["projects"],
        json!([])
    );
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
