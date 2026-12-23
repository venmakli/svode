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
    if config.join("menu").exists() {
        return menu_child(config, host, *listener, observation).await;
    }
    let mut reveals = observation.indicator_requests();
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
            Some(request) = reveals.recv() => {
                fs::write(config.join("revealed"), "").unwrap();
                let _ = request.send(());
            }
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
    let mut observer = ServerObserver::new(config.clone(), "test");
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
    assert_eq!(
        snapshot.counts,
        WorkSummary::Detailed(WorkCounts {
            agents: 1,
            ..Default::default()
        })
    );
    assert!(!config.join("revealed").exists());
    assert!(observer.show_indicator().await);
    assert!(config.join("revealed").exists());
    assert!(!observer.show_indicator().await);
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
    assert_eq!(
        snapshot.counts,
        WorkSummary::Detailed(WorkCounts::default())
    );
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
        assert_eq!(
            snapshot.counts,
            WorkSummary::Detailed(WorkCounts::default())
        );
        assert_eq!(snapshot.inventory.as_deref(), Some(&status));
        assert!(owner.check_automatic_project(&project, &|| false).is_err());
        assert!(!owner.stop_if_idle());
    }
    drop(read);
    assert!(!owner.passive_snapshot(0, false).reading);
    assert!(owner.stop_if_idle());
    assert!(owner.passive_snapshot(0, false).stopping);
}

use super::menu::{MenuSummary, Phase, Reason, StopDialog, StopStep};
use crate::ChannelRegistry;
use crate::channel::{ChannelResources, OperationKey, serve_channel};
use crate::lifecycle::CurrentManualOperation;
use crate::project_runtime::ProjectRuntime;
use svode_core::routines::model::{
    RoutineManualProjection, RoutineManualRequest, RoutineOwnerDescriptor, RoutineOwnerKind,
};

async fn menu_child(
    config: PathBuf,
    host: Arc<RuntimeHost>,
    listener: LocalListener,
    mut observation: ObservationServer,
) {
    let owner = lifecycle(host.identity().instance_id);
    let (_projects, runtime) = if config.join("fence").exists() {
        let (projects, fenced) = ProjectRuntime::prepared_startup_recovery(
            host.clone(),
            listener.owner().clone(),
            owner.status().guarantees,
        )
        .unwrap();
        (Some(projects), fenced)
    } else {
        (None, owner)
    };
    let mut work = None;
    let mut joins = 0;
    let mut clients = JoinSet::new();
    fs::write(config.join("ready"), "").unwrap();
    loop {
        tokio::select! {
            _ = runtime.until_shutdown() => return,
            result = observation.step(&runtime, clients.len()) => result.unwrap(),
            Some(result) = clients.join_next(), if !clients.is_empty() => result.unwrap(),
            accepted = listener.accept() => {
                let (mut io, caller) = accepted.unwrap();
                joins += 1;
                fs::write(config.join("joins"), format!("{joins}")).unwrap();
                let registry = ChannelRegistry::new([]).with_lifecycle(runtime.clone());
                let host = host.clone();
                let lose = config.join("lose").exists();
                clients.spawn(async move {
                    if lose {
                        use crate::framing::{Frame, read_frame, write_frame};
                        // Forward the real Hello and Welcome, then cut the socket
                        // after receiving the mutation with no reply.
                        let (server, mut wire) = tokio::io::duplex(65536);
                        let cut = async {
                            let hello = read_frame(&mut io).await.unwrap().unwrap();
                            write_frame(&mut wire,&hello).await.unwrap();
                            let welcome = read_frame(&mut wire).await.unwrap().unwrap();
                            write_frame(&mut io,&welcome).await.unwrap();
                            let Some(Frame::Json(request)) = read_frame(&mut io).await.unwrap() else { panic!("missing Stop") };
                            assert!(serde_json::to_string(&request).unwrap().contains(crate::lifecycle::STOP_OPERATION));
                            fs::write(host.config_dir().join("lost"), "").unwrap();
                        };
                        tokio::select! {
                            _ = cut => {},
                            _ = serve_channel(server, &host, &caller, &registry, "menu", |_,_,_| false, ChannelResources::default()) => panic!("early exit"),
                        }
                    } else {
                        let _ = serve_channel(io, &host, &caller, &registry, "menu", |_,_,_| false, ChannelResources::default()).await;
                    }
                });
            },
            _ = tokio::time::sleep(Duration::from_millis(10)), if work.is_none() => {
                if config.join("admit").exists() {
                    work = Some(runtime.admit(Work::Operation {
                        operation: "terminal".into(), address: RequestAddress::Host,
                    }).unwrap());
                    fs::write(config.join("admitted"), "").unwrap();
                }
            }
        }
    }
}

fn running(snapshot: Observation) -> ServerState {
    ServerState::Running {
        snapshot,
        generation: "test".into(),
        waiting_for_update: false,
    }
}

#[tokio::test]
async fn menu_counts_each_work_once_and_preserves_partial_information() {
    let root = tempfile::tempdir().unwrap();
    let host = RuntimeHost::open(root.path()).unwrap();
    let id = host.identity().instance_id;
    let owner = lifecycle(id);
    let turn = || Work::AgentTurn {
        agent: "agent".into(),
        session: None,
        cwd: root.path().into(),
    };
    let _a = owner.admit(turn()).unwrap();
    let _b = owner.admit(turn()).unwrap();
    let _routine = owner
        .admit_current_manual_work(
            turn(),
            CurrentManualOperation {
                key: OperationKey {
                    instance_id: id,
                    key: Uuid::new_v4(),
                },
                participant: Uuid::new_v4(),
                project: host.local_project_address("test".into()),
                owner: RoutineOwnerDescriptor {
                    kind: RoutineOwnerKind::Project,
                    space_id: "root".into(),
                    owner_path: ".".into(),
                },
                routine_id: "test".into(),
                request: RoutineManualRequest {
                    confirmed_previous_run_id: None,
                    projection: RoutineManualProjection::Interface,
                    expected_fingerprint: None,
                },
            },
        )
        .unwrap();
    let _app = owner
        .admit(Work::Operation {
            operation: "app".into(),
            address: RequestAddress::Host,
        })
        .unwrap();
    let state = running(owner.passive_snapshot(1, false));
    let menu = MenuSummary::from_state(&state, BootStart::AfterLogin);
    assert!(menu.can_stop());
    assert_eq!(menu.login, BootStart::AfterLogin);
    let summary = menu.running.unwrap();
    assert_eq!(summary.reason, Reason::Work);
    assert_eq!(summary.mode, RuntimeMode::OnDemand);
    assert_eq!(summary.work.total(), owner.status().work.len());
    assert_eq!(
        summary.work,
        WorkSummary::Detailed(WorkCounts {
            agents: 2,
            routines: 1,
            terminals: 0,
            other: 1
        })
    );
    let mut snapshot = owner.passive_snapshot(0, false);
    snapshot.counts = serde_json::from_str(r#"{"total":4}"#).unwrap();
    let menu = MenuSummary::from_state(&running(snapshot), BootStart::Unknown);
    assert_eq!(menu.running.unwrap().work, WorkSummary::Total { total: 4 });
    assert!(serde_json::from_str::<WorkSummary>(r#"{"agents":1}"#).is_err());
}

#[test]
fn menu_explains_holds_and_never_targets_a_stale_or_updating_server() {
    let runtime = lifecycle(Uuid::new_v4());
    let summary = |state| MenuSummary::from_state(&state, BootStart::NotStarted);
    assert!(!MenuSummary::checking().can_stop());
    for state in [
        ServerState::Stopped,
        ServerState::Unknown,
        ServerState::Unsupported,
        ServerState::Switching,
    ] {
        let menu = summary(state);
        assert!(menu.running.is_none());
        assert!(!menu.can_stop());
    }
    let reason = |snapshot| summary(running(snapshot)).running.unwrap().reason;
    assert_eq!(
        reason(runtime.passive_snapshot(1, false)),
        Reason::Connections
    );
    let mut snapshot = runtime.passive_snapshot(0, false);
    assert_eq!(reason(snapshot.clone()), Reason::IdleExit);
    snapshot.reading = true;
    snapshot.recovery = true;
    let holds = summary(running(snapshot.clone())).running.unwrap();
    assert_eq!(holds.reason, Reason::Finishing);
    assert!(holds.reading && holds.recovery);
    assert_eq!(holds.work.total(), 0);
    snapshot.guarantees.mode = RuntimeMode::Permanent;
    assert_eq!(reason(snapshot.clone()), Reason::Permanent);
    for stopping in [false, true] {
        snapshot.stopping = stopping;
        let menu = summary(ServerState::Running {
            generation: "test".into(),
            waiting_for_update: true,
            snapshot: snapshot.clone(),
        });
        assert!(!menu.can_stop());
        assert_eq!(
            menu.phase,
            if stopping {
                Phase::Stopping
            } else {
                Phase::WaitingForWork
            }
        );
        assert_eq!(menu.running.unwrap().mode, RuntimeMode::Permanent);
    }
}

async fn dialog(observer: &mut ServerObserver) -> StopDialog {
    let summary = MenuSummary::from_state(&observer.refresh().await, BootStart::NotStarted);
    let StopStep::Confirm(dialog) = summary.prepare_stop(observer).await else {
        panic!("no confirmation: {summary:?}")
    };
    dialog
}

#[tokio::test]
async fn menu_stop_needs_fresh_consent_for_the_verified_instance_and_never_replays() {
    let tmp = tempfile::Builder::new()
        .prefix("sv-menu-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let config = home.join("config");
    svode_core::runtime::device::create_config_dir(&config).unwrap();
    fs::write(config.join("menu"), "").unwrap();
    let layout = install(&home);
    let generation = fs::read_link(layout.root().join("current")).unwrap();
    symlink(&generation, layout.root().join("standalone")).unwrap();
    let record = layout.root().join(&generation).join("runtime.json");
    let mut bytes: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    bytes["localObservation"] = true.into();
    fs::write(&record, serde_json::to_vec(&bytes).unwrap()).unwrap();
    let mut observer = ServerObserver::new(config.clone(), "menu");
    observer.control.fixture_layout = Some(layout.clone());

    let mut child = start(&layout, &config).await;
    drop(dialog(&mut observer).await);
    assert!(!config.join("joins").exists());
    let stale = dialog(&mut observer).await;
    let old = stale.status().instance_id;
    child.kill().await.unwrap();
    assert!(matches!(
        stale.check(&observer.refresh().await),
        Err(StopStep::Stopped)
    ));
    let mut replacement = start(&layout, &config).await;
    assert!(matches!(
        stale.confirm(&mut observer).await,
        StopStep::Replaced
    ));
    assert!(!config.join("joins").exists());
    let empty = dialog(&mut observer).await;
    assert!(empty.status().work.is_empty());
    assert_ne!(empty.status().instance_id, old);

    fs::write(config.join("lose"), "").unwrap();
    let result = empty.confirm(&mut observer).await;
    assert!(matches!(result, StopStep::OutcomeUnknown), "{result:?}");
    assert!(config.join("lost").exists());
    assert_eq!(fs::read_to_string(config.join("joins")).unwrap(), "1");
    fs::remove_file(config.join("lose")).unwrap();
    let before = dialog(&mut observer).await;
    fs::write(config.join("admit"), "").unwrap();
    timeout(Duration::from_secs(5), async {
        while !config.join("admitted").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let result = before.confirm(&mut observer).await;
    let StopStep::Confirm(changed) = result else {
        panic!("missing new decision: {result:?}")
    };
    assert_eq!(changed.status().work.len(), 1);
    assert!(!changed.status().stopping);
    assert_eq!(fs::read_to_string(config.join("joins")).unwrap(), "2");
    assert!(matches!(
        changed.confirm(&mut observer).await,
        StopStep::Stopping
    ));
    assert!(
        timeout(Duration::from_secs(5), replacement.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(observer.refresh().await, ServerState::Stopped);
    assert_eq!(fs::read_to_string(config.join("joins")).unwrap(), "3");

    fs::remove_file(config.join("admit")).unwrap();
    let mut idle = start(&layout, &config).await;
    let empty = dialog(&mut observer).await;
    assert!(empty.status().work.is_empty());
    assert!(matches!(
        empty.confirm(&mut observer).await,
        StopStep::Stopping
    ));
    assert!(
        timeout(Duration::from_secs(5), idle.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(observer.refresh().await, ServerState::Stopped);

    fs::write(config.join("fence"), "").unwrap();
    let mut protected = start(&layout, &config).await;
    let blocked = dialog(&mut observer).await;
    assert_eq!(
        blocked.status().shutdown_fence.as_deref(),
        Some("project_startup_unverified")
    );
    let result = blocked.confirm(&mut observer).await;
    assert!(
        matches!(&result,StopStep::Protected {code} if code == "project_startup_unverified"),
        "{result:?}"
    );
    assert!(protected.try_wait().unwrap().is_none());
    protected.kill().await.unwrap();
}
