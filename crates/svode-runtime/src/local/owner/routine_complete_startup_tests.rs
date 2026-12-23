use super::*;
use crate::lifecycle::*;
use crate::project_runtime::{StartupRecoveryReport, StartupRecoveryState};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct GlobalFixture {
    _root: tempfile::TempDir,
    pub(super) host: Arc<RuntimeHost>,
    pub(super) owner: LocalOwner,
    pub(super) runtime: ProjectRuntime,
    pub(super) lifecycle: Lifecycle,
}

impl GlobalFixture {
    pub(super) async fn restart(f: Fixture) -> Self {
        Self::restart_with(f, |_| ()).await.0
    }

    async fn restart_with<T>(f: Fixture, after_close: impl FnOnce(&RuntimeHost) -> T) -> (Self, T) {
        let Fixture {
            root,
            config,
            host,
            owner,
            lease,
            runtime,
            ..
        } = f;
        runtime.close_all(&NoEffects).await;
        drop((runtime, lease, owner));
        let retained = after_close(&host);
        drop(host);
        (Self::open(root, &config).await, retained)
    }

    async fn open(root: tempfile::TempDir, config: &Path) -> Self {
        let host = Arc::new(RuntimeHost::open(config).unwrap());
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
        assert!(runtime.index().project_roots().await.is_empty());
        Self {
            _root: root,
            host,
            owner,
            runtime,
            lifecycle,
        }
    }

    async fn reopen(self, config: &Path) -> Self {
        let Self {
            _root,
            host,
            owner,
            runtime,
            lifecycle,
        } = self;
        runtime.close_all(&NoEffects).await;
        drop((runtime, owner, lifecycle, host));
        Self::open(_root, config).await
    }

    fn work(&self, id: &str) -> Work {
        Work::Operation {
            operation: "fixture".into(),
            address: crate::channel::RequestAddress::Project {
                project: self.host.local_project_address(id.to_owned()),
            },
        }
    }

    pub(super) async fn inspect(&self, project: &Path) -> SqlitePool {
        SqlitePool::connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(database_path(project))
                .create_if_missing(false),
        )
        .await
        .unwrap()
    }

    pub(super) async fn assert_no_ordinary_open(&self) {
        assert!(self.runtime.index().project_roots().await.is_empty());
        assert!(self.lifecycle.status().work.is_empty());
    }
}

#[tokio::test]
async fn topology_and_current_project_readers_do_not_fence_each_other() {
    let fixture = Fixture::new().await;
    let project = fixture.project.clone();
    let startup = GlobalFixture::restart(fixture).await;
    startup.runtime.prove_clean_startup().await.unwrap();
    let path = project.with_file_name("other");
    let change = startup
        .runtime
        .begin_protected_topology(&path)
        .await
        .unwrap()
        .unwrap();

    // The independent project remains usable throughout the topology change.
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            start.wait();
            (0..32).all(|_| startup.runtime.startup_allows_path(&project))
        });
        start.wait();
        let current = (0..16).all(|_| change.space_creation_current(None));
        let admitted = reader.join().unwrap();
        assert!(current && admitted, "topology={current} reader={admitted}");
    });

    // Even exclusive access to obsolete discovery data cannot fence either.
    let held = startup.owner.discovery_transaction(&startup.host).unwrap();
    assert!(change.space_creation_current(None));
    assert!(startup.runtime.startup_allows_path(&project));
    drop(held);
    assert!(change.space_creation_current(None));
    drop(change);
    assert!(startup.runtime.startup_allows_path(&project));
    assert!(!path.exists());
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn idle_topology_ignores_old_work_and_database_replacement() {
    let fixture = Fixture::new().await;
    let project = fixture.project.clone();
    let intent = RoutineDiscoveryIntent::generate();
    admit_marker_acp(&fixture, &intent, "pending", true).await;
    let marker = fixture.path(&intent);
    let bytes = fs::read(&marker).unwrap();
    let run = read_run_by_id(&fixture.root_pool().await, "pending")
        .await
        .unwrap();
    let startup = GlobalFixture::restart(fixture).await;
    startup.runtime.prove_clean_startup().await.unwrap();
    startup
        .runtime
        .begin_protected_topology(&project)
        .await
        .unwrap()
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(fs::read(marker).unwrap(), bytes);
    let pool = startup.inspect(&project).await;
    assert_eq!(read_run_by_id(&pool, "pending").await.unwrap(), run);
    pool.close().await;
    startup.assert_no_ordinary_open().await;

    let fixture = Fixture::new().await;
    let project = fixture.project.clone();
    let startup = GlobalFixture::restart(fixture).await;
    startup.runtime.prove_clean_startup().await.unwrap();
    let db = database_path(&project);
    let original = db.with_extension("original");
    fs::rename(&db, &original).unwrap();
    fs::copy(&original, &db).unwrap();
    assert!(
        startup
            .runtime
            .begin_protected_topology(&project)
            .await
            .is_ok()
    );
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn topology_rejects_replaced_child_even_if_registration_matches() {
    let fixture = Fixture::new().await;
    let project = fixture.project.clone();
    let startup = GlobalFixture::restart(fixture).await;
    startup.runtime.prove_clean_startup().await.unwrap();
    let mut change = startup
        .runtime
        .begin_protected_topology(&project)
        .await
        .unwrap()
        .unwrap();
    let destination = project.join("next");
    fs::create_dir_all(destination.join(".svode")).unwrap();
    fs::write(destination.join(".svode/config.json"), r#"{"name":"Next"}"#).unwrap();
    let mut config = svode_core::space_config::read(&project).unwrap();
    config.spaces.as_mut().unwrap()[0].path = "next".into();
    change.check_space_config(&config).unwrap();
    svode_core::space_config::write(&project, &config).unwrap();
    fs::rename(&destination, project.join("retained")).unwrap();
    fs::create_dir_all(destination.join(".svode")).unwrap();
    fs::write(destination.join(".svode/config.json"), r#"{"name":"Next"}"#).unwrap();
    assert!(change.finish().await.is_err());
    assert!(!database_path(&destination).exists());
    assert!(project.join("retained/.svode/config.json").exists());
    assert!(!startup.runtime.startup_allows_path(&project));
}

fn state(report: &StartupRecoveryReport, id: &str) -> StartupRecoveryState {
    report
        .projects
        .iter()
        .find(|project| project.address.project_id == id)
        .unwrap()
        .state
}

fn relabel(f: &mut Fixture, id: &str) {
    registry::remove(&f.config, &f.project_id).unwrap();
    registry::add(&f.config, id, f.project.to_str().unwrap()).unwrap();
    f.project_id = id.to_owned();
}

async fn add_clean(f: &Fixture, id: &str) -> PathBuf {
    let project = f.project.with_file_name(id);
    fs::create_dir_all(project.join(".svode")).unwrap();
    fs::write(project.join(".svode/config.json"), r#"{"name":"Clean"}"#).unwrap();
    registry::add(&f.config, id, project.to_str().unwrap()).unwrap();
    let claim = f.owner.claim_project(&project).unwrap();
    f.runtime
        .open_claimed_project(&NoEffects, &project, claim)
        .await
        .unwrap();
    f.runtime.await_index_tasks().await;
    f.runtime
        .routines()
        .prepare_verified_initial(&IndexKey::Root(project.clone()), &project)
        .await
        .unwrap();
    project
}

fn remove_indexes(projects: &[&Path]) {
    for project in projects {
        let index = project.join(".svode/index.db");
        if index.exists() {
            fs::remove_file(index).unwrap();
        }
    }
}

#[tokio::test]
async fn complete_startup_native_mixed_admitted_and_unopened_clean_sources_publish_only_after_readback()
 {
    let mut f = Fixture::new().await;
    relabel(&mut f, "mixed");
    let clean_before = add_clean(&f, "a-clean").await;
    let clean_after = add_clean(&f, "z-clean").await;
    let project = f.project.clone();
    let child = project.join("child");
    let key = IndexKey::Root(project.clone());
    let generation = f
        .runtime
        .routines()
        .observe_verified_incarnation(&key, &project)
        .await
        .unwrap();
    let prior = observe_local_boot_session(&f.host).unwrap();
    let acp = RoutineDiscoveryIntent::generate();
    let property = RoutineDiscoveryIntent::generate();
    admit_marker_acp_with_state(&f, &acp, "acp", false, true, true, prior).await;
    admit_marker_property_with_boot(&f, &property, "property", Some(prior)).await;
    let original_acp = read_run_by_id(&f.root_pool().await, "acp")
        .await
        .unwrap()
        .unwrap();
    let paths = [f.path(&acp), f.path(&property)];
    let (startup, ()) = GlobalFixture::restart_with(f, |_| {
        remove_indexes(&[&project, &child, &clean_before, &clean_after]);
    })
    .await;
    for dir in [&project, &clean_before, &clean_after] {
        assert!(!startup.runtime.owns_project(dir));
    }
    let changed = fixture_boot(startup.host.identity().machine.id);
    let report = startup
        .runtime
        .recover_complete_startup_with_test_observation(None, &|| {
            // The first unrelated source is already observed clean internally,
            // but no project becomes admissible until the complete readback.
            assert!(startup.lifecycle.admit(startup.work("a-clean")).is_err());
            Ok(changed)
        })
        .await
        .unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    assert_eq!(report.prior, Some(vec![]));
    assert_eq!(report.projects.len(), 3);
    for id in ["a-clean", "mixed", "z-clean"] {
        assert_eq!(state(&report, id), StartupRecoveryState::Clean);
        drop(startup.lifecycle.admit(startup.work(id)).unwrap());
    }
    assert!(paths.iter().all(|path| !path.exists()));
    startup.assert_no_ordinary_open().await;
    for dir in [&project, &child, &clean_before, &clean_after] {
        assert!(!dir.join(".svode/index.db").exists());
    }
    assert!(!startup.lifecycle.has_pending_work());
    let pool = startup.inspect(&project).await;
    let mut recovered_acp = read_run_by_id(&pool, "acp").await.unwrap().unwrap();
    assert!(recovered_acp.scope_cessation_at.is_some());
    recovered_acp.scope_cessation_at = original_acp.scope_cessation_at.clone();
    assert_eq!(recovered_acp, original_acp);
    let recovered = read_run_by_id(&pool, "property").await.unwrap().unwrap();
    assert_eq!(
        recovered.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert_eq!(
        recovered.reason_code,
        Some(RoutineRunReasonCode::DispatchFailed)
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM routine_event_queue WHERE queue_key='property'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        "failed"
    );
    drop(pool);
    // Subsequent ordinary open consumes this exact retained claim and
    // verified existing store, not a new owner or a startup writer.
    let claim = startup.owner.claim_project(&project).unwrap();
    assert!(startup.runtime.owns_project_lease(&project, &claim));
    startup
        .runtime
        .open_claimed_project(&NoEffects, &project, claim.clone())
        .await
        .unwrap();
    assert!(startup.runtime.owns_project_lease(&project, &claim));
    assert!(
        startup
            .runtime
            .routines()
            .observe_verified_incarnation(&key, &project)
            .await
            .unwrap()
            == generation
    );

    // A completed driver may be observed again, but cannot attempt the
    // already-clean project's previous recovery writer.
    let again = startup
        .runtime
        .recover_complete_startup_with_test_observation(None, &|| {
            panic!("clean project recovery replay")
        })
        .await
        .unwrap();
    assert_eq!(again.state, StartupRecoveryState::Clean);
}

#[tokio::test]
async fn complete_startup_native_same_boot_property_recovery_and_unbound_marker_do_not_preempt_other_recovery()
 {
    for unbound in [false, true] {
        let mut f = Fixture::new().await;
        relabel(&mut f, "mixed");
        let clean = add_clean(&f, "clean").await;
        let project = f.project.clone();
        let config = f.config.clone();
        let current = observe_local_boot_session(&f.host).unwrap();
        let mut intents = [
            RoutineDiscoveryIntent::generate(),
            RoutineDiscoveryIntent::generate(),
        ];
        intents.sort_by_key(|intent| intent.id());
        let blocked = &intents[0];
        let eligible = &intents[1];
        let blocked_run = if unbound {
            admit_marker_property(&f, blocked, "unbound").await;
            "unbound"
        } else {
            // The property action was admitted on the actual current boot.
            admit_marker_property_with_boot(&f, blocked, "same-boot", Some(current)).await;
            "same-boot"
        };
        // The ACP row models a prior boot on this exact installation.
        let prior_boot = fixture_boot(f.host.identity().machine.id);
        assert_ne!(prior_boot, current);
        let eligible_run = "eligible";
        let (marker, scope, _) =
            admit_marker_acp_with_state(&f, eligible, eligible_run, false, true, false, prior_boot)
                .await;
        let pool = f.root_pool().await;
        // Seed the durable receipt for one prompt through the existing writer.
        assert_eq!(
            change_admitted_run(
                &pool,
                eligible_run,
                scope.runtime,
                fixture_time() + chrono::Duration::seconds(1),
                RoutineRunChange::FirstPrompt,
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Applied
        );
        let prior_acp = read_run_by_id(&pool, eligible_run).await.unwrap().unwrap();
        assert!(prior_acp.terminal_status.is_none());
        assert!(prior_acp.has_unreleased_execution_scope());
        assert!(prior_acp.first_prompt_at.is_some());
        let before = read_run_by_id(&pool, blocked_run).await.unwrap().unwrap();
        let count_runs = "SELECT COUNT(*) FROM routine_runs";
        let original_count = sqlx::query_scalar::<_, i64>(count_runs)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(original_count, 2);
        drop(pool);

        let database = marker.database_incarnation();
        assert_eq!(marker.routine_run_id(), eligible_run);
        assert!(database.matches_existing_recovery_store(&project));
        assert!(f.inventory().unwrap().contains(&marker));
        let blocked_path = f.path(blocked);
        let eligible_path = f.path(eligible);
        let bytes = fs::read(&blocked_path).unwrap();
        let prior_marker_bytes = fs::read(&eligible_path).unwrap();
        let startup = GlobalFixture::restart(f).await;
        assert_eq!(startup.host.identity().machine.id, scope.runtime.machine_id);
        assert_ne!(
            startup.host.identity().instance_id,
            scope.runtime.instance_id
        );
        assert_eq!(observe_local_boot_session(&startup.host).unwrap(), current);
        assert!(database.matches_existing_recovery_store(&project));
        assert_eq!(fs::read(&eligible_path).unwrap(), prior_marker_bytes);
        let report = startup
            .runtime
            .recover_complete_startup(&RepositoryAccessState::new(), None)
            .await
            .unwrap();
        let expected = if unbound {
            StartupRecoveryState::Blocked
        } else {
            StartupRecoveryState::Clean
        };
        assert_eq!(report.state, expected);
        assert_eq!(state(&report, "mixed"), expected);
        assert_eq!(state(&report, "clean"), StartupRecoveryState::Clean);
        let prior = report.prior.unwrap();
        if unbound {
            assert_eq!(prior.len(), 1);
            assert_eq!(prior[0].intent_id, blocked.id());
            assert_eq!(
                prior[0].affected_projects,
                vec![startup.host.local_project_address("mixed".into())]
            );
            assert_eq!(fs::read(&blocked_path).unwrap(), bytes);
            assert_eq!(
                read_run_by_id(&startup.inspect(&project).await, blocked_run)
                    .await
                    .unwrap()
                    .unwrap(),
                before
            );
            assert!(startup.lifecycle.admit(startup.work("mixed")).is_err());
        } else {
            assert!(prior.is_empty());
            assert!(!blocked_path.exists());
            let after = read_run_by_id(&startup.inspect(&project).await, blocked_run)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                after.terminal_status,
                Some(svode_core::routines::model::RoutineRunTerminalStatus::Failed)
            );
            assert_eq!(after.admission, before.admission);
            drop(startup.lifecycle.admit(startup.work("mixed")).unwrap());
        }
        assert!(!eligible_path.exists());
        assert!(database.matches_existing_recovery_store(&project));
        let pool = startup.inspect(&project).await;
        let recovered = read_run_by_id(&pool, eligible_run).await.unwrap().unwrap();
        assert_eq!(
            recovered.terminal_status,
            Some(RoutineRunTerminalStatus::Interrupted)
        );
        assert_eq!(recovered.reason_code, Some(RoutineRunReasonCode::OwnerLost));
        assert!(recovered.scope_cessation_at.is_some());
        assert!(!recovered.has_unreleased_execution_scope());
        assert_eq!(recovered.launch_id, prior_acp.launch_id);
        assert_eq!(recovered.created_at, prior_acp.created_at);
        assert_eq!(recovered.admission, prior_acp.admission);
        assert_eq!(recovered.execution_scope, prior_acp.execution_scope);
        assert_eq!(recovered.first_prompt_at, prior_acp.first_prompt_at);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(count_runs)
                .fetch_one(&pool)
                .await
                .unwrap(),
            original_count
        );
        drop(pool);
        drop(startup.lifecycle.admit(startup.work("clean")).unwrap());
        assert!(startup.runtime.owns_project(&clean));
        assert_eq!(startup.lifecycle.has_pending_work(), unbound);
        startup.assert_no_ordinary_open().await;

        if !unbound {
            let previous_instance = startup.host.identity().instance_id;
            let startup = startup.reopen(&config).await;
            assert_eq!(startup.host.identity().machine.id, scope.runtime.machine_id);
            assert_ne!(startup.host.identity().instance_id, previous_instance);
            let report = startup
                .runtime
                .recover_complete_startup_with_test_observation(None, &|| {
                    panic!("cleared ACP recovery must not read another boot witness")
                })
                .await
                .unwrap();
            assert_eq!(report.state, StartupRecoveryState::Clean);
            assert_eq!(report.prior, Some(vec![]));
            assert!(database.matches_existing_recovery_store(&project));
            assert!(!eligible_path.exists());
            let pool = startup.inspect(&project).await;
            assert_eq!(
                read_run_by_id(&pool, eligible_run).await.unwrap().unwrap(),
                recovered
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>(count_runs)
                    .fetch_one(&pool)
                    .await
                    .unwrap(),
                original_count
            );
            assert!(
                svode_core::routines::operational::read_recovery_blockers(&pool)
                    .await
                    .unwrap()
                    .is_empty()
            );
            drop(startup.lifecycle.admit(startup.work("mixed")).unwrap());
            assert!(!startup.lifecycle.has_pending_work());
            startup.assert_no_ordinary_open().await;
        }
    }
}

#[tokio::test]
async fn complete_startup_native_known_orphan_logical_retarget_and_physical_reregistration_are_scoped()
 {
    for mode in ["orphan", "logical", "physical", "removed-space"] {
        let mut f = Fixture::new().await;
        relabel(&mut f, "prior");
        let replacement = add_clean(&f, "unrelated").await;
        let child = mode == "removed-space";
        let intent = RoutineDiscoveryIntent::generate();
        admit_marker_acp_with_state(
            &f,
            &intent,
            "old",
            child,
            true,
            true,
            fixture_boot(f.host.identity().machine.id),
        )
        .await;
        let marker_path = f.path(&intent);
        let bytes = fs::read(&marker_path).unwrap();
        let old = f.project.clone();
        match mode {
            "orphan" => registry::remove(&f.config, "prior").unwrap(),
            "logical" => {
                registry::remove(&f.config, "prior").unwrap();
                registry::remove(&f.config, "unrelated").unwrap();
                registry::add(&f.config, "prior", replacement.to_str().unwrap()).unwrap();
            }
            "physical" => {
                registry::remove(&f.config, "prior").unwrap();
                registry::add(&f.config, "renamed", old.to_str().unwrap()).unwrap();
            }
            _ => fs::write(old.join(".svode/config.json"), r#"{"name":"Removed"}"#).unwrap(),
        };
        let startup = GlobalFixture::restart(f).await;
        let report = startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| {
                panic!("retarget/orphan cannot select prior writer")
            })
            .await
            .unwrap();
        assert_eq!(report.state, StartupRecoveryState::Blocked);
        let prior = report.prior.as_ref().unwrap();
        assert_eq!(prior.len(), 1);
        assert_eq!(prior[0].intent_id, intent.id());
        let affected = match mode {
            "orphan" => None,
            "physical" => Some("renamed"),
            _ => Some("prior"),
        };
        assert_eq!(
            prior[0].affected_projects,
            affected
                .map(|id| startup.host.local_project_address(id.into()))
                .into_iter()
                .collect::<Vec<_>>()
        );
        if let Some(id) = affected {
            assert_eq!(state(&report, id), StartupRecoveryState::Blocked);
            assert!(startup.lifecycle.admit(startup.work(id)).is_err());
        }
        if mode != "logical" {
            assert_eq!(state(&report, "unrelated"), StartupRecoveryState::Clean);
            drop(startup.lifecycle.admit(startup.work("unrelated")).unwrap());
        }
        assert!(startup.lifecycle.has_pending_work()); // orphan is global Stop fence
        assert_eq!(fs::read(marker_path).unwrap(), bytes);
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_native_foreign_claim_missing_or_corrupt_store_never_become_clean() {
    for mode in ["foreign", "missing", "corrupt"] {
        let mut f = Fixture::new().await;
        relabel(&mut f, "uncertain");
        let clean = add_clean(&f, "clean").await;
        let root = f.project.clone();
        let child_db = database_path(&root.join("child"));
        let (startup, foreign) = GlobalFixture::restart_with(f, |old| match mode {
            "foreign" => {
                let owner = LocalOwner::embedded(old).unwrap();
                let claim = owner.claim_project(&root).unwrap();
                Some((owner, claim))
            }
            "missing" => {
                fs::remove_file(&child_db).unwrap();
                None
            }
            _ => {
                fs::write(&child_db, b"not sqlite").unwrap();
                None
            }
        })
        .await;
        let report = startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no marker"))
            .await
            .unwrap();
        assert_eq!(
            report.state,
            if mode == "foreign" {
                StartupRecoveryState::Blocked
            } else {
                StartupRecoveryState::Unknown
            }
        );
        assert_eq!(report.prior, Some(vec![]));
        assert_eq!(state(&report, "clean"), StartupRecoveryState::Clean);
        assert_ne!(state(&report, "uncertain"), StartupRecoveryState::Clean);
        assert!(startup.lifecycle.admit(startup.work("uncertain")).is_err());
        drop(startup.lifecycle.admit(startup.work("clean")).unwrap());
        assert!(startup.runtime.owns_project(&clean));
        assert_eq!(startup.runtime.owns_project(&root), mode != "foreign");
        if mode == "foreign" {
            assert!(
                startup
                    .runtime
                    .routines()
                    .open_keys_for_project(&root)
                    .await
                    .is_empty()
            );
        } else if mode == "missing" {
            assert!(!child_db.exists());
        } else {
            assert_eq!(fs::read(&child_db).unwrap(), b"not sqlite");
        }
        startup.assert_no_ordinary_open().await;
        assert!(startup.lifecycle.has_pending_work());
        drop(foreign);
    }
}

#[tokio::test]
async fn complete_startup_native_global_unknown_after_earlier_clean_is_never_downgraded() {
    for loss in ["anchor", "registry", "earlier-clean-store"] {
        let mut f = Fixture::new().await;
        relabel(&mut f, "b-recovery");
        let early = add_clean(&f, "a-clean").await;
        let late = add_clean(&f, "z-late").await;
        let project = f.project.clone();
        let intent = RoutineDiscoveryIntent::generate();
        admit_marker_acp_with_state(
            &f,
            &intent,
            "old",
            false,
            true,
            false,
            fixture_boot(f.host.identity().machine.id),
        )
        .await;
        let marker = f.path(&intent);
        let before = read_run_by_id(&f.root_pool().await, "old")
            .await
            .unwrap()
            .unwrap();
        let startup = GlobalFixture::restart(f).await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        let changed_once = AtomicBool::new(false);
        let report = startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| {
                if !changed_once.swap(true, Ordering::SeqCst) {
                    match loss {
                        "anchor" => {
                            fs::remove_file(integrity_anchor(startup.host.config_dir())).unwrap()
                        }
                        "registry" => {
                            fs::remove_file(registry::file(startup.host.config_dir())).unwrap()
                        }
                        _ => {
                            let db = database_path(&early);
                            let original = db.with_extension("parked");
                            fs::rename(&db, &original).unwrap();
                            fs::copy(&original, &db).unwrap();
                        }
                    }
                }
                Ok(changed)
            })
            .await
            .unwrap();
        assert!(changed_once.load(Ordering::SeqCst));
        assert_eq!(report.state, StartupRecoveryState::Unknown);
        assert_eq!(report.prior, None);
        for id in ["a-clean", "b-recovery", "z-late"] {
            assert_eq!(state(&report, id), StartupRecoveryState::Unknown);
            assert!(startup.lifecycle.admit(startup.work(id)).is_err());
        }
        assert!(
            startup
                .runtime
                .routines()
                .open_keys_for_project(&late)
                .await
                .is_empty()
        );
        assert_eq!(
            read_run_by_id(&startup.inspect(&project).await, "old")
                .await
                .unwrap()
                .unwrap(),
            before
        );
        assert!(marker.exists());
        assert!(startup.lifecycle.has_pending_work());
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_unavailable_preserves_claims_and_rejects_replacement_on_return() {
    use crate::mcp::context::{CallerPaths, resolve_context};

    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let active = f.project.clone();
    let folder = add_clean(&f, "disk").await;
    let parked = folder.with_file_name("offline");
    let config = f.config.clone();
    let registry_bytes = fs::read(registry::file(&config)).unwrap();
    let anchor = fs::read(integrity_anchor(&config)).unwrap();
    let startup = GlobalFixture::restart(f).await;
    let scan = || {
        startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no marker"))
    };
    assert_eq!(scan().await.unwrap().state, StartupRecoveryState::Clean);
    let database = fs::read(database_path(&folder)).unwrap();
    fs::rename(&folder, &parked).unwrap();
    assert!(startup.lifecycle.admit(startup.work(&id)).is_err());
    let report = scan().await.unwrap();
    assert_eq!(state(&report, "disk"), StartupRecoveryState::Blocked);
    assert_eq!(state(&report, &id), StartupRecoveryState::Clean);
    drop(startup.lifecycle.admit(startup.work(&id)).unwrap());
    let context = |path: &Path| {
        resolve_context(
            Some(startup.host.config_dir()),
            CallerPaths {
                project_path: Some(path),
                caller_cwd: None,
            },
            || None,
        )
        .unwrap()
        .unwrap()
    };
    let retained = startup
        .runtime
        .prepare_local_mcp_claim(&context(&active))
        .await
        .unwrap();
    assert!(!retained.is_ephemeral());
    assert!(
        startup
            .runtime
            .prepare_local_mcp_claim(&context(&parked))
            .await
            .is_err()
    );
    assert_eq!(
        startup.owner.project_owner(&parked).unwrap(),
        Some(startup.owner.identity())
    );
    assert!(
        startup
            .runtime
            .begin_protected_topology(&folder)
            .await
            .is_err()
    );
    assert!(!startup.lifecycle.stop_if_idle());
    assert!(
        !startup
            .lifecycle
            .stop_for_update(Some(&startup.lifecycle.status().confirmation))
    );
    // A copy of every logical record is not the former physical claim.
    fs::create_dir_all(folder.join(".svode")).unwrap();
    for name in ["config.json", "local.json", "routines.db"] {
        fs::copy(
            parked.join(".svode").join(name),
            folder.join(".svode").join(name),
        )
        .unwrap();
    }
    assert!(startup.runtime.recheck_local_mcp_claim(&retained).is_err());
    assert!(startup.lifecycle.admit(startup.work(&id)).is_err());
    for _ in 0..2 {
        assert!(scan().await.unwrap().prior.is_none());
        assert!(startup.lifecycle.admit(startup.work("disk")).is_err());
        assert!(!startup.lifecycle.stop_if_idle());
        assert_eq!(
            startup.owner.project_owner(&parked).unwrap(),
            Some(startup.owner.identity())
        );
    }
    fs::rename(&folder, folder.with_file_name("copy")).unwrap();
    fs::rename(&parked, &folder).unwrap();
    assert_eq!(scan().await.unwrap().state, StartupRecoveryState::Clean);
    drop(startup.lifecycle.admit(startup.work("disk")).unwrap());
    assert_eq!(fs::read(database_path(&folder)).unwrap(), database);
    assert_eq!(fs::read(registry::file(&config)).unwrap(), registry_bytes);
    assert_eq!(fs::read(integrity_anchor(&config)).unwrap(), anchor);
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn complete_startup_unavailable_preserves_a_current_marker_without_fencing_an_independent_source()
 {
    let f = Fixture::new().await;
    let mut admission = f.admission(false, true);
    let id = f.project_id.clone();
    let project = f.project.clone();
    let parked = project.with_file_name("offline");
    let safe = add_clean(&f, "safe").await;
    let startup = GlobalFixture::restart(f).await;
    let scan = || {
        startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("current marker"))
    };
    assert_eq!(scan().await.unwrap().state, StartupRecoveryState::Clean);
    admission.runtime.instance_id = startup.host.identity().instance_id;
    admission.initiator = RoutineRunInitiator::Explicit {
        caller: startup.host.identity().owner(),
    };
    let intent = RoutineDiscoveryIntent::generate();
    let definition = RoutineDefinition {
        name: Some("Routine".into()),
        description: None,
        enabled: Some(true),
        trigger: RoutineTrigger::Manual,
        action: RoutineAction::RunAgent {
            executor: "actor".into(),
        },
        body: "Fixture".into(),
    };
    let lease = startup.owner.claim_project(&project).unwrap();
    startup
        .runtime
        .open_claimed_project(&NoEffects, &project, lease.clone())
        .await
        .unwrap();
    startup.runtime.await_index_tasks().await;
    let work = startup.lifecycle.admit(startup.work(&id)).unwrap();
    let marker = startup
        .owner
        .prepare_routine_discovery(
            &startup.host,
            &lease,
            &startup.runtime,
            &intent,
            &NewAdmittedRoutineRun {
                routine_run_id: "current",
                routine_id: "routine",
                definition_fingerprint: "fixture",
                definition: &definition,
                admission: &admission,
                operation_key: None,
                launch_id: Some("fixture-launch"),
                accepted_at: fixture_time(),
            },
        )
        .await
        .unwrap();
    let store = fs::read(database_path(&project)).unwrap();
    fs::rename(&project, &parked).unwrap();
    for _ in 0..2 {
        let report = scan().await.unwrap();
        assert_eq!(state(&report, &id), StartupRecoveryState::Blocked);
        assert_eq!(state(&report, "safe"), StartupRecoveryState::Clean);
        assert!(startup.runtime.startup_allows_path(&safe));
        drop(startup.lifecycle.admit(startup.work("safe")).unwrap());
        assert!(startup.lifecycle.admit(startup.work(&id)).is_err());
        assert!(
            startup
                .owner
                .routine_discovery_inventory(&startup.host)
                .unwrap()
                == std::slice::from_ref(&marker)
        );
        assert_eq!(fs::read(database_path(&parked)).unwrap(), store);
    }
    fs::rename(&parked, &project).unwrap();
    assert_eq!(scan().await.unwrap().state, StartupRecoveryState::Clean);
    drop(work);
    startup
        .runtime
        .close_project(&NoEffects, &project, false)
        .await;
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn complete_startup_unavailable_of_a_previously_unverified_project_fences_changes() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let project = f.project.clone();
    let child_store = database_path(&project.join("child"));
    let missing_store = child_store.with_extension("backup");
    let parked = project.with_file_name("offline");
    let safe = add_clean(&f, "safe").await;
    let startup = GlobalFixture::restart(f).await;
    let scan = || {
        startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no marker"))
    };
    fs::rename(&child_store, &missing_store).unwrap();
    assert_eq!(
        state(&scan().await.unwrap(), "safe"),
        StartupRecoveryState::Clean
    );
    assert!(!startup.runtime.startup_allows_path(&project));

    fs::rename(&project, &parked).unwrap();
    assert!(scan().await.unwrap().prior.is_none());
    assert!(startup.runtime.startup_catalogue_available());
    assert!(!startup.runtime.startup_allows_path(&safe));
    assert!(startup.lifecycle.admit(startup.work("safe")).is_err());
    fs::rename(&parked, &project).unwrap();
    fs::rename(&missing_store, &child_store).unwrap();
    assert_eq!(
        state(&scan().await.unwrap(), &id),
        StartupRecoveryState::Clean
    );
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn complete_startup_unavailable_keeps_prior_space_fence_and_independent_source() {
    let mut f = Fixture::new().await;
    relabel(&mut f, "disk");
    let independent = add_clean(&f, "clean").await;
    let intent = RoutineDiscoveryIntent::generate();
    admit_marker_acp_with_state(
        &f,
        &intent,
        "old",
        true,
        true,
        true,
        fixture_boot(f.host.identity().machine.id),
    )
    .await;
    let marker = f.path(&intent);
    let marker_bytes = fs::read(&marker).unwrap();
    let project = f.project.clone();
    let child = project.join("child");
    let adopted = independent.join("adopted");
    let parked = project.with_file_name("parked");
    let safe = add_clean(&f, "safe").await;
    let startup = GlobalFixture::restart(f).await;
    fs::rename(&child, &adopted).unwrap();
    fs::rename(&project, &parked).unwrap();
    fs::write(
        independent.join(".svode/config.json"),
        r#"{"name":"Changed","spaces":[{"id":"renamed","path":"adopted"}]}"#,
    )
    .unwrap();
    let old_store = fs::read(database_path(&adopted)).unwrap();
    for _ in 0..2 {
        let report = startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("detached marker"))
            .await
            .unwrap();
        let prior = report.prior.as_ref().unwrap();
        assert_eq!(prior.len(), 1);
        assert_eq!(prior[0].intent_id, intent.id());
        for id in ["disk", "clean"] {
            assert!(
                prior[0]
                    .affected_projects
                    .contains(&startup.host.local_project_address(id.into()))
            );
            assert_eq!(state(&report, id), StartupRecoveryState::Blocked);
            assert!(startup.lifecycle.admit(startup.work(id)).is_err());
        }
        assert!(startup.runtime.startup_allows_path(&safe));
        drop(startup.lifecycle.admit(startup.work("safe")).unwrap());
        assert!(startup.lifecycle.has_pending_work());
        assert_eq!(fs::read(&marker).unwrap(), marker_bytes);
        assert_eq!(fs::read(database_path(&adopted)).unwrap(), old_store);
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_unavailable_does_not_forget_a_verified_registry_after_failed_observation()
{
    for malformed in [true, false] {
        let f = Fixture::new().await;
        let config = f.config.clone();
        let active = f.project.clone();
        let id = f.project_id.clone();
        let absent = active.with_file_name("absent");
        let file = active.join(".svode/config.json");
        let bytes = fs::read(&file).unwrap();
        registry::add(&config, "disk", absent.to_str().unwrap()).unwrap();
        let startup = GlobalFixture::restart(f).await;
        if malformed {
            fs::write(&file, b"{").unwrap();
        } else {
            std::os::unix::fs::symlink(absent.with_file_name("not-mounted"), &absent).unwrap();
        }
        let scan = || {
            startup
                .runtime
                .recover_complete_startup_with_test_observation(None, &|| panic!("no marker"))
        };
        assert!(scan().await.unwrap().prior.is_none());
        assert!(startup.runtime.startup_catalogue_available());
        if malformed {
            fs::write(&file, &bytes).unwrap();
        } else {
            fs::remove_file(&absent).unwrap();
        }
        registry::remove(&config, "disk").unwrap();
        for _ in 0..2 {
            assert!(scan().await.unwrap().prior.is_none());
            assert!(!startup.runtime.startup_catalogue_available());
            assert!(startup.lifecycle.admit(startup.work(&id)).is_err());
            assert!(!startup.lifecycle.stop_if_idle());
        }
        registry::add(&config, "disk", absent.to_str().unwrap()).unwrap();
        let report = scan().await.unwrap();
        assert_eq!(state(&report, &id), StartupRecoveryState::Clean);
        assert_eq!(state(&report, "disk"), StartupRecoveryState::Blocked);
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_unavailable_preserves_observed_space_before_any_clean_publication() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let child = f.project.join("child");
    let parked = f.project.with_file_name("original-child");
    let dangling = f.project.with_file_name("disk");
    std::os::unix::fs::symlink(dangling.with_file_name("not-mounted"), &dangling).unwrap();
    registry::add(&f.config, "disk", dangling.to_str().unwrap()).unwrap();
    let startup = GlobalFixture::restart(f).await;
    let scan = || {
        startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no marker"))
    };
    assert!(scan().await.unwrap().prior.is_none());
    fs::remove_file(dangling).unwrap();
    fs::rename(&child, &parked).unwrap();
    fs::create_dir_all(child.join(".svode")).unwrap();
    for name in ["config.json", "local.json", "routines.db"] {
        fs::copy(
            parked.join(".svode").join(name),
            child.join(".svode").join(name),
        )
        .unwrap();
    }
    assert!(scan().await.unwrap().prior.is_none());
    assert!(startup.lifecycle.admit(startup.work(&id)).is_err());
    assert!(!startup.lifecycle.stop_if_idle());
    fs::rename(&child, child.with_file_name("replacement")).unwrap();
    fs::rename(&parked, &child).unwrap();
    let report = scan().await.unwrap();
    assert_eq!(state(&report, &id), StartupRecoveryState::Clean);
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn complete_startup_unavailable_ready_space_overlap_stays_blocked_after_independent_return() {
    let f = Fixture::new().await;
    let disk = add_clean(&f, "disk").await;
    let parked = disk.with_file_name("offline");
    let id = f.project_id.clone();
    let child = f.project.join("child");
    registry::add(&f.config, "second-owner", child.to_str().unwrap()).unwrap();
    let startup = GlobalFixture::restart(f).await;
    let db = fs::read(database_path(&child)).unwrap();
    let authority = fs::read(child.join(".svode/local.json")).unwrap();
    fs::rename(&disk, &parked).unwrap();
    for attempt in 0..3 {
        if attempt == 1 {
            fs::rename(&parked, &disk).unwrap();
        }
        let report = startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no marker"))
            .await
            .unwrap();
        assert_eq!(report.state, StartupRecoveryState::Blocked);
        for address in [id.as_str(), "second-owner"] {
            assert_eq!(state(&report, address), StartupRecoveryState::Blocked);
            assert!(startup.lifecycle.admit(startup.work(address)).is_err());
        }
        assert_eq!(
            startup.lifecycle.admit(startup.work("disk")).is_ok(),
            attempt > 0
        );
        assert!(!startup.lifecycle.stop_if_idle());
        assert_eq!(fs::read(database_path(&child)).unwrap(), db);
        assert_eq!(
            fs::read(child.join(".svode/local.json")).unwrap(),
            authority
        );
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_unavailable_dangling_alias_invalid_registration_and_race_fail_closed() {
    for case in [
        "dangling",
        "ancestor",
        "relative",
        "duplicate",
        "changed",
        "not-dir",
        "physical",
    ] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let other = f.project.with_file_name("other");
        let path = match case {
            "dangling" => {
                std::os::unix::fs::symlink(other.with_file_name("nonexistent"), &other).unwrap();
                other
            }
            "ancestor" => {
                std::os::unix::fs::symlink(&f.project, &other).unwrap();
                other.join("absent")
            }
            "relative" => PathBuf::from("unknown/relative"),
            "not-dir" => {
                fs::write(&other, b"file").unwrap();
                other.join("absent")
            }
            "physical" => {
                std::os::unix::fs::symlink(&f.project, &other).unwrap();
                other
            }
            "duplicate" => {
                registry::add(&f.config, "ambiguous", other.to_str().unwrap()).unwrap();
                other
            }
            _ => other,
        };
        registry::add(&f.config, "missing", path.to_str().unwrap()).unwrap();
        let root = f.project.clone();
        let startup = GlobalFixture::restart(f).await;
        let (_, guard) = startup.runtime.observation_gate(&root).await;
        let attempt = startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no marker"));
        tokio::pin!(attempt);
        if case == "changed" {
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(attempt.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            fs::create_dir(&path).unwrap();
        }
        drop(guard);
        let report = attempt.await.unwrap();
        assert!(report.prior.is_none(), "{case}");
        assert!(startup.lifecycle.admit(startup.work(&id)).is_err());
        assert!(!startup.lifecycle.stop_if_idle());
        assert_eq!(
            startup.runtime.startup_catalogue_available(),
            !matches!(case, "relative" | "duplicate")
        );
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_native_verified_empty_is_not_missing_or_unknown_installation() {
    for mode in [
        "empty",
        "missing-registry",
        "unknown-anchor",
        "alias",
        "missing-root",
    ] {
        let f = Fixture::new().await;
        let original = f.project.clone();
        let config = f.config.clone();
        let id = f.project_id.clone();
        if matches!(mode, "empty" | "missing-registry" | "unknown-anchor") {
            registry::remove(&config, &id).unwrap();
        } else if mode == "alias" {
            registry::add(&config, "alias", original.to_str().unwrap()).unwrap();
        } else {
            registry::add(
                &config,
                "missing",
                original.with_file_name("unavailable").to_str().unwrap(),
            )
            .unwrap();
        }
        let (startup, ()) = GlobalFixture::restart_with(f, |_| {
            if mode == "missing-registry" {
                fs::remove_file(registry::file(&config)).unwrap();
            } else if mode == "unknown-anchor" {
                fs::remove_file(integrity_anchor(&config)).unwrap();
            }
        })
        .await;
        let report = startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no marker"))
            .await
            .unwrap();
        if mode == "empty" {
            assert_eq!(report.state, StartupRecoveryState::Clean);
            assert_eq!(report.prior, Some(vec![]));
            assert!(report.projects.is_empty());
            assert!(!startup.lifecycle.has_pending_work());
            assert!(startup.lifecycle.stop_if_idle());
        } else if mode == "missing-root" {
            assert_eq!(report.prior, Some(vec![]));
            assert_eq!(state(&report, "missing"), StartupRecoveryState::Blocked);
            assert_eq!(state(&report, &id), StartupRecoveryState::Clean);
            drop(startup.lifecycle.admit(startup.work(&id)).unwrap());
            assert!(startup.lifecycle.admit(startup.work("missing")).is_err());
            assert!(startup.lifecycle.has_pending_work());
            assert!(!startup.lifecycle.stop_if_idle());
        } else {
            assert_eq!(report.state, StartupRecoveryState::Unknown);
            assert_eq!(report.prior, None);
            assert!(startup.lifecycle.has_pending_work());
            assert!(!startup.lifecycle.stop_if_idle());
        }
        // Missing/aliased registry cannot authorize arbitrary reads; a
        // known available root may still be retained without opening it.
        assert_eq!(
            startup.runtime.owns_project(&original),
            mode == "missing-root"
        );
        if mode != "missing-root" {
            assert!(
                startup
                    .runtime
                    .routines()
                    .open_keys_for_project(&original)
                    .await
                    .is_empty()
            );
        }
        assert_eq!(registry::file(&config).exists(), mode != "missing-registry");
        assert_eq!(integrity_anchor(&config).exists(), mode != "unknown-anchor");
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_native_matching_anchor_with_unexpected_prior_loss_fences_before_row_and_retry()
 {
    let f = Fixture::new().await;
    let project = f.project.clone();
    let mut intents = [
        RoutineDiscoveryIntent::generate(),
        RoutineDiscoveryIntent::generate(),
    ];
    intents.sort_by_key(|intent| intent.id());
    let eligible = &intents[0];
    let other = &intents[1];
    admit_marker_acp_with_state(
        &f,
        eligible,
        "selected",
        false,
        true,
        false,
        fixture_boot(f.host.identity().machine.id),
    )
    .await;
    admit_marker_property(&f, other, "other").await;
    let before = read_run_by_id(&f.root_pool().await, "selected")
        .await
        .unwrap()
        .unwrap();
    let selected_path = f.path(eligible);
    let startup = GlobalFixture::restart(f).await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    let changed_once = AtomicBool::new(false);
    let report = startup
        .runtime
        .recover_complete_startup_with_test_observation(None, &|| {
            if !changed_once.swap(true, Ordering::SeqCst) {
                // Fault injection in this isolated namespace: emulate an
                // unexpected matching anchor/marker update outside the driver's
                // exact selected recovery. Keep the real native transaction and
                // same anchor incarnation so mere continuity isn't enough.
                let transaction = startup.owner.discovery_transaction(&startup.host).unwrap();
                let namespace = startup
                    .owner
                    .checked_discovery_namespace(&startup.host, &transaction)
                    .unwrap();
                let inventory = namespace.verify_continuity().unwrap();
                let name = marker_name(other.id());
                let (record, observed) = namespace.read(&name, false).unwrap();
                let snapshot = observed.metadata().unwrap();
                namespace
                    .unlink_observed(&inventory.anchor, &name, &record, &observed, &snapshot)
                    .unwrap();
            }
            Ok(changed)
        })
        .await
        .unwrap();
    assert!(changed_once.load(Ordering::SeqCst));
    assert_eq!(report.state, StartupRecoveryState::Unknown);
    assert_eq!(report.prior, None);
    assert!(selected_path.exists());
    assert_eq!(
        startup
            .owner
            .routine_discovery_inventory(&startup.host)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        read_run_by_id(&startup.inspect(&project).await, "selected")
            .await
            .unwrap()
            .unwrap(),
        before
    );
    assert!(startup.lifecycle.has_pending_work());
    // The newly matching set cannot silently replace the retained original
    // cut on a retry, even with a positive boot observation.
    let retry = startup
        .runtime
        .recover_complete_startup_with_test_observation(None, &|| {
            panic!("unexpected prior loss is not a recovery cut")
        })
        .await
        .unwrap();
    assert_eq!(retry.state, StartupRecoveryState::Unknown);
    assert_eq!(retry.prior, None);
    assert!(selected_path.exists());
    assert_eq!(
        read_run_by_id(&startup.inspect(&project).await, "selected")
            .await
            .unwrap()
            .unwrap(),
        before
    );
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn ephemeral_native_prior_orphan_matches_original_project_and_moved_space_but_not_distinct_source()
 {
    use crate::mcp::context::{CallerPaths, resolve_context};

    let f = Fixture::new().await;
    let original = f.project.clone();
    let old_space = original.join("child");
    let reparented = original.with_file_name("reparented");
    let moved_space = reparented.join("moved");
    let distinct = original.with_file_name("distinct");
    let intent = RoutineDiscoveryIntent::generate();
    admit_marker_acp_with_state(
        &f,
        &intent,
        "orphan",
        true,
        true,
        true,
        fixture_boot(f.host.identity().machine.id),
    )
    .await;
    let marker = f.path(&intent);
    let marker_bytes = fs::read(&marker).unwrap();
    registry::remove(&f.config, &f.project_id).unwrap();
    let (startup, ()) = GlobalFixture::restart_with(f, |_| {
        fs::create_dir_all(reparented.join(".svode")).unwrap();
        fs::write(
            reparented.join(".svode/config.json"),
            r#"{"name":"Different root","spaces":[{"id":"moved","path":"moved"}]}"#,
        )
        .unwrap();
        // The same native child directory leaves its original parent and
        // gets a new ready Space reference. Its old marker still applies.
        fs::rename(&old_space, &moved_space).unwrap();
        fs::create_dir_all(distinct.join(".svode")).unwrap();
        fs::write(
            distinct.join(".svode/config.json"),
            r#"{"name":"Distinct"}"#,
        )
        .unwrap();
    })
    .await;
    let report = startup
        .runtime
        .recover_complete_startup_with_test_observation(None, &|| {
            panic!("a known orphan must not select historical store recovery")
        })
        .await
        .unwrap();
    assert_eq!(report.state, StartupRecoveryState::Blocked);
    let prior = report.prior.unwrap();
    assert_eq!(prior.len(), 1);
    assert_eq!(prior[0].intent_id, intent.id());
    assert!(prior[0].affected_projects.is_empty());

    let target = |path: &Path| {
        resolve_context(
            Some(startup.host.config_dir()),
            CallerPaths {
                project_path: Some(path),
                caller_cwd: None,
            },
            || None,
        )
        .unwrap()
        .unwrap()
    };
    for denied in [&original, &reparented, &moved_space] {
        assert!(
            startup
                .runtime
                .prepare_local_mcp_claim(&target(denied))
                .await
                .is_err()
        );
        assert!(!startup.runtime.owns_project(denied));
        assert!(startup.owner.project_owner(denied).unwrap().is_none());
    }
    let bytes = fs::read(registry::file(startup.host.config_dir())).unwrap();
    let admitted = startup
        .runtime
        .prepare_local_mcp_claim(&target(&distinct))
        .await
        .unwrap();
    assert!(admitted.is_ephemeral());
    assert_eq!(admitted.owner_project(), distinct);
    startup.runtime.recheck_local_mcp_claim(&admitted).unwrap();
    assert_eq!(fs::read(&marker).unwrap(), marker_bytes);
    assert_eq!(
        fs::read(registry::file(startup.host.config_dir())).unwrap(),
        bytes
    );
    assert!(!database_path(&distinct).exists());
    assert!(!distinct.join(".svode/index.db").exists());
    assert!(startup.lifecycle.has_pending_work()); // unrelated orphan remains global Stop fence
    startup.assert_no_ordinary_open().await;
    drop(admitted);
    assert!(startup.owner.project_owner(&distinct).unwrap().is_none());
    assert!(startup.lifecycle.has_pending_work());
}

#[tokio::test]
async fn ephemeral_native_individual_startup_cut_is_not_complete_driver_publication() {
    use crate::mcp::context::{CallerPaths, resolve_context};

    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let outside = f.project.with_file_name("outside");
    let startup = GlobalFixture::restart(f).await;
    fs::create_dir_all(outside.join(".svode")).unwrap();
    fs::write(outside.join(".svode/config.json"), r#"{"name":"Outside"}"#).unwrap();
    let candidate = resolve_context(
        Some(startup.host.config_dir()),
        CallerPaths {
            project_path: Some(&outside),
            caller_cwd: None,
        },
        || None,
    )
    .unwrap()
    .unwrap();
    let address = startup.host.local_project_address(id.clone());
    startup
        .runtime
        .claim_startup_project(&address)
        .await
        .unwrap();
    assert!(
        startup
            .runtime
            .observe_startup_project(&address)
            .await
            .unwrap()
    );
    // The previous ordinary registered path remains admissible, but
    // a single-source report cannot authorize new ephemeral claims.
    drop(startup.lifecycle.admit(startup.work(&id)).unwrap());
    assert!(
        startup
            .runtime
            .prepare_local_mcp_claim(&candidate)
            .await
            .is_err()
    );
    assert!(startup.owner.project_owner(&outside).unwrap().is_none());
    let complete = startup
        .runtime
        .recover_complete_startup_with_test_observation(None, &|| panic!("no prior marker"))
        .await
        .unwrap();
    assert_eq!(complete.state, StartupRecoveryState::Clean);
    let claim = startup
        .runtime
        .prepare_local_mcp_claim(&candidate)
        .await
        .unwrap();
    startup.runtime.recheck_local_mcp_claim(&claim).unwrap();
    drop(claim);
    assert!(startup.owner.project_owner(&outside).unwrap().is_none());
    assert!(!database_path(&outside).exists());
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn ephemeral_native_lost_anchor_after_complete_publication_revokes_prepared_claim() {
    use crate::mcp::context::{CallerPaths, resolve_context};

    let f = Fixture::new().await;
    let outside = f.project.with_file_name("outside");
    registry::remove(&f.config, &f.project_id).unwrap();
    let startup = GlobalFixture::restart(f).await;
    fs::create_dir_all(outside.join(".svode")).unwrap();
    fs::write(outside.join(".svode/config.json"), r#"{"name":"Outside"}"#).unwrap();
    let target = resolve_context(
        Some(startup.host.config_dir()),
        CallerPaths {
            project_path: Some(&outside),
            caller_cwd: None,
        },
        || None,
    )
    .unwrap()
    .unwrap();
    let report = startup
        .runtime
        .recover_complete_startup_with_test_observation(None, &|| panic!("no marker"))
        .await
        .unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    let claim = startup
        .runtime
        .prepare_local_mcp_claim(&target)
        .await
        .unwrap();
    let anchor = integrity_anchor(startup.host.config_dir());
    fs::remove_file(&anchor).unwrap();
    assert!(startup.runtime.recheck_local_mcp_claim(&claim).is_err());
    assert!(
        startup
            .runtime
            .prepare_local_mcp_claim(&target)
            .await
            .is_err()
    );
    assert!(startup.lifecycle.has_pending_work());
    assert!(!anchor.exists());
    assert_eq!(
        startup.owner.project_owner(&outside).unwrap(),
        Some(startup.owner.identity())
    );
    drop(claim);
    assert!(startup.owner.project_owner(&outside).unwrap().is_none());
    assert!(!database_path(&outside).exists());
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn protected_short_native_registered_open_and_retire_drain_exact_short_or_served_entry() {
    use crate::mcp::context::{CallerPaths, resolve_context};
    use svode_core::{
        actors::resolver::ActorCatalogState, git::state::GitRuntime,
        page::nonce::WriteNonceRegistry, runtime::session::SharedProjectSessionServices,
    };

    // Existing actual prepared registered-store fixture. The short
    // selection itself never opens an index or operational store.
    let f = Fixture::new().await;
    let root = f.project.clone();
    let child = root.join("child");
    let startup = GlobalFixture::restart(f).await;
    assert_eq!(
        startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no markers"))
            .await
            .unwrap()
            .state,
        StartupRecoveryState::Clean
    );
    let services = SharedProjectSessionServices {
        git: Arc::new(GitRuntime::without_cli()),
        access: Arc::new(RepositoryAccessState::new()),
        nonces: Arc::new(WriteNonceRegistry::new()),
        actors: Arc::new(ActorCatalogState::new()),
        access_store: startup.host.config_dir().join("repository-access.json"),
    };
    let target = |path: &Path| {
        resolve_context(
            Some(startup.host.config_dir()),
            CallerPaths {
                project_path: Some(path),
                caller_cwd: None,
            },
            || None,
        )
        .unwrap()
        .unwrap()
    };
    let claim = startup
        .runtime
        .prepare_local_mcp_claim(&target(&root))
        .await
        .unwrap();
    let short = startup
        .runtime
        .prepare_local_mcp_request(claim, services.clone())
        .await
        .unwrap();
    assert!(!short.uses_served_index());
    assert!(short.shares_services(&startup.runtime, &services));
    assert!(startup.runtime.index().project_roots().await.is_empty());

    // The existing actual ordinary open must not create/replace its index
    // while the short request still owns it, even after bounded timeout.
    assert!(
        startup
            .runtime
            .open_claimed_project(
                &NoEffects,
                &root,
                startup.owner.claim_project(&root).unwrap()
            )
            .await
            .is_err()
    );
    assert!(startup.runtime.index().project_roots().await.is_empty());
    startup
        .runtime
        .recheck_local_mcp_request(&short)
        .await
        .unwrap();
    drop(short);
    startup.runtime.sessions().close(&root).await;
    startup
        .runtime
        .open_claimed_project(
            &NoEffects,
            &root,
            startup.owner.claim_project(&root).unwrap(),
        )
        .await
        .unwrap();
    startup.runtime.await_index_tasks().await;
    assert!(startup.runtime.index().is_project_open(&root).await);

    let root_claim = startup
        .runtime
        .prepare_local_mcp_claim(&target(&root))
        .await
        .unwrap();
    let child_claim = startup
        .runtime
        .prepare_local_mcp_claim(&target(&child))
        .await
        .unwrap();
    let first = startup
        .runtime
        .prepare_local_mcp_request(root_claim, services.clone())
        .await
        .unwrap();
    let second = startup
        .runtime
        .prepare_local_mcp_request(child_claim, services.clone())
        .await
        .unwrap();
    assert!(first.uses_served_index() && second.uses_served_index());
    assert!(first.same_entry(&second));
    assert!(second.shares_services(&startup.runtime, &services));
    assert_eq!(second.owner_project(), root);
    assert_eq!(
        second.target().project_path,
        svode_core::system_path::user_facing_path(&child)
    );

    // No service/cache/store retirement while an accepted prepared
    // served-index holder is still active.
    startup
        .runtime
        .close_project(&NoEffects, &root, false)
        .await;
    assert!(startup.runtime.index().is_project_open(&root).await);
    assert!(startup.runtime.owns_project(&root));
    startup
        .runtime
        .recheck_local_mcp_request(&second)
        .await
        .unwrap();
    drop((first, second));
    // Closing the entry is not closing the already served owner.
    startup.runtime.sessions().close(&root).await;
    assert!(startup.runtime.index().is_project_open(&root).await);
    assert!(
        !startup
            .runtime
            .routines()
            .open_keys_for_project(&root)
            .await
            .is_empty()
    );
    startup
        .runtime
        .close_project(&NoEffects, &root, false)
        .await;
    assert!(!startup.runtime.index().is_project_open(&root).await);
    assert!(startup.lifecycle.status().work.is_empty());
}

#[tokio::test]
async fn local_mcp_work_native_registered_alias_and_distinct_nested_source_share_existing_retirement_fence()
 {
    use crate::channel::RequestAddress;
    use crate::error::AppError;
    use crate::mcp::context::{CallerPaths, resolve_context};
    use svode_core::{
        actors::resolver::ActorCatalogState, git::state::GitRuntime,
        page::nonce::WriteNonceRegistry, runtime::session::SharedProjectSessionServices,
    };

    let f = Fixture::new().await;
    let root = f.project.clone();
    let child = root.join("child");
    let nested = root.join("distinct");
    fs::create_dir_all(nested.join(".svode")).unwrap();
    fs::write(nested.join(".svode/config.json"), r#"{"name":"Distinct"}"#).unwrap();
    let id = f.project_id.clone();
    let startup = GlobalFixture::restart(f).await;
    assert_eq!(
        startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no markers"))
            .await
            .unwrap()
            .state,
        StartupRecoveryState::Clean
    );
    let services = SharedProjectSessionServices {
        git: Arc::new(GitRuntime::without_cli()),
        access: Arc::new(RepositoryAccessState::new()),
        nonces: Arc::new(WriteNonceRegistry::new()),
        actors: Arc::new(ActorCatalogState::new()),
        access_store: startup.host.config_dir().join("repository-access.json"),
    };
    let address = startup.host.local_project_address(id.clone());
    for (target_root, registered) in [(&child, true), (&nested, false)] {
        let target = resolve_context(
            Some(startup.host.config_dir()),
            CallerPaths {
                project_path: Some(target_root),
                caller_cwd: None,
            },
            || None,
        )
        .unwrap()
        .unwrap();
        let prepare = || async {
            let claim = startup
                .runtime
                .prepare_local_mcp_claim(&target)
                .await
                .unwrap();
            startup
                .runtime
                .prepare_local_mcp_request(claim, services.clone())
                .await
                .unwrap()
        };
        let prepared = prepare().await;
        let retiring = startup
            .lifecycle
            .begin_project_retirement(address.clone(), &root)
            .unwrap();
        assert!(
            startup
                .runtime
                .admit_local_mcp_request(&startup.lifecycle, prepared, services.clone())
                .await
                .is_err()
        );
        assert_eq!(startup.lifecycle.status().work.len(), 1); // only existing retirement
        drop(retiring);
        let admitted = startup
            .runtime
            .admit_local_mcp_request(&startup.lifecycle, prepare().await, services.clone())
            .await
            .unwrap();
        let visible = startup.lifecycle.status().work;
        assert_eq!(visible.len(), 1);
        let Work::Operation {
            operation,
            address: actual,
        } = &visible[0].work
        else {
            panic!("ordinary Operation")
        };
        assert_eq!(operation, "local_mcp_request");
        if registered {
            assert_eq!(
                actual,
                &RequestAddress::Project {
                    project: address.clone()
                }
            );
            assert_eq!(admitted.owner_project(), root);
            assert!(startup.owner.project_owner(&child).unwrap().is_none());
        } else {
            assert_eq!(actual, &RequestAddress::Host);
            assert_eq!(admitted.owner_project(), target_root);
            assert!(
                !serde_json::to_string(&visible)
                    .unwrap()
                    .contains(target_root.to_str().unwrap())
            );
        }
        assert_eq!(
            admitted.target().project_path,
            svode_core::system_path::user_facing_path(target_root)
        );
        startup
            .runtime
            .recheck_admitted_local_mcp_request(&startup.lifecycle, &admitted)
            .await
            .unwrap();
        let Err(AppError::ProjectLiveWork { work }) = startup
            .lifecycle
            .begin_project_retirement(address.clone(), &root)
        else {
            panic!("the same accepted physical Work must fence retirement")
        };
        assert_eq!(work, visible);
        drop(admitted);
        assert!(startup.lifecycle.status().work.is_empty());
        let owner_root = if registered { &root } else { &nested };
        startup.runtime.sessions().close(owner_root).await;
        if !registered {
            assert!(startup.owner.project_owner(&nested).unwrap().is_none());
        }
        drop(
            startup
                .lifecycle
                .begin_project_retirement(address.clone(), &root)
                .unwrap(),
        );
    }
    assert!(startup.runtime.owns_project(&root));
    assert!(!database_path(&nested).exists());
    assert!(!nested.join(".svode/index.db").exists());
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn current_short_source_native_registered_alias_reuses_actual_store_then_served_index() {
    use crate::mcp::context::{CallerPaths, resolve_context};
    use svode_core::{
        actors::resolver::ActorCatalogState, git::state::GitRuntime,
        page::nonce::WriteNonceRegistry, runtime::session::SharedProjectSessionServices,
    };

    let f = Fixture::new().await;
    let root = f.project.clone();
    let child = root.join("child");
    let startup = GlobalFixture::restart(f).await;
    assert_eq!(
        startup
            .runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no markers"))
            .await
            .unwrap()
            .state,
        StartupRecoveryState::Clean
    );
    let services = SharedProjectSessionServices {
        git: Arc::new(GitRuntime::without_cli()),
        access: Arc::new(RepositoryAccessState::new()),
        nonces: Arc::new(WriteNonceRegistry::new()),
        actors: Arc::new(ActorCatalogState::new()),
        access_store: startup.host.config_dir().join("repository-access.json"),
    };
    let target = resolve_context(
        Some(startup.host.config_dir()),
        CallerPaths {
            project_path: Some(&child),
            caller_cwd: None,
        },
        || None,
    )
    .unwrap()
    .unwrap();
    let admit = || async {
        let claim = startup
            .runtime
            .prepare_local_mcp_claim(&target)
            .await
            .unwrap();
        let prepared = startup
            .runtime
            .prepare_local_mcp_request(claim, services.clone())
            .await
            .unwrap();
        startup
            .runtime
            .admit_local_mcp_request(&startup.lifecycle, prepared, services.clone())
            .await
            .unwrap()
    };
    let key = IndexKey::Space {
        project: root.clone(),
        space_id: "child".into(),
    };
    let before_keys = startup
        .runtime
        .routines()
        .open_keys_for_project(&root)
        .await;
    assert!(before_keys.contains(&key));
    let short = admit().await;
    assert!(!short.prepared().uses_served_index());
    assert_eq!(
        short.target().project_path,
        svode_core::system_path::user_facing_path(&child)
    );
    let result = startup
        .runtime
        .prepare_admitted_local_mcp_source(&startup.lifecycle, &short)
        .await
        .unwrap();
    assert_eq!(result.key, key);
    assert_eq!(result.space_dir, child);
    assert!(result.freshness.verified_at.is_some());
    assert!(startup.runtime.index().project_roots().await.is_empty());
    assert!(
        startup
            .runtime
            .routines()
            .open_keys_for_project(&child)
            .await
            .is_empty()
    );
    assert_eq!(
        startup
            .runtime
            .routines()
            .open_keys_for_project(&root)
            .await
            .len(),
        before_keys.len()
    );
    drop(short);
    startup.runtime.sessions().close(&root).await;
    assert!(
        startup
            .runtime
            .routines()
            .open_keys_for_project(&root)
            .await
            .contains(&key)
    );

    startup
        .runtime
        .open_claimed_project(
            &NoEffects,
            &root,
            startup.owner.claim_project(&root).unwrap(),
        )
        .await
        .unwrap();
    startup.runtime.await_index_tasks().await;
    let served = admit().await;
    assert!(served.prepared().uses_served_index());
    let served_pool = startup.runtime.index().existing_pool(&key).await.unwrap();
    let served_freshness = startup
        .runtime
        .index()
        .freshness(std::slice::from_ref(&key))
        .await
        .unwrap();
    let result = startup
        .runtime
        .prepare_admitted_local_mcp_source(&startup.lifecycle, &served)
        .await
        .unwrap();
    assert_eq!(result.key, key);
    assert_eq!(result.space_dir, child);
    assert_eq!(result.freshness.verified_at, served_freshness.verified_at);
    assert!(
        startup
            .runtime
            .routines()
            .open_keys_for_project(&child)
            .await
            .is_empty()
    );
    drop(served);
    startup.runtime.sessions().close(&root).await;
    assert!(!served_pool.is_closed());
    startup
        .runtime
        .close_project(&NoEffects, &root, false)
        .await;
    assert!(served_pool.is_closed());
    assert!(startup.lifecycle.status().work.is_empty());
}

#[cfg(any(target_os = "macos", windows))]
#[tokio::test]
async fn passive_observation_cannot_clear_the_recovery_fence() {
    let startup = GlobalFixture::restart(Fixture::new().await).await;
    for inventory in [false, true] {
        let snapshot = startup.lifecycle.passive_snapshot(0, inventory);
        assert!(snapshot.recovery);
        assert_eq!(snapshot.counts, Default::default());
        assert!(!startup.lifecycle.stop_if_idle());
    }
    startup.assert_no_ordinary_open().await;
    startup.runtime.prove_clean_startup().await.unwrap();
    assert!(!startup.lifecycle.passive_snapshot(0, false).recovery);
}
