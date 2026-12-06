//! Native Windows proof of the actual standalone placement, not a pipe mock.
#![cfg(windows)]

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_core::project::{registry, scaffold};
use svode_core::runtime::{device, identity::DeviceIdentity};
use svode_runtime::channel::{
    ChannelClient, ChannelError, ClientClass, ClientHello, Rejection, RequestAddress,
    SUPPORTED_GENERATIONS,
};
use svode_runtime::identity::{ProjectAddress, RuntimeHost};
use svode_runtime::lifecycle::{StopOutcome, Supervisor};
use svode_runtime::local::{self, LocalError, LocalOwner, Placement, control::LocalControl};
use svode_runtime::{Capability, Projection, RuntimeError};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const BINARY: &str = env!("CARGO_BIN_EXE_svode-server");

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

    fn command(&self) -> Command {
        let binary = std::env::var_os("SVODE_TEST_SERVER")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(BINARY));
        let mut command = Command::new(binary);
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
            svode_runtime::project_open::OPEN_OPERATION,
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
        let observer = LocalOwner::embedded(&host).unwrap();
        let control = LocalControl::new(installation.config(), "windows-fixture");
        assert!(control.join_only().await.unwrap().is_none());

        let (mut server, client) = elect_two(&installation, &control).await;
        let old = client.hello().instance_id;
        let other_client = control.join_only().await.unwrap().unwrap();
        assert_eq!(other_client.hello().instance_id, old);
        assert_eq!(client.hello().caller, host.identity().owner());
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
