#![cfg(any(target_os = "linux", target_os = "macos"))]

// An explicit native manager proof, separate from CI's foreground managed
// process tests. No product installation, projects or persistent service.
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use svode_core::project::registry;
use svode_core::runtime::{device, identity::RuntimeIdentity};
use svode_runtime::local::control::{LocalControl, status};
use svode_runtime::{Projection, lifecycle::StopOutcome, local};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const BINARY: &str = env!("CARGO_BIN_EXE_svode-server");
const IDENTIFIER: &str = "svode-local-control-test";
const FIXTURE_PROCESS: &str = "SVODE_TEST_LOCAL_CONTROL_PROCESS";

struct Fixture {
    home: tempfile::TempDir,
    config: PathBuf,
    executable: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // Keep the macOS Unix endpoint under sockaddr_un's pathname limit.
        let home = tempfile::Builder::new()
            .prefix("svlc-")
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
        let host = svode_runtime::identity::RuntimeHost::open(&config).unwrap();
        registry::initialize_new_registry(&config).unwrap();
        let owner = local::LocalOwner::elect_for_test(&host).unwrap();
        owner
            .initialize_fresh_routine_discovery_for_test(&host)
            .unwrap();
        drop(owner);
        let executable = home.path().join("svode-server");
        fs::copy(BINARY, &executable).unwrap();
        Self {
            home,
            config,
            executable,
        }
    }

    fn client(&self, name: &str) -> Client {
        let ready = self.home.path().join(name);
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "native_local_control_client", "--nocapture"])
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_DATA_HOME", self.home.path().join("data"))
            .env(device::PRODUCT_IDENTIFIER_ENV, IDENTIFIER)
            .env(FIXTURE_PROCESS, &ready)
            .env("SVODE_TEST_LOCAL_CONTROL_BINARY", &self.executable)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Client { ready, child }
    }

    async fn wait_for_idle(&self) {
        timeout(Duration::from_secs(10), async {
            while local::server_lease_held(&self.config).await.unwrap() {
                sleep(Duration::from_millis(30)).await
            }
        })
        .await
        .expect("the isolated on-demand server must exit");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // No wildcard or product label. Remove only this isolated transient
        // job, including on assertion failure. Detached Linux fixtures retire
        // themselves when their clients are dropped.
        let Ok(machine) = RuntimeIdentity::read_machine(&self.config) else {
            return;
        };
        #[cfg(target_os = "macos")]
        {
            // SAFETY: geteuid accesses no caller memory.
            let uid = unsafe { libc::geteuid() };
            for domain in [format!("gui/{uid}"), format!("user/{uid}")] {
                let target = format!("{domain}/app.svode.demand.{}", machine.id);
                let _ = std::process::Command::new("/bin/launchctl")
                    .args(["bootout", &target])
                    .output();
            }
        }
        #[cfg(target_os = "linux")]
        {
            let unit = format!("svode-demand-{}.service", machine.id);
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "stop", &unit])
                .output();
        }
    }
}

struct Client {
    ready: PathBuf,
    child: Child,
}

impl Client {
    async fn evidence(&mut self) -> Value {
        timeout(Duration::from_secs(50), async {
            loop {
                if let Ok(bytes) = fs::read(&self.ready) {
                    break serde_json::from_slice(&bytes).unwrap();
                }
                assert!(
                    self.child.try_wait().unwrap().is_none(),
                    "native client exited before admission"
                );
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("native client admission deadline")
    }

    async fn detach(mut self) {
        fs::write(self.ready.with_extension("detach"), []).unwrap();
        assert!(
            timeout(Duration::from_secs(5), self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_local_control_client() {
    let Some(ready) = std::env::var_os(FIXTURE_PROCESS).map(PathBuf::from) else {
        return;
    };
    let executable = PathBuf::from(std::env::var_os("SVODE_TEST_LOCAL_CONTROL_BINARY").unwrap());
    let config = device::config_dir().unwrap();
    let control = LocalControl::new(config, "local-native-test");
    let channel = control.start_or_join(&executable).await.unwrap();
    assert_eq!(channel.hello().projection, Projection::Interface);
    let result = json!({
        "instance": channel.hello().instance_id,
        "machine": channel.hello().machine.id,
        "caller": channel.hello().caller,
    });
    fs::write(
        ready.with_extension("next"),
        serde_json::to_vec(&result).unwrap(),
    )
    .unwrap();
    fs::rename(ready.with_extension("next"), &ready).unwrap();
    timeout(Duration::from_secs(40), async {
        while !ready.with_extension("detach").exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // The explicit start/join channel must remain alive for its first host action,
    // independent of the bootstrap process's lifetime.
    if ready.file_name().unwrap() == "replacement" {
        timeout(Duration::from_secs(5), channel.closed())
            .await
            .unwrap();
    } else {
        assert_eq!(
            status(&channel).await.unwrap().instance_id,
            channel.hello().instance_id
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a native OS user manager; run explicitly on an isolated native fixture"]
async fn native_manager_explicit_start_or_join_is_single_and_retains_the_channel() {
    let fixture = Fixture::new();
    let control = LocalControl::new(&fixture.config, "native-observer");
    assert!(control.status().await.unwrap().is_none());
    assert!(control.stop(None).await.unwrap().is_none());
    assert!(!fixture.config.exists());
    let mut first = fixture.client("first");
    let mut second = fixture.client("second");
    let (a, b) = tokio::join!(first.evidence(), second.evidence());
    assert_eq!(a, b);
    // The returned clients have already retired their transient bootstrap
    // processes. The runtime must still be serving after its idle grace.
    sleep(Duration::from_millis(3400)).await;
    let channel = control.join_only().await.unwrap().unwrap();
    assert_eq!(json!(channel.hello().instance_id), a["instance"]);
    assert_eq!(json!(channel.hello().caller), a["caller"]);
    drop(channel);
    assert!(registry::read(&fixture.config).unwrap().spaces.is_empty());
    assert!(!fixture.config.join(".rt/service.json").exists());
    let demand: Value =
        serde_json::from_slice(&fs::read(fixture.config.join(".rt/demand.json")).unwrap()).unwrap();
    assert_eq!(demand["paths"], json!([]));
    assert!(!fixture.home.path().join(".svode/current").exists());
    first.detach().await;
    assert_eq!(
        json!(control.status().await.unwrap().unwrap().instance_id),
        a["instance"]
    );
    second.detach().await;
    fixture.wait_for_idle().await;
    assert!(control.join_only().await.unwrap().is_none());
    assert!(control.status().await.unwrap().is_none());
    assert!(control.stop(None).await.unwrap().is_none());
    assert!(!local::server_lease_held(&fixture.config).await.unwrap());

    let mut replacement = fixture.client("replacement");
    let next = replacement.evidence().await;
    assert_ne!(next["instance"], a["instance"]);
    assert_eq!(next["machine"], a["machine"]);
    assert_eq!(next["caller"], a["caller"]);
    assert_eq!(
        control.stop(None).await.unwrap(),
        Some(StopOutcome::Stopping)
    );
    fixture.wait_for_idle().await;
    replacement.detach().await;
    assert!(control.join_only().await.unwrap().is_none());
}
