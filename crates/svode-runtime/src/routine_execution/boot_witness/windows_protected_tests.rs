use super::*;
use crate::{
    lifecycle::{
        BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
        Work,
    },
    project_runtime::{ProjectHost, StartupRecoveryState},
};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};
use svode_core::{
    process::execution_scope::{ExecutionScopeKind, ExecutionScopeWitness},
    project::registry,
    routines::{
        model::{
            RoutineAction, RoutineDefinition, RoutineExecutionOwner, RoutineManualProjection,
            RoutineManualRequest, RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunInitiator,
            RoutineTrigger,
        },
        operational::{RoutineScopedNoSendReason, RoutineScopedNoSendSettlement, read_run_by_key},
        storage::database_path,
    },
};
use uuid::Uuid;

struct NoEffects;
impl ProjectHost for NoEffects {
    async fn repair_project(&self, _: &Path) {}
    async fn repair_scope(&self, _: &Path, _: &Path) {}
    async fn release_index_keys(&self, _: Vec<IndexKey>) {}
    async fn space_unready(&self, _: IndexKey) {}
    fn publish(&self, _: crate::signals::ProjectSignal) {}
    fn commit_creations(&self, _: &Path) {}
}
fn guarantees() -> Guarantees {
    Guarantees {
        mode: RuntimeMode::OnDemand,
        supervisor: Supervisor::Detached,
        last_logout: LoginSurvival::Unknown,
        boot_start: BootStart::NotStarted,
        condition: HostCondition::NoUserManager,
        action: OwnerAction::ConfigureSupervisor,
    }
}

struct Fixture {
    project: PathBuf,
    config: PathBuf,
    id: String,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    runtime: ProjectRuntime,
    lifecycle: Lifecycle,
    lease: ProjectLease,
    pool: SqlitePool,
    root: tempfile::TempDir,
}
impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let project = base.join("project");
        let config = base.join("config");
        fs::create_dir_all(project.join(".svode")).unwrap();
        fs::write(
            project.join(".svode/config.json"),
            r#"{"name":"Protected Windows"}"#,
        )
        .unwrap();
        let fixture_storage = RoutineStoreState::new();
        let pool = fixture_storage
            .get_or_create(&IndexKey::Root(project.clone()), &project)
            .await
            .unwrap();
        drop(pool);
        fixture_storage.close_all().await;
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let id = registry::register(&config, &project).unwrap();
        let startup = crate::local::lock_startup(&config).await.unwrap();
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let (runtime, lifecycle) =
            ProjectRuntime::prepared_startup_recovery(host.clone(), owner.clone(), guarantees())
                .unwrap();
        // Real startup lock and current .owner sibling evidence, exact
        // registered physical source and existing DB, never missing-anchor repair.
        runtime
            .initialize_fresh_routine_discovery_for_test(&lifecycle, &startup)
            .await
            .unwrap();
        assert!(
            runtime
                .initialize_fresh_routine_discovery_for_test(&lifecycle, &startup)
                .await
                .is_err()
        );
        drop(startup);
        let report = runtime
            .recover_complete_startup(&Default::default(), None)
            .await
            .unwrap();
        assert_eq!(report.state, StartupRecoveryState::Clean);
        let lease = owner.claim_project(&project).unwrap();
        let project = project.canonicalize().unwrap();
        runtime
            .open_claimed_project(&NoEffects, &project, lease.clone())
            .await
            .unwrap();
        runtime.await_index_tasks().await;
        let pool = runtime
            .routines()
            .reopen_current_verified(&IndexKey::Root(project.clone()), &project)
            .await
            .unwrap();
        Self {
            root,
            project,
            config,
            id,
            host,
            owner,
            runtime,
            lifecycle,
            lease,
            pool,
        }
    }

    async fn admit(&self) -> (Box<AdmittedPreparedRoutineExecution<'static>>, WorkLease) {
        self.admit_with_key(None).await
    }

    async fn admit_with_key(
        &self,
        operation_key: Option<Uuid>,
    ) -> (Box<AdmittedPreparedRoutineExecution<'static>>, WorkLease) {
        let scope = RoutineBootScope {
            project_id: self.id.clone(),
            owner: RoutineOwnerDescriptor {
                kind: RoutineOwnerKind::Project,
                space_id: "root".into(),
                owner_path: ".".into(),
            },
            runtime: RoutineExecutionOwner {
                machine_id: self.host.identity().machine.id,
                instance_id: self.host.identity().instance_id,
            },
            routine_id: "fixture-agent".into(),
            routine_run_id: "run".into(),
            launch_id: "launch".into(),
        };
        let work = self
            .lifecycle
            .admit_in_project(
                Work::AgentTurn {
                    agent: "fixture".into(),
                    session: None,
                    cwd: self.project.clone(),
                },
                Some(self.host.local_project_address(self.id.clone())),
            )
            .unwrap();
        let admission = RoutineRunAdmission {
            project_id: scope.project_id.clone(),
            owner: scope.owner.clone(),
            executor: RoutineExecutionAgent::Agent {
                actor_id: "actor".into(),
                agent: Some("fixture".into()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: self.host.identity().owner(),
            },
            runtime: scope.runtime,
            manual_request: operation_key.map(|_| RoutineManualRequest {
                confirmed_previous_run_id: None,
                projection: RoutineManualProjection::Interface,
                expected_fingerprint: None,
            }),
            boot_witness: None,
            execution_scope_id: None,
            property_owner_boot_witness: None,
        };
        let definition = RoutineDefinition {
            name: Some("Windows fixture".into()),
            description: None,
            enabled: Some(true),
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "actor".into(),
            },
            body: "Fixture".into(),
        };
        let fingerprint = svode_core::routines::parser::execution_fingerprint(&definition);
        let prepared = PreparedLocalRoutineExecution::prepare(
            &self.host,
            &self.owner,
            &self.lease,
            scope.clone(),
        )
        .unwrap();
        let result = prepared
            .admit_manual(
                &self.host,
                &self.owner,
                &self.lease,
                &self.runtime,
                &self.lifecycle,
                &work,
                NewAdmittedRoutineRun {
                    routine_run_id: &scope.routine_run_id,
                    routine_id: &scope.routine_id,
                    definition_fingerprint: &fingerprint,
                    definition: &definition,
                    admission: &admission,
                    operation_key,
                    launch_id: Some(&scope.launch_id),
                    accepted_at: Utc::now(),
                },
            )
            .await
            .unwrap();
        let PreparedManualAdmissionResult::Admitted(execution) = result else {
            panic!("actual marked manual admission must commit");
        };
        assert_eq!(
            self.owner
                .routine_discovery_inventory(&self.host)
                .unwrap()
                .len(),
            1
        );
        (execution, work)
    }

    /// Drive the real one-time native Job in an isolated fixture without an
    /// agent protocol or network. The exact existing scope writer precedes
    /// activation. No persisted fixture scope or synthetic proof is accepted.
    async fn bound_job(
        &self,
        admitted: Box<AdmittedPreparedRoutineExecution<'static>>,
    ) -> (
        MarkedStart<'static>,
        RoutineBootScope,
        ExecutionScopeWitness,
    ) {
        let AdmittedPreparedRoutineExecution { prepared, start } = *admitted;
        let PreparedLocalRoutineExecution {
            scope, boot, plan, ..
        } = prepared;
        let command = plan.command(
            OsStr::new("cmd.exe"),
            &["/D".into(), "/C".into(), "exit 0".into()],
        );
        let pending = command.prepare().await.unwrap();
        let witness = pending.witness().clone();
        assert_eq!(witness.observation().kind, ExecutionScopeKind::WindowsJob);
        assert!(witness.confirmed_cessation().is_none());
        start
            .verify_marker(&self.host, &self.owner, &self.lease, &self.runtime)
            .await
            .unwrap();
        assert_eq!(
            bind_admitted_execution_scope(&self.pool, &scope, &boot, &witness)
                .await
                .unwrap(),
            RoutineRunChangeResult::Applied
        );
        let tree = pending.activate().await.unwrap();
        tree.kill().await;
        assert!(witness.confirmed_cessation().is_some());
        (start, scope, witness)
    }

    async fn reopen(
        self,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        String,
        Arc<RuntimeHost>,
        LocalOwner,
        ProjectRuntime,
        Lifecycle,
    ) {
        let Self {
            root,
            project,
            config,
            id,
            host,
            owner,
            runtime,
            lifecycle,
            lease,
            pool,
        } = self;
        pool.close().await;
        drop((pool, runtime, lifecycle, lease, owner, host));
        let (host, owner, runtime, lifecycle) = reopen_owner(&config);
        (root, project, config, id, host, owner, runtime, lifecycle)
    }
}

fn reopen_owner(config: &Path) -> (Arc<RuntimeHost>, LocalOwner, ProjectRuntime, Lifecycle) {
    let host = Arc::new(RuntimeHost::open(config).unwrap());
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    let (runtime, lifecycle) =
        ProjectRuntime::prepared_startup_recovery(host.clone(), owner.clone(), guarantees())
            .unwrap();
    (host, owner, runtime, lifecycle)
}

#[tokio::test]
async fn windows_protected_actual_marked_job_terminal_and_clearance() {
    let f = Fixture::new().await;
    let (admitted, work) = f.admit().await;
    let (start, scope, witness) = f.bound_job(admitted).await;
    let before = read_run_by_id(&f.pool, "run").await.unwrap().unwrap();
    // This inert fixture process cannot send ACP. The exact no-send outcome
    // uses the ordinary marked writer; only the real empty Job proof may
    // release the already terminal run / marker / original Work.
    let settlement = RoutineScopedNoSendSettlement::new(
        before,
        Utc::now(),
        RoutineScopedNoSendReason::Cancelled,
        "fixture did not send",
        "fixture-source",
        "fixture-agent",
    )
    .unwrap();
    let current = || {
        start
            .protection
            .matches(&f.lease, &scope, witness.observation().id)
    };
    assert_eq!(
        f.owner
            .record_live_marked_scoped_no_send(
                &f.host,
                &f.lease,
                &f.runtime,
                &start.marker,
                &witness,
                &settlement,
                &current,
            )
            .await
            .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let terminal = read_run_by_id(&f.pool, "run").await.unwrap().unwrap();
    assert!(terminal.terminal_status.is_some() && terminal.scope_cessation_at.is_none());
    assert!(f.lifecycle.has_pending_work());
    let proof = witness.confirmed_cessation().unwrap();
    assert_eq!(
        f.owner
            .release_live_marked_acp_scope(
                &f.host,
                &f.lease,
                &f.runtime,
                &start.marker,
                &terminal,
                Utc::now(),
                &witness,
                &proof,
                &current,
                || release_verified_scope_work(&start.protection, &scope, witness.observation().id)
                    .map_err(RoutineDiscoveryError::from),
            )
            .await
            .unwrap(),
        RoutineRunChangeResult::Applied
    );
    drop(work);
    assert!(
        f.owner
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
    assert!(!f.lifecycle.has_pending_work());
    let after = read_run_by_id(&f.pool, "run").await.unwrap().unwrap();
    assert_eq!(after.terminal_status, terminal.terminal_status);
    assert!(after.scope_cessation_at.is_some());
}

#[tokio::test]
async fn windows_protected_same_boot_prior_job_retains_fence() {
    let f = Fixture::new().await;
    let (admitted, work) = f.admit().await;
    let (start, _, witness) = f.bound_job(admitted).await;
    let marker_id = start.marker.intent_id();
    let before = read_run_by_id(&f.pool, "run").await.unwrap().unwrap();
    // Old instance's exact Job is ended, but this proof is lost with the
    // owner. No durable terminal result; mere owner loss cannot release ACP.
    drop((start, work, witness));
    let (_root, project, _config, id, host, owner, runtime, lifecycle) = f.reopen().await;
    let report = runtime
        .recover_complete_startup(&Default::default(), None)
        .await
        .unwrap();
    assert_eq!(report.state, StartupRecoveryState::Blocked);
    assert!(
        report
            .prior
            .unwrap()
            .iter()
            .any(|marker| marker.intent_id == marker_id)
    );
    assert!(lifecycle.has_pending_work());
    assert!(!lifecycle.stop_if_idle());
    assert!(runtime.hold_repository(&project).is_none());
    assert!(
        runtime
            .open_claimed_project(&NoEffects, &project, owner.claim_project(&project).unwrap())
            .await
            .is_err()
    );
    let pool = svode_core::routines::storage::reopen_current_pool(&database_path(&project))
        .await
        .unwrap();
    assert_eq!(read_run_by_id(&pool, "run").await.unwrap().unwrap(), before);
    assert_eq!(owner.routine_discovery_inventory(&host).unwrap().len(), 1);
    let address = host.local_project_address(id);
    assert!(
        lifecycle
            .admit(Work::Operation {
                operation: "git".into(),
                address: crate::channel::RequestAddress::Project { project: address }
            })
            .is_err()
    );
}

#[tokio::test]
async fn windows_protected_reopen_valid_and_missing_or_corrupt_evidence_refuses() {
    for damage in [
        "none",
        "missing-anchor",
        "corrupt-anchor",
        "missing-db",
        "corrupt-db",
        "unknown-marker",
        "foreign-anchor",
    ] {
        let f = Fixture::new().await;
        let (_root, project, config, _id, _host, owner, runtime, lifecycle) = f.reopen().await;
        let anchor = config.join("routine-discovery-integrity-v1");
        match damage {
            "none" => (),
            "missing-anchor" => fs::remove_file(&anchor).unwrap(),
            "corrupt-anchor" => fs::write(&anchor, b"not an anchor").unwrap(),
            "missing-db" => fs::remove_file(database_path(&project)).unwrap(),
            "corrupt-db" => fs::write(database_path(&project), b"not a database").unwrap(),
            "foreign-anchor" => {
                let foreign = Fixture::new().await;
                fs::copy(
                    foreign.config.join("routine-discovery-integrity-v1"),
                    &anchor,
                )
                .unwrap();
            }
            "unknown-marker" => {
                fs::write(config.join(".rt/routine-discovery-future"), b"unknown").unwrap()
            }
            _ => unreachable!(),
        }
        let report = runtime
            .recover_complete_startup(&Default::default(), None)
            .await
            .unwrap();
        if damage == "none" {
            assert_eq!(report.state, StartupRecoveryState::Clean);
            assert!(!lifecycle.has_pending_work());
        } else {
            assert_ne!(report.state, StartupRecoveryState::Clean);
            assert!(lifecycle.has_pending_work());
            assert!(!lifecycle.stop_if_idle());
            assert!(runtime.hold_repository(&project).is_none());
            assert!(
                runtime
                    .open_claimed_project(
                        &NoEffects,
                        &project,
                        owner.claim_project(&project).unwrap()
                    )
                    .await
                    .is_err()
            );
            if damage == "missing-anchor" {
                assert!(!anchor.exists());
            }
            if damage == "missing-db" {
                assert!(!database_path(&project).exists());
            }
        }
    }
}

/// Synthetic elapsed samples only: the native Job/marker/old-owner/store
/// are real, but this is not evidence of rebooting the product.
#[tokio::test]
async fn windows_protected_synthetic_lower_samples_rechecked_against_exact_old_witness() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let f = Fixture::new().await;
    let key = Uuid::new_v4();
    let (admitted, work) = f.admit_with_key(Some(key)).await;
    let (start, scope, witness) = f.bound_job(admitted).await;
    // Keep the synthetic prompt receipt in the same row as the native Job.
    assert_eq!(
        change_admitted_run(
            &f.pool,
            "run",
            scope.runtime,
            Utc::now(),
            RoutineRunChange::FirstPrompt,
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let before = read_run_by_id(&f.pool, "run").await.unwrap().unwrap();
    assert!(before.terminal_status.is_none() && before.first_prompt_at.is_some());
    assert!(before.has_unreleased_execution_scope());
    let mut markers = f.owner.routine_discovery_inventory(&f.host).unwrap();
    assert_eq!(markers.len(), 1);
    let marker = markers.pop().unwrap();
    assert!(marker == start.marker);
    let database = marker.database_incarnation();
    assert!(database.matches_existing_recovery_store(&f.project));
    let saved = serde_json::to_value(
        before
            .admission
            .as_ref()
            .unwrap()
            .boot_witness
            .as_ref()
            .unwrap(),
    )
    .unwrap();
    let old_ms = saved["windowsUptimeMs"]
        .as_u64()
        .expect("immutable native Windows uptime");
    assert!(old_ms > 100);
    drop((start, work, witness));
    let (_root, project, config, _id, host, owner, runtime, lifecycle) = f.reopen().await;
    let machine = host.identity().machine.id;
    assert_eq!(machine, scope.runtime.machine_id);
    assert_ne!(host.identity().instance_id, scope.runtime.instance_id);
    let count = AtomicU64::new(0);
    let changed = || {
        let n = count.fetch_add(1, Ordering::SeqCst);
        // Initial lower sample, then equality at a later transaction
        // recheck. No durable row or marker may be changed by that sample.
        Ok(LocalBootObservation::from_windows_uptime_read(
            machine,
            if n < 3 { 1 + n } else { old_ms },
        )
        .unwrap())
    };
    let report = runtime
        .recover_complete_startup_with_test_observation(None, &changed)
        .await
        .unwrap();
    assert_ne!(report.state, StartupRecoveryState::Clean);
    assert!(count.load(Ordering::SeqCst) > 3);
    assert!(lifecycle.has_pending_work());
    let pool = svode_core::routines::storage::reopen_current_pool(&database_path(&project))
        .await
        .unwrap();
    assert_eq!(read_run_by_id(&pool, "run").await.unwrap().unwrap(), before);
    assert_eq!(
        read_run_by_key(&pool, &scope.owner, &scope.routine_id, key)
            .await
            .unwrap()
            .as_ref(),
        Some(&before)
    );
    let retained = owner.routine_discovery_inventory(&host).unwrap();
    assert!(retained.len() == 1 && retained[0] == marker);
    assert!(database.matches_existing_recovery_store(&project));
    pool.close().await;

    // A different fresh value on every recheck is valid only because
    // it remains strictly lower than the original immutable admission.
    let count = AtomicU64::new(1);
    let lower = || {
        let ms = count.fetch_add(1, Ordering::SeqCst);
        assert!(ms < old_ms);
        Ok(LocalBootObservation::from_windows_uptime_read(machine, ms).unwrap())
    };
    let report = runtime
        .recover_complete_startup_with_test_observation(None, &lower)
        .await
        .unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    assert!(count.load(Ordering::SeqCst) > 4);
    assert!(!lifecycle.has_pending_work());
    let pool = svode_core::routines::storage::reopen_current_pool(&database_path(&project))
        .await
        .unwrap();
    let after = read_run_by_id(&pool, "run").await.unwrap().unwrap();
    assert_eq!(after.admission, before.admission);
    assert_eq!(after.execution_scope, before.execution_scope);
    assert_eq!(after.first_prompt_at, before.first_prompt_at);
    assert_eq!(after.launch_id, before.launch_id);
    assert_eq!(
        after.terminal_status,
        Some(RoutineRunTerminalStatus::Interrupted)
    );
    assert_eq!(after.reason_code, Some(RoutineRunReasonCode::OwnerLost));
    assert!(after.scope_cessation_at.is_some() && !after.has_unreleased_execution_scope());
    assert!(owner.routine_discovery_inventory(&host).unwrap().is_empty());
    assert!(database.matches_existing_recovery_store(&project));
    assert!(lifecycle.status().work.is_empty());
    pool.close().await;

    let previous_instance = host.identity().instance_id;
    runtime.close_all(&NoEffects).await;
    drop((runtime, owner, lifecycle, host));
    let (host, owner, runtime, lifecycle) = reopen_owner(&config);
    assert_eq!(host.identity().machine.id, machine);
    assert_ne!(host.identity().instance_id, previous_instance);
    let report = runtime
        .recover_complete_startup_with_test_observation(None, &|| {
            panic!("clean startup must not read another boot witness")
        })
        .await
        .unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    assert_eq!(report.prior, Some(vec![]));
    assert!(owner.routine_discovery_inventory(&host).unwrap().is_empty());
    assert!(database.matches_existing_recovery_store(&project));
    let pool = svode_core::routines::storage::reopen_current_pool(&database_path(&project))
        .await
        .unwrap();
    assert_eq!(
        read_run_by_key(&pool, &scope.owner, &scope.routine_id, key)
            .await
            .unwrap(),
        Some(after)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM routine_runs")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
    assert!(lifecycle.status().work.is_empty());
    assert!(!lifecycle.has_pending_work());
}

#[tokio::test]
async fn windows_protected_prior_marker_refuses_copied_database_even_with_synthetic_lower_sample() {
    let f = Fixture::new().await;
    let (admitted, work) = f.admit().await;
    let (start, _, witness) = f.bound_job(admitted).await;
    let marker_id = start.marker.intent_id();
    let prior = read_run_by_id(&f.pool, "run").await.unwrap().unwrap();
    drop((start, work, witness));
    let (_root, project, _config, _id, host, owner, runtime, lifecycle) = f.reopen().await;
    let database = database_path(&project);
    let original = database.with_extension("old");
    fs::rename(&database, &original).unwrap();
    fs::copy(&original, &database).unwrap();
    let machine = host.identity().machine.id;
    let report = runtime
        .recover_complete_startup_with_test_observation(None, &|| {
            Ok(LocalBootObservation::from_windows_uptime_read(machine, 1).unwrap())
        })
        .await
        .unwrap();
    assert_ne!(report.state, StartupRecoveryState::Clean);
    assert!(lifecycle.has_pending_work());
    assert!(runtime.hold_repository(&project).is_none());
    assert!(
        owner
            .routine_discovery_inventory(&host)
            .unwrap()
            .iter()
            .any(|marker| marker.intent_id() == marker_id)
    );
    let pool = svode_core::routines::storage::reopen_current_pool(&database)
        .await
        .unwrap();
    assert_eq!(read_run_by_id(&pool, "run").await.unwrap().unwrap(), prior);
}

#[tokio::test]
async fn windows_protected_fixture_bootstrap_refuses_unknown_owner_sibling() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("cfg");
    let project = root.path().join("project");
    fs::create_dir_all(project.join(".svode")).unwrap();
    fs::write(project.join(".svode/config.json"), r#"{"name":"Fixture"}"#).unwrap();
    let project = project.canonicalize().unwrap();
    let fixture_storage = RoutineStoreState::new();
    let pool = fixture_storage
        .get_or_create(&IndexKey::Root(project.clone()), &project)
        .await
        .unwrap();
    drop(pool);
    fixture_storage.close_all().await;
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    registry::register(&config, &project).unwrap();
    let startup = crate::local::lock_startup(&config).await.unwrap();
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    fs::write(
        config.join(".rt/p-foreign.owner"),
        b"unknown owner evidence",
    )
    .unwrap();
    let (runtime, lifecycle) =
        ProjectRuntime::prepared_startup_recovery(host.clone(), owner, guarantees()).unwrap();
    assert!(
        runtime
            .initialize_fresh_routine_discovery_for_test(&lifecycle, &startup)
            .await
            .is_err()
    );
    assert!(!config.join("routine-discovery-integrity-v1").exists());
    drop(startup);
    assert_ne!(
        runtime
            .recover_complete_startup(&Default::default(), None)
            .await
            .unwrap()
            .state,
        StartupRecoveryState::Clean
    );
    assert!(lifecycle.has_pending_work());
}
