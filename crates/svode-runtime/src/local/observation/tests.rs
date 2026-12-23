use super::*;
use crate::{
    channel::RequestAddress,
    identity::RuntimeHost,
    lifecycle::{
        BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
        Work,
    },
    local::{LocalStart, control::control_tests::install, start_or_connect},
};
use std::fs;
use std::os::unix::fs::symlink;
use std::sync::Arc;
use tokio::process::Command;

const CHILD: &str = "SVODE_OBSERVATION_TEST_CONFIG";

fn lifecycle(id: Uuid) -> Lifecycle {
    Lifecycle::new(
        id,
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Foreground,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::ForegroundProcess,
            action: OwnerAction::ConnectExplicitly,
        },
    )
}

#[tokio::test]
#[ignore = "only run as the selected child of passive_observation_reconnects"]
async fn observation_child() {
    let config = PathBuf::from(std::env::var_os(CHILD).unwrap());
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
        panic!("no election");
    };
    let mut observation = ObservationServer::bind(&listener).await.unwrap();
    let runtime = lifecycle(host.identity().instance_id);
    let work = runtime
        .admit(Work::AgentTurn {
            agent: "private-name".into(),
            session: None,
            cwd: config.clone(),
        })
        .unwrap();
    let mut hold = Some(work);
    fs::write(config.join("ready"), "").unwrap();
    loop {
        tokio::select! {
            result = observation.step(&runtime, 0) => result.unwrap(),
            _ = tokio::time::sleep(Duration::from_millis(10)), if hold.is_some() => {
                if config.join("finish").exists() {
                    hold.take();
                    fs::write(config.join("finished"), "").unwrap();
                }
            }
        }
    }
}

async fn start(layout: &Layout, config: &Path) -> tokio::process::Child {
    let name = concat!(module_path!(), "::observation_child")
        .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
        .unwrap();
    let mut child = Command::new(svode_install::select_installed_server(layout).unwrap())
        .args(["--ignored", "--exact", name])
        .env(CHILD, config)
        .env("HOME", config.parent().unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    timeout(Duration::from_secs(30), async {
        while !config.join("ready").exists() {
            assert!(child.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    fs::remove_file(config.join("ready")).unwrap();
    child
}

#[tokio::test]
async fn passive_observation_reconnects_only_to_a_verified_current_generation() {
    let tmp = tempfile::Builder::new()
        .prefix("sv-o-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let config = home.join("config");
    let mut observer = ServerObserver::new(config.clone());
    // The test home is not the native effective account's installed selection.
    assert_eq!(observer.refresh().await, ServerState::Unknown);
    let empty = Layout::at(home.join(".svode"));
    assert_eq!(
        observer.read(empty.clone(), None, false).await,
        Some(ServerState::Stopped)
    );
    assert!(!config.exists() && !empty.root().exists());
    let layout = install(&home);
    let generation = fs::read_link(layout.root().join("current")).unwrap();
    symlink(&generation, layout.root().join("standalone")).unwrap();
    let mut child = start(&layout, &config).await;
    assert_eq!(
        observer.read(layout.clone(), None, false).await,
        Some(ServerState::Unsupported)
    );
    let record = layout.root().join(&generation).join("runtime.json");
    let mut bytes: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    bytes["localObservation"] = true.into();
    fs::write(&record, serde_json::to_vec(&bytes).unwrap()).unwrap();
    let Some(ServerState::Running { snapshot, .. }) =
        observer.read(layout.clone(), None, false).await
    else {
        panic!("missing initial state");
    };
    let first = snapshot.instance_id;
    assert_eq!(snapshot.clients, 0);
    assert_eq!(snapshot.counts.agents, 1);
    assert!(
        !serde_json::to_string(&snapshot)
            .unwrap()
            .contains("private-name")
    );
    let stream = observer.stream.take();
    let Some(ServerState::Running { snapshot, .. }) =
        observer.read(layout.clone(), stream, true).await
    else {
        panic!("missing inventory");
    };
    let status = snapshot.inventory.unwrap();
    assert_eq!(status.instance_id, first);
    assert_eq!(status.work.len(), 1);
    assert!(!status.confirmation.is_empty());
    fs::write(config.join("finish"), "").unwrap();
    timeout(Duration::from_secs(3), async {
        while !config.join("finished").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let stream = observer.stream.take();
    let Some(ServerState::Running { snapshot, .. }) =
        observer.read(layout.clone(), stream, false).await
    else {
        panic!("lost owner");
    };
    assert_eq!(snapshot.counts.agents, 0);
    let stale = observer.stream.take();
    child.kill().await.unwrap();
    assert_eq!(
        observer.read(layout.clone(), None, false).await,
        Some(ServerState::Stopped)
    );
    let mut replacement = start(&layout, &config).await;
    assert!(observer.read(layout.clone(), stale, false).await.is_none());
    assert!(!verify_server_instance(&config, first).await.unwrap());
    let Some(ServerState::Running { snapshot, .. }) =
        observer.read(layout.clone(), None, false).await
    else {
        panic!("missing replacement");
    };
    assert_ne!(snapshot.instance_id, first);
    let stream = observer.stream.take();
    fs::remove_file(layout.root().join("current")).unwrap();
    assert!(observer.read(layout, stream, false).await.is_none());
    replacement.kill().await.unwrap();
}

#[tokio::test]
async fn passive_observation_readback_is_not_work_or_automation_authority() {
    let root = tempfile::tempdir().unwrap();
    let host = RuntimeHost::open(root.path()).unwrap();
    let project = host.local_project_address("test".into());
    let owner = lifecycle(host.identity().instance_id);
    let read = owner
        .admit_project_observation(
            "read_page".into(),
            RequestAddress::Project {
                project: project.clone(),
            },
        )
        .unwrap();
    let status = owner.status();
    for _ in 0..16 {
        let snapshot = owner.passive_snapshot(0, true);
        assert!(snapshot.reading);
        assert_eq!(snapshot.counts, WorkCounts::default());
        assert_eq!(snapshot.inventory, Some(status.clone()));
        assert!(owner.check_automatic_project(&project, &|| false).is_err());
        assert!(!owner.stop_if_idle());
    }
    drop(read);
    assert!(!owner.passive_snapshot(0, false).reading);
    assert!(owner.stop_if_idle());
    assert!(owner.passive_snapshot(0, false).stopping);
}
