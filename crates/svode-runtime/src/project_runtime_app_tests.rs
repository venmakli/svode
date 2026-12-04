use std::fs;
use std::time::Duration;

use crate::apps::{
    launch::LaunchRequest,
    process::{AppProcessAction, AppProcessNotification, AppProcessSnapshot, AppProcessState},
};
use crate::channel::RequestAddress;
use crate::identity::{ProjectAddress, RuntimeHost};
use crate::lifecycle::{
    BootStart, Guarantees, HostCondition, Lifecycle, LoginSurvival, OwnerAction, RuntimeMode,
    Supervisor, Work,
};
use crate::local::{LocalError, LocalOwner};
use svode_core::apps::manifest::{AppProcessRuntime, ValidatedRuntime, read_and_validate_manifest};
use tokio::time::{Instant, sleep};

use super::*;

const MANIFEST: &str = "runtime:\n  type: process\n  setup:\n    argv: [/bin/sh, -c, \"echo setup >> setups.log\"]\n  start:\n    argv: [/bin/sh, -c, \"echo $$ >> starts.log; while :; do echo tick >> heartbeat.log; sleep 0.05; done\"]\n  url: http://127.0.0.1:3210\n";

#[derive(Default)]
struct NoEffects;

impl ProjectHost for NoEffects {
    async fn repair_project(&self, _: &Path) {}
    async fn repair_scope(&self, _: &Path, _: &Path) {}
    async fn release_index_keys(&self, _: Vec<IndexKey>) {}
    async fn space_unready(&self, _: IndexKey) {}
    fn publish(&self, _: ProjectSignal) {}
    fn commit_creations(&self, _: &Path) {}
}

struct Fixture {
    _temp: tempfile::TempDir,
    runtime: ProjectRuntime,
    host: NoEffects,
    owner: LocalOwner,
    contender: LocalOwner,
    a: PathBuf,
    b: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let config = root.join("config");
        let host = RuntimeHost::open(&config).unwrap();
        let owner = LocalOwner::embedded(&host).unwrap();
        let contender = LocalOwner::embedded(&RuntimeHost::open(&config).unwrap()).unwrap();
        let a = root.join("a");
        let b = root.join("b");
        for project in [&a, &b] {
            fs::create_dir_all(project.join(".svode")).unwrap();
            fs::write(project.join(".svode/config.json"), r#"{"name":"Fixture"}"#).unwrap();
            for name in ["app", "other"] {
                fs::create_dir_all(project.join(name)).unwrap();
                fs::write(project.join(name).join("app.yaml"), MANIFEST).unwrap();
            }
        }
        Self {
            _temp: temp,
            runtime: ProjectRuntime {
                apps: AppProcessState::for_tests(true),
                ..Default::default()
            },
            host: NoEffects,
            owner,
            contender,
            a,
            b,
        }
    }

    async fn open(&self, path: &Path) {
        let claim = self.owner.claim_project(path).unwrap();
        self.runtime
            .open_claimed_project(&self.host, path, claim)
            .await
            .unwrap();
    }

    async fn detach(&self, path: &Path) {
        self.runtime
            .close_project_if(&self.host, path, true, || true)
            .await;
        assert!(!self.runtime.app_project_open(path).await);
    }

    async fn launch(&self, path: &Path, work: Option<Arc<crate::lifecycle::WorkLease>>) {
        let owner = path.join("app");
        let admission = self
            .runtime
            .admit_app_process(path, None, &owner, || true, work, quiet())
            .await
            .unwrap();
        self.runtime
            .apps()
            .launch_admitted(
                admission,
                declaration(&owner),
                LaunchRequest::InspectOrLaunch,
            )
            .unwrap();
        wait_for(|| {
            matches!(
                self.runtime
                    .apps()
                    .inspect_existing(path, &owner, &declaration(&owner)),
                Some(AppProcessSnapshot::Ready { managed: true, .. })
            ) && owner.join("starts.log").exists()
        })
        .await;
    }
}

fn quiet() -> AppProcessNotification {
    Arc::new(|_, _| {})
}

fn declaration(owner: &Path) -> AppProcessRuntime {
    let Ok(Some(Ok(ValidatedRuntime::Process(runtime)))) = read_and_validate_manifest(owner) else {
        panic!("expected fixture process App");
    };
    runtime
}

fn lines(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or_default()
}

async fn wait_for(mut predicate: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if predicate() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "fixture condition did not converge"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

async fn expect_quiet(heartbeat: &Path) {
    // Allow a signalled child to exit; then wait beyond several heartbeats.
    sleep(Duration::from_millis(150)).await;
    let before = lines(heartbeat);
    sleep(Duration::from_millis(250)).await;
    assert_eq!(
        before,
        lines(heartbeat),
        "managed process still writes heartbeats"
    );
}

#[tokio::test]
async fn app_survives_a_b_a_and_the_retained_owner_keeps_only_its_exact_admission() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    let owner_a = fixture.a.join("app");
    let owner_b = fixture.b.join("app");
    fixture.open(&fixture.a).await;
    fixture.launch(&fixture.a, None).await;
    let first = fs::read_to_string(owner_a.join("starts.log")).unwrap();
    let before = lines(&owner_a.join("heartbeat.log"));
    fixture.detach(&fixture.a).await;
    fixture.open(&fixture.b).await;
    fixture.launch(&fixture.b, None).await;

    wait_for(|| lines(&owner_a.join("heartbeat.log")) > before).await;
    assert!(runtime.apps().retained_app(&fixture.a, &owner_a));
    assert!(
        !runtime
            .apps()
            .retained_app(&fixture.a, &fixture.a.join("other"))
    );
    assert!(!runtime.apps().retained_app(&fixture.b, &owner_a));
    assert!(matches!(
        fixture.contender.claim_project(&fixture.a),
        Err(LocalError::ProjectOwned(_))
    ));
    assert!(matches!(
        runtime
            .admit_app_process(
                &fixture.a,
                None,
                &fixture.a.join("other"),
                || false,
                None,
                quiet()
            )
            .await,
        Err(crate::error::AppError::AppProjectNotOpen)
    ));
    let target = svode_tools::host::AppProcessTarget {
        project_path: fixture.a.clone(),
        space_id: None,
        owner_path: owner_a.clone(),
        runtime: declaration(&owner_a),
    };
    let status = crate::apps::bridge::status(runtime.apps(), &target).await;
    assert!(status.managed);
    assert_eq!(
        fs::read_to_string(owner_a.join("starts.log")).unwrap(),
        first
    );

    fixture.open(&fixture.a).await;
    fixture.launch(&fixture.a, None).await;
    assert_eq!(
        fs::read_to_string(owner_a.join("starts.log")).unwrap(),
        first
    );
    assert_eq!(lines(&owner_a.join("setups.log")), 1);
    fixture.detach(&fixture.a).await;
    let admission = runtime
        .admit_app_process(&fixture.a, None, &owner_a, || false, None, quiet())
        .await
        .unwrap();
    let outcome = crate::apps::bridge::control(
        runtime.apps(),
        target,
        crate::apps::launch::LaunchAuthority::Admitted(admission),
        svode_tools::host::AppProcessAction::Stop,
        |_| {
            std::future::ready(Err(crate::error::AppError::General(
                "Stop must not resolve Variables".into(),
            )))
        },
        Duration::from_secs(2),
        || {},
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, svode_tools::host::AppControlOutcome::Process(report)
        if report.phase == svode_tools::host::AppProcessPhase::Stopped)
    );
    expect_quiet(&owner_a.join("heartbeat.log")).await;
    assert!(fixture.contender.claim_project(&fixture.a).is_ok());
    assert!(!runtime.apps().retained_app(&fixture.a, &owner_a));
    assert!(runtime.apps().retained_app(&fixture.b, &owner_b));
    let before = lines(&owner_b.join("heartbeat.log"));
    wait_for(|| lines(&owner_b.join("heartbeat.log")) > before).await;

    fixture.detach(&fixture.b).await;
    runtime.close_all(&fixture.host).await;
    expect_quiet(&owner_b.join("heartbeat.log")).await;
    assert!(fixture.contender.claim_project(&fixture.b).is_ok());
}

#[tokio::test]
async fn a_setup_already_running_completes_without_its_project_window() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    let owner = fixture.a.join("app");
    let manifest = MANIFEST.replace(
        "echo setup >> setups.log",
        "echo setup >> setups.log; while [ ! -f finish.setup ]; do sleep 0.05; done",
    );
    fs::write(owner.join("app.yaml"), manifest).unwrap();
    fixture.open(&fixture.a).await;
    let admission = runtime
        .admit_app_process(&fixture.a, None, &owner, || true, None, quiet())
        .await
        .unwrap();
    runtime
        .apps()
        .launch_admitted(
            admission,
            declaration(&owner),
            LaunchRequest::InspectOrLaunch,
        )
        .unwrap();
    wait_for(|| lines(&owner.join("setups.log")) == 1).await;
    assert!(!owner.join("starts.log").exists());
    fixture.detach(&fixture.a).await;
    assert!(runtime.apps().retained_app(&fixture.a, &owner));
    assert!(matches!(
        fixture.contender.claim_project(&fixture.a),
        Err(LocalError::ProjectOwned(_))
    ));
    fs::write(owner.join("finish.setup"), "").unwrap();
    wait_for(|| owner.join("starts.log").exists()).await;
    assert_eq!(lines(&owner.join("setups.log")), 1);
    fixture.open(&fixture.a).await;
    fixture.launch(&fixture.a, None).await;
    assert_eq!(lines(&owner.join("starts.log")), 1);
    assert_eq!(lines(&owner.join("setups.log")), 1);
    runtime.close_all(&fixture.host).await;
}

#[tokio::test]
async fn a_hidden_child_exit_releases_its_claim_without_restarting_the_app() {
    let fixture = Fixture::new();
    let owner = fixture.a.join("app");
    let manifest = MANIFEST.replace(
        "while :; do echo tick >> heartbeat.log; sleep 0.05; done",
        "while [ ! -f finish.start ]; do sleep 0.05; done; exit 1",
    );
    fs::write(owner.join("app.yaml"), manifest).unwrap();
    fixture.open(&fixture.a).await;
    fixture.launch(&fixture.a, None).await;
    fixture.detach(&fixture.a).await;
    fs::write(owner.join("finish.start"), "").unwrap();
    wait_for(|| !fixture.runtime.apps().retained_app(&fixture.a, &owner)).await;
    assert!(fixture.contender.claim_project(&fixture.a).is_ok());
    assert!(matches!(
        fixture
            .runtime
            .apps()
            .inspect_existing(&fixture.a, &owner, &declaration(&owner)),
        Some(AppProcessSnapshot::Failed {
            reason: "start_exit_non_zero",
            ..
        })
    ));
    assert_eq!(lines(&owner.join("starts.log")), 1);
    assert!(matches!(
        fixture
            .runtime
            .admit_app_process(&fixture.a, None, &owner, || false, None, quiet())
            .await,
        Err(crate::error::AppError::AppProjectNotOpen)
    ));
}

#[tokio::test]
async fn hidden_owner_invalidation_and_retirement_fence_late_launches() {
    let fixture = Fixture::new();
    let runtime = &fixture.runtime;
    let owner = fixture.a.join("app");
    fixture.open(&fixture.a).await;
    fixture.launch(&fixture.a, None).await;
    let delayed = runtime
        .admit_app_process(&fixture.a, None, &owner, || true, None, quiet())
        .await
        .unwrap();
    let declared = declaration(&owner);
    fixture.detach(&fixture.a).await;
    let moved = fixture.a.join("renamed");
    fs::rename(&owner, &moved).unwrap();
    fs::create_dir(&owner).unwrap();
    fs::write(owner.join("app.yaml"), MANIFEST).unwrap();
    assert!(matches!(
        runtime.apps().launch_admitted(
            delayed,
            declared.clone(),
            LaunchRequest::Control(AppProcessAction::Restart)
        ),
        Err(crate::error::AppError::AppProjectNotOpen)
    ));
    wait_for(|| !runtime.apps().retained_app(&fixture.a, &owner)).await;
    expect_quiet(&moved.join("heartbeat.log")).await;
    assert!(!owner.join("starts.log").exists());

    fixture.open(&fixture.a).await;
    fixture.launch(&fixture.a, None).await;
    let delayed = runtime
        .admit_app_process(&fixture.a, None, &owner, || true, None, quiet())
        .await
        .unwrap();
    runtime
        .close_project(&fixture.host, &fixture.a, false)
        .await;
    // Even reopening the directory does not reinstate an admission from
    // before true retirement.
    fixture.open(&fixture.a).await;
    assert!(matches!(
        runtime.apps().launch_admitted(
            delayed,
            declared,
            LaunchRequest::Control(AppProcessAction::Restart)
        ),
        Err(crate::error::AppError::AppProjectNotOpen)
    ));
    expect_quiet(&owner.join("heartbeat.log")).await;
    assert_eq!(lines(&owner.join("starts.log")), 1);
    runtime.close_all(&fixture.host).await;
}

#[tokio::test]
async fn the_shared_process_owner_retains_its_existing_runtime_work_lease() {
    let fixture = Fixture::new();
    fixture.open(&fixture.a).await;
    let lifecycle = Lifecycle::new(
        uuid::Uuid::new_v4(),
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Foreground,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::ForegroundProcess,
            action: OwnerAction::ConnectExplicitly,
        },
    );
    let project = ProjectAddress {
        machine_id: uuid::Uuid::new_v4(),
        project_id: "a".into(),
    };
    let work = Arc::new(
        lifecycle
            .admit(Work::Operation {
                operation: "app_process".into(),
                address: RequestAddress::Project {
                    project: project.clone(),
                },
            })
            .unwrap(),
    );
    fixture.launch(&fixture.a, Some(work)).await;
    fixture.detach(&fixture.a).await;
    assert_eq!(lifecycle.status().work.len(), 1);
    assert!(matches!(
        lifecycle.begin_project_retirement(project, &fixture.a),
        Err(crate::error::AppError::ProjectLiveWork { .. })
    ));
    fixture.runtime.apps().kill_all();
    assert!(lifecycle.status().work.is_empty());
    expect_quiet(&fixture.a.join("app/heartbeat.log")).await;
}
