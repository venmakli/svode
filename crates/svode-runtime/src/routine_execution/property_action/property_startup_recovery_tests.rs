use super::*;
use crate::{
    lifecycle::{
        BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
    },
    local::RoutineDiscoveryError,
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use svode_core::routines::{model::RoutineRunRecord, operational::DiscoveryRunIdentity};

struct Startup {
    _root: tempfile::TempDir,
    project: PathBuf,
    address: ProjectAddress,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    runtime: ProjectRuntime,
    lifecycle: Lifecycle,
    pool: SqlitePool,
    marker_path: PathBuf,
    marker_bytes: Vec<u8>,
    anchor_bytes: Vec<u8>,
}

impl Startup {
    async fn restart(f: Fixture, leave_old_owner_live: bool) -> (Self, Option<LocalOwner>) {
        let marker = f.markers().pop().expect("retained original marker");
        let marker_path = f
            .host
            .config_dir()
            .join(".rt")
            .join(format!("routine-discovery-v1-{}", marker.intent_id()));
        let marker_bytes = fs::read(&marker_path).unwrap();
        let config = f.host.config_dir().to_owned();
        let anchor_bytes = fs::read(config.join("routine-discovery-integrity-v1")).unwrap();
        let Fixture {
            _root,
            project,
            host,
            owner,
            runtime,
            claim,
            address,
            pool,
            ..
        } = f;
        runtime.close_all(&NoEffects).await;
        drop((pool, runtime, claim, owner));
        let live = leave_old_owner_live.then(|| LocalOwner::embedded(&host).unwrap());
        let previous = host.identity().instance_id;
        drop(host);
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        assert_ne!(host.identity().instance_id, previous);
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let (runtime, lifecycle) = ProjectRuntime::prepared_startup_recovery(
            host.clone(),
            owner.clone(),
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            },
        )
        .unwrap();
        runtime.claim_startup_project(&address).await.unwrap();
        assert!(runtime.index().project_roots().await.is_empty());
        assert!(runtime.routines().open_keys_for_project(&project).await.is_empty());
        assert!(runtime.routines().reopen_current_verified(&IndexKey::Root(project.clone()), &project).await.is_err());
        // Independent SQL fixture observation/contended writer, never a
        // preclean ordinary-open authority in the production recovery owner.
        let pool = sqlx::SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(svode_core::routines::storage::database_path(&project))
                .create_if_missing(false)
        ).await.unwrap();
        let startup = Self {
            _root,
            project,
            address,
            host,
            owner,
            runtime,
            lifecycle,
            pool,
            marker_path,
            marker_bytes,
            anchor_bytes,
        };
        (startup, live)
    }

    fn changed_boot(&self) -> LocalBootObservation {
        different_property_boot(&self.host)
    }

    async fn recover(
        &self,
        observation: LocalBootObservation,
    ) -> Result<bool, RoutineDiscoveryError> {
        self.runtime
            .recover_startup_property_with_test_observation(&self.address, &|| Ok(observation))
            .await
    }

    async fn record(&self) -> RoutineRunRecord {
        read_run_by_id(&self.pool, "run").await.unwrap().unwrap()
    }

    async fn queue(&self) -> (String, String, String) {
        sqlx::query_as(
            "SELECT state,event_key,payload_json FROM routine_event_queue WHERE queue_key='queue'",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    fn pages(&self) -> (Vec<u8>, Vec<u8>) {
        (
            fs::read(self.project.join("tasks/Item.md")).unwrap(),
            fs::read(self.project.join("people/Person.md")).unwrap(),
        )
    }

    fn retained(&self) {
        assert_eq!(fs::read(&self.marker_path).unwrap(), self.marker_bytes);
        assert_eq!(
            fs::read(
                self.host
                    .config_dir()
                    .join("routine-discovery-integrity-v1")
            )
            .unwrap(),
            self.anchor_bytes
        );
        assert!(self.lifecycle.has_pending_work());
        assert!(self.lifecycle.status().work.is_empty());
        assert!(!self.lifecycle.stop_if_idle());
        assert!(
            !self
                .lifecycle
                .stop_for_update(Some(&self.lifecycle.status().confirmation))
        );
        assert!(
            self.lifecycle
                .admit(Work::Operation {
                    operation: "git".into(),
                    address: RequestAddress::Project {
                        project: self.address.clone()
                    }
                })
                .is_err()
        );
        assert!(self.runtime.hold_repository(&self.project).is_none());
    }

    fn cleared(&self) {
        assert!(!self.marker_path.exists());
        assert_ne!(
            fs::read(
                self.host
                    .config_dir()
                    .join("routine-discovery-integrity-v1")
            )
            .unwrap(),
            self.anchor_bytes
        );
        assert!(
            self.owner
                .routine_discovery_inventory(&self.host)
                .unwrap()
                .is_empty()
        );
        assert!(!self.lifecycle.has_pending_work());
        assert!(self.lifecycle.status().work.is_empty());
        assert!(self.runtime.hold_repository(&self.project).is_some());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PriorCut {
    BeforePermit,
    AfterPermitUnchanged,
    AfterPermitChanged,
}

async fn retain_cut(
    f: &Fixture,
    execution: Box<AdmittedPreparedPropertyExecution<'_>>,
    cut: PriorCut,
) {
    match cut {
        PriorCut::BeforePermit => drop(execution),
        PriorCut::AfterPermitUnchanged => {
            // Real one-use permit commits, then boot observation disappears
            // at Page authorization; the Page owner never writes.
            let lost = AtomicBool::new(false);
            let prior = observe_local_boot_session(&f.host).unwrap();
            let read = || {
                if lost.load(Ordering::SeqCst) {
                    Err(BootSessionReadError::InvalidIdentity)
                } else {
                    Ok(prior)
                }
            };
            assert!(
                f.execute_with_boot(
                    execution,
                    |paths| {
                        lost.store(true, Ordering::SeqCst);
                        std::future::ready(Ok(paths))
                    },
                    &read
                )
                .await
                .is_err()
            );
        }
        PriorCut::AfterPermitChanged => {
            // Real Page/relation mutation, actual settlement SQL abort.
            sqlx::query("CREATE TRIGGER lost_property_outcome BEFORE UPDATE OF terminal_status ON routine_runs BEGIN SELECT RAISE(ABORT,'fixture lost outcome'); END").execute(&f.pool).await.unwrap();
            assert!(
                f.execute_prepared(execution, |paths| std::future::ready(Ok(paths)))
                    .await
                    .is_err()
            );
            sqlx::query("DROP TRIGGER lost_property_outcome")
                .execute(&f.pool)
                .await
                .unwrap();
        }
    }
    assert_eq!(
        RemotePropertyFixture::phase(f).await,
        if cut == PriorCut::BeforePermit {
            "admitted"
        } else {
            "action_permitted"
        }
    );
    assert_eq!(
        RemotePropertyFixture::queue(f).await,
        ("active".into(), Some("run".into()))
    );
    assert!(
        read_run_by_id(&f.pool, "run")
            .await
            .unwrap()
            .unwrap()
            .terminal_status
            .is_none()
    );
    assert_eq!(f.markers().len(), 1);
}

async fn verify_recovered(startup: &Startup, cut: PriorCut) {
    assert!(
        !startup
            .runtime
            .observe_startup_project(&startup.address)
            .await
            .unwrap()
    );
    startup.retained();
    let before = startup.record().await;
    let event = startup.queue().await;
    let pages = startup.pages();
    let journal: (String, String, Option<String>, Option<String>) = sqlx::query_as("SELECT phase,run_key,attempt_json,intent_json FROM routine_automatic_admissions WHERE routine_run_id='run'").fetch_one(&startup.pool).await.unwrap();
    let changed = startup.changed_boot();
    assert!(startup.recover(changed).await.unwrap());
    let after = startup.record().await;
    if cut == PriorCut::BeforePermit {
        assert_eq!(
            after.terminal_status,
            Some(RoutineRunTerminalStatus::Failed)
        );
        assert_eq!(
            after.reason_code,
            Some(RoutineRunReasonCode::DispatchFailed)
        );
    } else {
        assert_eq!(
            after.terminal_status,
            Some(RoutineRunTerminalStatus::Interrupted)
        );
        assert_eq!(after.reason_code, Some(RoutineRunReasonCode::OwnerLost));
    }
    assert_eq!(after.admission, before.admission);
    assert_eq!(after.created_at, before.created_at);
    assert_eq!(after.definition_json, before.definition_json);
    assert!(after.execution_scope.is_none() && after.scope_cessation_at.is_none());
    assert_eq!(startup.queue().await, ("failed".into(), event.1, event.2));
    assert_eq!(startup.pages(), pages);
    assert_eq!(sqlx::query_as::<_, (String,String,Option<String>,Option<String>)>("SELECT phase,run_key,attempt_json,intent_json FROM routine_automatic_admissions WHERE routine_run_id='run'").fetch_one(&startup.pool).await.unwrap(), journal);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
            .fetch_one(&startup.pool)
            .await
            .unwrap(),
        1
    );
    startup.cleared();
    // New current action is never produced by this recovery, and a
    // completed clean cut cannot be used again as a recovery credential.
    assert!(startup.recover(changed).await.is_err());
    assert_eq!(startup.record().await, after);
}

#[tokio::test]
async fn startup_property_recovery_native_local_before_after_permit_changed_unchanged_page() {
    for cut in [
        PriorCut::BeforePermit,
        PriorCut::AfterPermitUnchanged,
        PriorCut::AfterPermitChanged,
    ] {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        let old = fs::read(f.project.join("tasks/Item.md")).unwrap();
        retain_cut(&f, execution, cut).await;
        assert_eq!(
            fs::read(f.project.join("tasks/Item.md")).unwrap() != old,
            cut == PriorCut::AfterPermitChanged
        );
        drop(work);
        f.assert_fenced(&lifecycle);
        drop(lifecycle);
        let (startup, _) = Startup::restart(f, false).await;
        verify_recovered(&startup, cut).await;
    }
}

#[tokio::test]
async fn startup_property_recovery_native_already_won_remote_before_after_permit() {
    for cut in [
        PriorCut::BeforePermit,
        PriorCut::AfterPermitUnchanged,
        PriorCut::AfterPermitChanged,
    ] {
        let remote = RemotePropertyFixture::new().await;
        let f = &remote.first;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = remote.admitted(&lifecycle, &work, &seed).await;
        retain_cut(f, execution, cut).await;
        let claims = remote.claims().await;
        assert_eq!(claims.lines().count(), 1);
        drop(work);
        f.assert_fenced(&lifecycle);
        drop(lifecycle);
        let RemotePropertyFixture {
            _root,
            bare,
            cli,
            first,
            second,
            ..
        } = remote;
        let (startup, _) = Startup::restart(first, false).await;
        let win: (String, String, String) =
            sqlx::query_as("SELECT run_key,claimed_by,claimed_at FROM routine_remote_claims")
                .fetch_one(&startup.pool)
                .await
                .unwrap();
        verify_recovered(&startup, cut).await;
        assert_eq!(
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT run_key,claimed_by,claimed_at FROM routine_remote_claims"
            )
            .fetch_one(&startup.pool)
            .await
            .unwrap(),
            win
        );
        assert_eq!(
            RemotePropertyFixture::git(
                &cli,
                &bare,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    "refs/svode/routines/"
                ]
            )
            .await,
            claims
        );
        drop((second, _root));
    }
}

async fn retain_normal_terminal(
    f: &Fixture,
    execution: Box<AdmittedPreparedPropertyExecution<'_>>,
    success: bool,
) -> RoutineRunRecord {
    let prior = observe_local_boot_session(&f.host).unwrap();
    // Observe the existing DB after the actual Page mutation/settlement.
    // Unavailable observation only after commit simulates a lost reply
    // before descriptor-bound marker clearance, never a fake outcome.
    let read = || {
        let settled = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                read_run_by_id(&f.pool, "run")
                    .await
                    .unwrap()
                    .unwrap()
                    .terminal_status
                    .is_some()
            })
        });
        if settled {
            Err(BootSessionReadError::InvalidIdentity)
        } else {
            Ok(prior)
        }
    };
    assert!(
        f.execute_with_boot(
            execution,
            |paths| std::future::ready(if success {
                Ok(paths)
            } else {
                Err(AppError::General("fixture rejected plan".into()))
            }),
            &read
        )
        .await
        .is_err()
    );
    f.assert_history(
        if success {
            RoutineRunTerminalStatus::Done
        } else {
            RoutineRunTerminalStatus::Failed
        },
        if success {
            None
        } else {
            Some(RoutineRunReasonCode::ActionError)
        },
        if success { "completed" } else { "failed" },
    )
    .await;
    read_run_by_id(&f.pool, "run").await.unwrap().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_property_recovery_native_preserves_actual_normal_terminal_lost_clearance() {
    let f = Fixture::new().await;
    let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
    let lifecycle = f.lifecycle();
    let work = f.work(&lifecycle);
    let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
    let before = retain_normal_terminal(&f, execution, true).await;
    let item = fs::read(f.project.join("tasks/Item.md")).unwrap();
    drop((work, lifecycle));
    let (startup, _) = Startup::restart(f, false).await;
    startup.retained();
    let marker = startup
        .owner
        .routine_discovery_inventory(&startup.host)
        .unwrap()
        .pop()
        .unwrap();
    let claim = startup.owner.claim_project(&startup.project).unwrap();
    assert!(
        startup
            .owner
            .clear_settled_routine_discovery(&startup.host, &claim, &startup.runtime, &marker)
            .await
            .is_err()
    );
    assert!(
        !startup
            .runtime
            .recover_startup_property_project(&startup.address)
            .await
            .unwrap()
    );
    startup.retained();
    assert!(startup.recover(startup.changed_boot()).await.unwrap());
    assert_eq!(startup.record().await, before);
    assert_eq!(startup.pages().0, item);
    assert_eq!(startup.queue().await.0, "completed");
    startup.cleared();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_property_recovery_native_preserves_actual_remote_terminal_lost_clearance() {
    let remote = RemotePropertyFixture::new().await;
    let f = &remote.first;
    let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
    let lifecycle = f.lifecycle();
    let work = f.work(&lifecycle);
    let execution = remote.admitted(&lifecycle, &work, &seed).await;
    let before = retain_normal_terminal(f, execution, false).await;
    let claims = remote.claims().await;
    let item = fs::read(f.project.join("tasks/Item.md")).unwrap();
    drop((work, lifecycle));
    let RemotePropertyFixture {
        _root,
        bare,
        cli,
        first,
        second,
        ..
    } = remote;
    let (startup, _) = Startup::restart(first, false).await;
    startup.retained();
    let marker = startup
        .owner
        .routine_discovery_inventory(&startup.host)
        .unwrap()
        .pop()
        .unwrap();
    let claim = startup.owner.claim_project(&startup.project).unwrap();
    assert!(
        startup
            .owner
            .clear_settled_routine_discovery(&startup.host, &claim, &startup.runtime, &marker)
            .await
            .is_err()
    );
    assert!(
        !startup
            .runtime
            .recover_startup_property_project(&startup.address)
            .await
            .unwrap()
    );
    startup.retained();
    assert!(startup.recover(startup.changed_boot()).await.unwrap());
    assert_eq!(startup.record().await, before);
    assert_eq!(startup.pages().0, item);
    assert_eq!(startup.queue().await.0, "failed");
    assert_eq!(
        RemotePropertyFixture::git(
            &cli,
            &bare,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/svode/routines/"
            ]
        )
        .await,
        claims
    );
    startup.cleared();
    drop((second, _root));
}

#[tokio::test]
async fn startup_property_recovery_native_same_boot_old_live_and_missing_observation_refuse() {
    for live in [false, true] {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        retain_cut(&f, execution, PriorCut::BeforePermit).await;
        drop((work, lifecycle));
        let (startup, old_live) = Startup::restart(f, live).await;
        let before = startup.record().await;
        let queue = startup.queue().await;
        assert_eq!(
            svode_core::routines::automatic_admission::recover_automatic_before_action(
                &startup.pool,
                "run",
                svode_core::routines::automatic_admission::EndedRoutineOwner {
                    owner: before.admission.as_ref().unwrap().runtime,
                },
                Utc::now(),
            ).await.unwrap(),
            svode_core::routines::automatic_admission::AutomaticRecoveryResult::RequiresExecutionEvidence
        );
        if live {
            assert!(matches!(
                startup.recover(startup.changed_boot()).await,
                Err(RoutineDiscoveryError::Source(_))
            ));
        } else {
            assert!(
                !startup
                    .runtime
                    .recover_startup_property_project(&startup.address)
                    .await
                    .unwrap()
            );
            let machine = startup.host.identity().machine.id;
            #[cfg(target_os = "macos")]
            let foreign_platform =
                LocalBootObservation::from_linux_read(machine, uuid::Uuid::new_v4()).unwrap();
            #[cfg(target_os = "linux")]
            let foreign_platform =
                LocalBootObservation::from_macos_read(machine, uuid::Uuid::new_v4()).unwrap();
            assert!(!startup.recover(foreign_platform).await.unwrap());
            assert!(
                startup
                    .runtime
                    .recover_startup_property_with_test_observation(&startup.address, &|| Err(
                        RoutineDiscoveryError::Unverified
                    ))
                    .await
                    .is_err()
            );
        }
        startup.retained();
        assert_eq!(startup.record().await, before);
        assert_eq!(startup.queue().await, queue);
        drop(old_live);
    }
}

#[tokio::test]
async fn startup_property_recovery_native_bad_row_journal_queue_and_sql_keep_fence() {
    for mode in [
        "unbound",
        "journal",
        "queue",
        "event",
        "lease",
        "wrong-boot",
        "sql-abort",
        "sql-ignore",
    ] {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        retain_cut(&f, execution, PriorCut::BeforePermit).await;
        let sql = match mode {
            "unbound" => {
                "UPDATE routine_runs SET admission_json=json_remove(admission_json,'$.propertyOwnerBootWitness')"
            }
            "journal" => "DELETE FROM routine_automatic_admissions",
            "queue" => "UPDATE routine_event_queue SET state='completed'",
            "event" => {
                "UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.executionRunId','other')"
            }
            "lease" => "UPDATE routine_automatic_leases SET leased_at='2000-01-01T00:00:00Z'",
            "wrong-boot" => {
                "UPDATE routine_runs SET admission_json=json_set(admission_json,'$.propertyOwnerBootWitness.boot.generation','00000000-0000-0000-0000-000000000001')"
            }
            "sql-abort" => {
                "CREATE TRIGGER refused BEFORE UPDATE OF terminal_status ON routine_runs BEGIN SELECT RAISE(ABORT,'fixture'); END"
            }
            "sql-ignore" => {
                "CREATE TRIGGER refused BEFORE UPDATE OF terminal_status ON routine_runs BEGIN SELECT RAISE(IGNORE); END"
            }
            _ => unreachable!(),
        };
        sqlx::query(sql).execute(&f.pool).await.unwrap();
        drop((work, lifecycle));
        let (startup, _) = Startup::restart(f, false).await;
        let before = startup.record().await;
        let queue = startup.queue().await;
        let pages = startup.pages();
        assert!(
            !matches!(startup.recover(startup.changed_boot()).await, Ok(true)),
            "{mode}"
        );
        assert_eq!(startup.record().await, before, "{mode}");
        assert_eq!(startup.queue().await, queue, "{mode}");
        assert_eq!(startup.pages(), pages, "{mode}");
        startup.retained();
    }
}

#[tokio::test]
async fn startup_property_recovery_native_post_commit_retry_reproves_boot_and_interrupted_clearance()
 {
    let f = Fixture::new().await;
    let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
    let lifecycle = f.lifecycle();
    let work = f.work(&lifecycle);
    let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
    retain_cut(&f, execution, PriorCut::AfterPermitUnchanged).await;
    drop((work, lifecycle));
    let (startup, _) = Startup::restart(f, false).await;
    let changed = startup.changed_boot();
    let calls = AtomicUsize::new(0);
    let observe = || {
        if calls.fetch_add(1, Ordering::SeqCst) < 5 {
            Ok(changed)
        } else {
            Err(RoutineDiscoveryError::Unverified)
        }
    };
    assert!(
        startup
            .runtime
            .recover_startup_property_with_test_observation(&startup.address, &observe)
            .await
            .is_err()
    );
    let settled = startup.record().await;
    assert_eq!(
        settled.terminal_status,
        Some(RoutineRunTerminalStatus::Interrupted)
    );
    assert_eq!(startup.queue().await.0, "failed");
    startup.retained();
    let marker = startup
        .owner
        .routine_discovery_inventory(&startup.host)
        .unwrap()
        .pop()
        .unwrap();
    let exact = DiscoveryRunIdentity {
        project_id: marker.project_id(),
        owner: marker.owner(),
        routine_id: marker.routine_id(),
        run_id: marker.routine_run_id(),
        runtime: marker.runtime(),
        action: marker.action(),
        execution_scope_id: marker.execution_scope_id(),
        physical: marker.physical_binding(),
        property_owner_boot_witness: marker.property_owner_boot_witness(),
    };
    // The ordinary positive property predicate cannot clear Interrupted.
    let verified = startup
        .runtime
        .routines()
        .hold_startup_discovery_store(&IndexKey::Root(startup.project.clone()), &startup.project)
        .await
        .unwrap();
    assert!(!verified.read_exact_settlement(&exact).await.unwrap());
    drop(verified);
    assert!(
        !startup
            .runtime
            .recover_startup_property_project(&startup.address)
            .await
            .unwrap()
    );
    startup.retained();
    assert!(startup.recover(changed).await.unwrap());
    assert_eq!(startup.record().await, settled);
    startup.cleared();
}

#[tokio::test]
async fn startup_property_recovery_native_rechecks_boot_after_sqlite_writer_wait() {
    for mode in ["source", "boot"] {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        retain_cut(&f, execution, PriorCut::BeforePermit).await;
        drop((work, lifecycle));
        let (startup, _) = Startup::restart(f, false).await;
        let before = startup.record().await;
        let writer = startup.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let changed = startup.changed_boot();
        let invalid = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);
        let observe = || {
            calls.fetch_add(1, Ordering::SeqCst);
            if invalid.load(Ordering::SeqCst) {
                Err(RoutineDiscoveryError::Unverified)
            } else {
                Ok(changed)
            }
        };
        let (result, ()) = tokio::join!(
            startup
                .runtime
                .recover_startup_property_with_test_observation(&startup.address, &observe),
            async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while calls.load(Ordering::SeqCst) < 2 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                if mode == "source" {
                    fs::create_dir_all(startup.project.join("child/.svode")).unwrap();
                    fs::write(
                        startup.project.join("child/.svode/config.json"),
                        r#"{"name":"Child"}"#,
                    )
                    .unwrap();
                    fs::write(
                        startup.project.join(".svode/config.json"),
                        r#"{"name":"Project","spaces":[{"id":"child","path":"child"}]}"#,
                    )
                    .unwrap();
                } else {
                    invalid.store(true, Ordering::SeqCst);
                }
                writer.rollback().await.unwrap();
            }
        );
        assert!(result.is_err());
        assert_eq!(startup.record().await, before);
        startup.retained();
    }
}

#[tokio::test]
async fn startup_property_recovery_native_rejects_changed_remote_winner() {
    let remote = RemotePropertyFixture::new().await;
    let f = &remote.first;
    let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
    let lifecycle = f.lifecycle();
    let work = f.work(&lifecycle);
    let execution = remote.admitted(&lifecycle, &work, &seed).await;
    retain_cut(f, execution, PriorCut::BeforePermit).await;
    sqlx::query("UPDATE routine_remote_claims SET claimed_by='different-owner'")
        .execute(&f.pool)
        .await
        .unwrap();
    let claims = remote.claims().await;
    drop((work, lifecycle));
    let RemotePropertyFixture {
        _root,
        bare,
        cli,
        first,
        second,
        ..
    } = remote;
    let (startup, _) = Startup::restart(first, false).await;
    let before = startup.record().await;
    let queue = startup.queue().await;
    assert!(!startup.recover(startup.changed_boot()).await.unwrap());
    assert_eq!(startup.record().await, before);
    assert_eq!(startup.queue().await, queue);
    startup.retained();
    assert_eq!(
        RemotePropertyFixture::git(
            &cli,
            &bare,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/svode/routines/"
            ]
        )
        .await,
        claims
    );
    drop((second, _root));
}

#[tokio::test]
async fn startup_property_recovery_native_original_source_anchor_and_store_loss_refuse() {
    for mode in ["source", "anchor", "marker", "store", "old-instance"] {
        let f = Fixture::new().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        retain_cut(&f, execution, PriorCut::BeforePermit).await;
        let old_instance = f
            .host
            .config_dir()
            .join(".rt")
            .join(format!("i-{}", f.host.identity().instance_id.simple()));
        drop((work, lifecycle));
        let (startup, _) = Startup::restart(f, false).await;
        let before = startup.record().await;
        let queue = startup.queue().await;
        let pages = startup.pages();
        match mode {
            "source" => {
                let replacement = startup.project.with_file_name("replacement");
                fs::create_dir_all(&replacement).unwrap();
                registry::remove(startup.host.config_dir(), &startup.address.project_id).unwrap();
                registry::add(
                    startup.host.config_dir(),
                    &startup.address.project_id,
                    replacement.to_str().unwrap(),
                )
                .unwrap();
            }
            "anchor" => fs::remove_file(
                startup
                    .host
                    .config_dir()
                    .join("routine-discovery-integrity-v1"),
            )
            .unwrap(),
            "marker" => fs::remove_file(&startup.marker_path).unwrap(),
            "store" => {
                let db = svode_core::routines::storage::database_path(&startup.project);
                let original = db.with_extension("prior");
                fs::rename(&db, &original).unwrap();
                fs::copy(&original, &db).unwrap();
            }
            "old-instance" => fs::remove_file(old_instance).unwrap(),
            _ => unreachable!(),
        }
        assert!(
            !matches!(startup.recover(startup.changed_boot()).await, Ok(true)),
            "{mode}"
        );
        assert_eq!(startup.record().await, before);
        assert_eq!(startup.queue().await, queue);
        assert_eq!(startup.pages(), pages);
        assert!(startup.lifecycle.has_pending_work());
        assert!(startup.lifecycle.status().work.is_empty());
        assert!(!startup.lifecycle.stop_if_idle());
        if mode != "marker" {
            assert_eq!(
                fs::read(&startup.marker_path).unwrap(),
                startup.marker_bytes
            );
        }
    }
}
