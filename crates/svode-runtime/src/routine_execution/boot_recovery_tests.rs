//! Actual isolated common-host owner, registry and operational store. Only
//! the kernel boot observation is synthetic; no process is started/replayed.

use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use svode_core::{
    project::registry,
    routines::{
        model::{
            RoutineAction, RoutineDefinition, RoutineExecutionAgent, RoutineExecutionOwner,
            RoutineExecutionTrigger, RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunAdmission,
            RoutineRunInitiator, RoutineRunReasonCode, RoutineRunTerminalStatus, RoutineTrigger,
        },
        operational::{NewAdmittedRoutineRun, RoutineRunAdmitResult, admit_run, read_run_by_id},
        storage,
    },
};
use uuid::Uuid;

#[path = "boot_witness/manual_admission_tests.rs"]
mod manual_admission_tests;

struct Fixture {
    _root: tempfile::TempDir,
    config: PathBuf,
    project: PathBuf,
    space: PathBuf,
    project_id: String,
    child: bool,
}

struct NoEffects;
impl crate::project_runtime::ProjectHost for NoEffects {
    async fn repair_project(&self, _: &Path) {}
    async fn repair_scope(&self, _: &Path, _: &Path) {}
    async fn release_index_keys(&self, _: Vec<IndexKey>) {}
    async fn space_unready(&self, _: IndexKey) {}
    fn publish(&self, _: crate::signals::ProjectSignal) {}
    fn commit_creations(&self, _: &Path) {}
}

async fn open_prepared_runtime(
    source: &ResolvedRoutineOwner,
    lease: &ProjectLease,
) -> ProjectRuntime {
    let runtime = ProjectRuntime::prepared_routines();
    runtime
        .open_claimed_project(&NoEffects, &source.project_path, lease.clone())
        .await
        .unwrap();
    runtime.await_index_tasks().await;
    runtime
}

fn lifecycle_for(host: &RuntimeHost) -> Lifecycle {
    use crate::lifecycle::{
        BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
    };
    Lifecycle::new(
        host.identity().instance_id,
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Detached,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::NoUserManager,
            action: OwnerAction::ConfigureSupervisor,
        },
    )
}

fn accept_scope_work(
    lifecycle: &Lifecycle,
    host: &RuntimeHost,
    scope: &RoutineBootScope,
    cwd: &Path,
) -> WorkLease {
    lifecycle
        .admit_in_project(
            Work::AgentTurn {
                agent: "scripted".into(),
                session: None,
                cwd: cwd.canonicalize().unwrap(),
            },
            Some(host.local_project_address(scope.project_id.clone())),
        )
        .unwrap()
}

fn write_config(path: &Path, json: &str) {
    fs::create_dir_all(path.join(".svode")).unwrap();
    fs::write(path.join(".svode/config.json"), json).unwrap();
}

impl Fixture {
    async fn new(child: bool) -> (Self, Arc<RuntimeHost>, LocalOwner, ProjectLease) {
        Self::new_fixture(child, false).await
    }

    async fn new_with_discovery(child: bool) -> (Self, Arc<RuntimeHost>, LocalOwner, ProjectLease) {
        Self::new_fixture(child, true).await
    }

    async fn new_fixture(
        child: bool,
        fresh_discovery: bool,
    ) -> (Self, Arc<RuntimeHost>, LocalOwner, ProjectLease) {
        let root = tempfile::Builder::new()
            .prefix("boot-r-")
            .tempdir_in("/tmp")
            .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let config = root.path().join("cfg");
        let project = root.path().join("project");
        let space = if child {
            write_config(
                &project,
                r#"{"name":"Project","spaces":[{"id":"space","path":"child"}]}"#,
            );
            let space = project.join("child");
            write_config(&space, r#"{"name":"Child"}"#);
            space
        } else {
            write_config(&project, r#"{"name":"Project"}"#);
            project.clone()
        };
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let project_id = registry::register(&config, &project).unwrap();
        let listener = LocalOwner::elect_for_test(&host).unwrap();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if fresh_discovery {
            listener
                .initialize_fresh_routine_discovery_for_test(&host)
                .unwrap();
        }
        let lease = listener.claim_project(&project).unwrap();
        (
            Self {
                _root: root,
                config,
                project,
                space,
                project_id,
                child,
            },
            host,
            listener,
            lease,
        )
    }

    fn scope(&self, host: &RuntimeHost, run: &str) -> RoutineBootScope {
        RoutineBootScope {
            project_id: self.project_id.clone(),
            owner: RoutineOwnerDescriptor {
                kind: if self.child {
                    RoutineOwnerKind::Space
                } else {
                    RoutineOwnerKind::Project
                },
                space_id: if self.child { "space" } else { "root" }.into(),
                owner_path: ".".into(),
            },
            runtime: RoutineExecutionOwner {
                machine_id: host.identity().machine.id,
                instance_id: host.identity().instance_id,
            },
            routine_id: "routine".into(),
            routine_run_id: run.into(),
            launch_id: run.into(),
        }
    }

    async fn replacement(&self, location: &Path) -> (Arc<RuntimeHost>, LocalOwner, ProjectLease) {
        let host = Arc::new(RuntimeHost::open(&self.config).unwrap());
        let listener = LocalOwner::elect_for_test(&host).unwrap();
        let lease = listener.claim_project(location).unwrap();
        (host, listener, lease)
    }

    fn use_project_alias(&self, path: &Path) {
        let mut registry = registry::read(&self.config).unwrap();
        registry
            .spaces
            .iter_mut()
            .find(|entry| entry.id == self.project_id)
            .unwrap()
            .path = path.to_string_lossy().into_owned();
        registry::write(&self.config, &registry).unwrap();
    }
}

fn boot(host: &RuntimeHost) -> LocalBootObservation {
    #[cfg(target_os = "macos")]
    return LocalBootObservation::from_macos_read(host.identity().machine.id, Uuid::new_v4())
        .unwrap();
    #[cfg(target_os = "linux")]
    return LocalBootObservation::from_linux_read(host.identity().machine.id, Uuid::new_v4())
        .unwrap();
}

fn accepted_at() -> DateTime<Utc> {
    "2026-12-05T12:00:00Z".parse().unwrap()
}
fn recovered_at() -> DateTime<Utc> {
    "2026-12-05T12:00:01Z".parse().unwrap()
}

async fn record_run(
    fixture: &Fixture,
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    scope: &RoutineBootScope,
    observation: LocalBootObservation,
    bound: bool,
) {
    let witness = if bound {
        prepare_with_observation(host, owner, lease, scope, observation).unwrap()
    } else {
        RoutineBootWitness::new(scope.clone(), observation).unwrap()
    };
    let (_, binding) = resolve_physical_source(host, owner, lease, scope).unwrap();
    if bound {
        let json = serde_json::to_value(&witness).unwrap();
        assert_eq!(
            json["physicalBinding"],
            serde_json::to_value(binding).unwrap()
        );
    }
    let (source, _) = resolve_physical_source(host, owner, lease, scope).unwrap();
    let runtime = ProjectRuntime::default();
    let store = runtime.routines();
    let pool = store
        .get_or_create(&source.index_key, &fixture.space)
        .await
        .unwrap();
    let admission = RoutineRunAdmission {
        project_id: scope.project_id.clone(),
        owner: scope.owner.clone(),
        executor: RoutineExecutionAgent::Agent {
            actor_id: "actor".into(),
            agent: Some("codex".into()),
        },
        trigger: RoutineExecutionTrigger::Manual,
        initiator: RoutineRunInitiator::Explicit {
            caller: host.identity().owner(),
        },
        runtime: scope.runtime,
        manual_request: None,
        boot_witness: Some(witness),
        execution_scope_id: None,
        property_owner_boot_witness: None,
    };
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
    assert!(matches!(
        admit_run(
            &pool,
            NewAdmittedRoutineRun {
                routine_run_id: &scope.routine_run_id,
                routine_id: &scope.routine_id,
                definition_fingerprint: "fixture",
                definition: &definition,
                admission: &admission,
                operation_key: None,
                launch_id: Some(&scope.launch_id),
                accepted_at: accepted_at(),
            }
        )
        .await
        .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    store.close_key(&source.index_key).await;
}

#[tokio::test]
async fn physical_recovery_requires_new_owner_and_exact_binding_then_accepts_registered_alias() {
    let (f, old_host, old, lease) = Fixture::new(true).await;
    let scope = f.scope(&old_host, "run");
    let before = boot(&old_host);
    record_run(&f, &old_host, &old, &lease, &scope, before, true).await;
    let changed = boot(&old_host);
    let try_recover = ProjectRuntime::default();
    assert!(matches!(
        recover_with_observation(
            &old_host,
            &old,
            &lease,
            &try_recover,
            &scope,
            changed,
            recovered_at()
        )
        .await,
        Err(RoutineBootRecoveryError::OldOwnerLive)
    ));
    let foreign = RuntimeHost::open(&f._root.path().join("foreign")).unwrap();
    assert!(prepare_with_observation(&foreign, &old, &lease, &scope, before).is_err());
    let other_folder = f._root.path().join("other");
    fs::create_dir(&other_folder).unwrap();
    let other_lease = old.claim_project(&other_folder).unwrap();
    assert!(prepare_with_observation(&old_host, &old, &other_lease, &scope, before).is_err());
    drop(other_lease);
    drop(lease);
    drop(old);

    let alias = f._root.path().join("alias");
    std::os::unix::fs::symlink(&f.project, &alias).unwrap();
    f.use_project_alias(&alias);
    let (host, listener, lease) = f.replacement(&alias).await;
    assert_eq!(host.identity().machine.id, scope.runtime.machine_id);
    assert!(!listener.instance_alive(scope.runtime.instance_id).unwrap());
    let runtime = ProjectRuntime::default();
    assert_eq!(
        recover_with_observation(
            &host,
            &listener,
            &lease,
            &runtime,
            &scope,
            before,
            recovered_at()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );

    let instance_file = f
        .config
        .join(".rt")
        .join(format!("i-{}", scope.runtime.instance_id.simple()));
    let parked = instance_file.with_extension("parked");
    fs::rename(&instance_file, &parked).unwrap();
    assert!(matches!(
        recover_with_observation(
            &host,
            &listener,
            &lease,
            &runtime,
            &scope,
            changed,
            recovered_at()
        )
        .await,
        Err(RoutineBootRecoveryError::Ownership(_))
    ));
    fs::rename(&parked, &instance_file).unwrap();

    let (source, _) = resolve_physical_source(&host, &listener, &lease, &scope).unwrap();
    let pool = runtime
        .routines()
        .reopen_current(&source.index_key, &source.space_path)
        .await
        .unwrap();
    let before_row = read_run_by_id(&pool, "run").await.unwrap().unwrap();
    assert!(before_row.terminal_status.is_none());
    assert_eq!(
        recover_with_observation(
            &host,
            &listener,
            &lease,
            &runtime,
            &scope,
            changed,
            recovered_at()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let settled = read_run_by_id(&pool, "run").await.unwrap().unwrap();
    assert_eq!(
        settled.terminal_status,
        Some(RoutineRunTerminalStatus::Interrupted)
    );
    assert_eq!(settled.reason_code, Some(RoutineRunReasonCode::OwnerLost));
    assert_eq!(settled.admission, before_row.admission);
    assert_eq!(
        recover_with_observation(
            &host,
            &listener,
            &lease,
            &runtime,
            &scope,
            changed,
            recovered_at()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    runtime.routines().close_key(&source.index_key).await;
}

#[tokio::test]
async fn physical_recovery_rejects_unbound_history_and_never_creates_missing_store() {
    let (f, old_host, old, lease) = Fixture::new(false).await;
    let scope = f.scope(&old_host, "legacy-unbound");
    let before = boot(&old_host);
    let changed = boot(&old_host);
    // With no database the recovery path must not create one.
    let missing_scope = f.scope(&old_host, "missing");
    drop(lease);
    drop(old);
    let (host, listener, lease) = f.replacement(&f.project).await;
    let runtime = ProjectRuntime::default();
    assert!(matches!(
        recover_with_observation(
            &host,
            &listener,
            &lease,
            &runtime,
            &missing_scope,
            changed,
            recovered_at()
        )
        .await,
        Err(RoutineBootRecoveryError::Store(_))
    ));
    assert!(!storage::database_path(&f.space).exists());
    drop(lease);
    drop(listener);

    // A separately admitted record with only the original logical boot
    // witness remains readable but cannot be retrospectively bound.
    let (host, listener, lease) = f.replacement(&f.project).await;
    let mut scope = scope;
    scope.runtime.instance_id = host.identity().instance_id;
    record_run(&f, &host, &listener, &lease, &scope, before, false).await;
    drop(lease);
    drop(listener);
    let (host, listener, lease) = f.replacement(&f.project).await;
    assert_eq!(
        recover_with_observation(
            &host,
            &listener,
            &lease,
            &runtime,
            &scope,
            changed,
            recovered_at()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    let (source, _) = resolve_physical_source(&host, &listener, &lease, &scope).unwrap();
    let pool = runtime
        .routines()
        .reopen_current(&source.index_key, &source.space_path)
        .await
        .unwrap();
    assert!(
        read_run_by_id(&pool, "legacy-unbound")
            .await
            .unwrap()
            .unwrap()
            .terminal_status
            .is_none()
    );
    runtime.routines().close_key(&source.index_key).await;
}

fn copy_store(from: &Path, to: &Path) {
    fs::create_dir_all(to.join(".svode")).unwrap();
    fs::copy(
        from.join(".svode/config.json"),
        to.join(".svode/config.json"),
    )
    .unwrap();
    fs::copy(storage::database_path(from), storage::database_path(to)).unwrap();
}

#[tokio::test]
async fn physical_recovery_refuses_copied_project_and_replaced_child_space() {
    for child in [false, true] {
        let (f, old_host, old, lease) = Fixture::new(child).await;
        let scope = f.scope(&old_host, "copied");
        let before = boot(&old_host);
        let changed = boot(&old_host);
        record_run(&f, &old_host, &old, &lease, &scope, before, true).await;
        drop(lease);
        drop(old);
        let location = if child {
            let original = f._root.path().join("original-child");
            fs::rename(&f.space, &original).unwrap();
            copy_store(&original, &f.space);
            f.project.clone()
        } else {
            let copy = f._root.path().join("copied-project");
            copy_store(&f.project, &copy);
            f.use_project_alias(&copy);
            copy
        };
        let (host, listener, lease) = f.replacement(&location).await;
        let runtime = ProjectRuntime::default();
        assert_eq!(
            recover_with_observation(
                &host,
                &listener,
                &lease,
                &runtime,
                &scope,
                changed,
                recovered_at()
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        let (source, _) = resolve_physical_source(&host, &listener, &lease, &scope).unwrap();
        let pool = runtime
            .routines()
            .reopen_current(&source.index_key, &source.space_path)
            .await
            .unwrap();
        assert!(
            read_run_by_id(&pool, "copied")
                .await
                .unwrap()
                .unwrap()
                .terminal_status
                .is_none()
        );
        runtime.routines().close_key(&source.index_key).await;
    }
}

#[tokio::test]
async fn physical_recovery_does_not_require_the_old_collection_to_still_exist() {
    let (f, old_host, old, lease) = Fixture::new(false).await;
    let mut scope = f.scope(&old_host, "removed-collection");
    scope.owner.kind = RoutineOwnerKind::Collection;
    scope.owner.owner_path = "tasks".into();
    let tasks = f.project.join("tasks");
    fs::create_dir(&tasks).unwrap();
    fs::write(tasks.join("schema.yaml"), "name: Tasks\n").unwrap();
    let before = boot(&old_host);
    let changed = boot(&old_host);
    record_run(&f, &old_host, &old, &lease, &scope, before, true).await;
    fs::rename(&tasks, f.project.join("moved-tasks")).unwrap();
    assert!(prepare_with_observation(&old_host, &old, &lease, &scope, before).is_err());
    drop(lease);
    drop(old);
    let (host, listener, lease) = f.replacement(&f.project).await;
    let runtime = ProjectRuntime::default();
    assert_eq!(
        recover_with_observation(
            &host,
            &listener,
            &lease,
            &runtime,
            &scope,
            changed,
            recovered_at()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let (source, _) = resolve_physical_source(&host, &listener, &lease, &scope).unwrap();
    let pool = runtime
        .routines()
        .reopen_current(&source.index_key, &source.space_path)
        .await
        .unwrap();
    let settled = read_run_by_id(&pool, "removed-collection")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.admission.unwrap().owner, scope.owner);
    assert_eq!(
        settled.terminal_status,
        Some(RoutineRunTerminalStatus::Interrupted)
    );
    runtime.routines().close_key(&source.index_key).await;
}

#[tokio::test]
async fn physical_preparation_rejects_replaced_project_claim_file() {
    let (f, host, owner, lease) = Fixture::new(false).await;
    let scope = f.scope(&host, "run");
    let before = boot(&host);
    assert!(prepare_with_observation(&host, &owner, &lease, &scope, before).is_ok());
    let [_, _, key, _] = owner
        .physical_project_keys(&host, &lease, &f.project, &f.space)
        .unwrap();
    let claim = f.config.join(".rt").join(key);
    let parked = claim.with_extension("parked");
    fs::rename(&claim, &parked).unwrap();
    fs::copy(&parked, &claim).unwrap();
    assert!(prepare_with_observation(&host, &owner, &lease, &scope, before).is_err());
    fs::rename(&parked, &claim).unwrap();
    assert!(prepare_with_observation(&host, &owner, &lease, &scope, before).is_ok());
}

#[tokio::test]
async fn physical_recovery_rejects_a_cached_pool_whose_database_path_was_replaced() {
    let (f, old_host, old, lease) = Fixture::new(true).await;
    let scope = f.scope(&old_host, "cached");
    let before = boot(&old_host);
    let changed = boot(&old_host);
    record_run(&f, &old_host, &old, &lease, &scope, before, true).await;
    drop(lease);
    drop(old);
    let (host, owner, lease) = f.replacement(&f.project).await;
    let runtime = ProjectRuntime::default();
    let (source, _) = resolve_physical_source(&host, &owner, &lease, &scope).unwrap();
    // An ordinary existing reader may already have attached the pool.
    let pool = runtime
        .routines()
        .reopen_current(&source.index_key, &source.space_path)
        .await
        .unwrap();
    let original = read_run_by_id(&pool, "cached").await.unwrap().unwrap();
    let database = storage::database_path(&source.space_path);
    let parked = database.with_extension("parked");
    fs::rename(&database, &parked).unwrap();
    fs::copy(&parked, &database).unwrap();
    // The physical Space and its lease did not change. The cached pool no
    // longer corresponds to the active database path, so recovery refuses.
    assert!(matches!(
        recover_with_observation(
            &host,
            &owner,
            &lease,
            &runtime,
            &scope,
            changed,
            recovered_at()
        )
        .await,
        Err(RoutineBootRecoveryError::Store(_))
    ));
    fs::rename(&parked, &database).unwrap();
    assert_eq!(
        read_run_by_id(&pool, "cached").await.unwrap().unwrap(),
        original
    );
    assert_eq!(
        recover_with_observation(
            &host,
            &owner,
            &lease,
            &runtime,
            &scope,
            changed,
            recovered_at()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert_eq!(
        read_run_by_id(&pool, "cached")
            .await
            .unwrap()
            .unwrap()
            .terminal_status,
        Some(RoutineRunTerminalStatus::Interrupted)
    );
    runtime.routines().close_key(&source.index_key).await;
}

#[tokio::test]
async fn physical_recovery_rejects_a_copied_installation_even_with_the_same_logical_machine() {
    let (f, old_host, old, lease) = Fixture::new(false).await;
    let scope = f.scope(&old_host, "copied-installation");
    let before = boot(&old_host);
    let changed = boot(&old_host);
    record_run(&f, &old_host, &old, &lease, &scope, before, true).await;
    drop(lease);
    drop(old);

    let registry = registry::read(&f.config).unwrap();
    let parked = f._root.path().join("former-config");
    fs::rename(&f.config, &parked).unwrap();
    fs::create_dir(&f.config).unwrap();
    fs::copy(
        parked.join("runtime-identity.json"),
        f.config.join("runtime-identity.json"),
    )
    .unwrap();
    registry::write(&f.config, &registry).unwrap();
    let (host, owner, lease) = f.replacement(&f.project).await;
    assert_eq!(host.identity().machine.id, scope.runtime.machine_id);
    // Even providing a copied unlocked instance record cannot bind the
    // previous run to this new installation/ownership namespace.
    let old_instance = format!("i-{}", scope.runtime.instance_id.simple());
    fs::copy(
        parked.join(".rt").join(&old_instance),
        f.config.join(".rt").join(&old_instance),
    )
    .unwrap();
    assert!(!owner.instance_alive(scope.runtime.instance_id).unwrap());
    let runtime = ProjectRuntime::default();
    assert_eq!(
        recover_with_observation(
            &host,
            &owner,
            &lease,
            &runtime,
            &scope,
            changed,
            recovered_at()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    let (source, _) = resolve_physical_source(&host, &owner, &lease, &scope).unwrap();
    let pool = runtime
        .routines()
        .reopen_current(&source.index_key, &source.space_path)
        .await
        .unwrap();
    assert!(
        read_run_by_id(&pool, "copied-installation")
            .await
            .unwrap()
            .unwrap()
            .terminal_status
            .is_none()
    );
    runtime.routines().close_key(&source.index_key).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn prepared_local_execution_commits_exact_scope_before_agent_exec_and_denies_replay() {
    assert_prepared_local_scope_origin(false).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn prepared_local_execution_origin_uses_launch_space_not_definition_owner() {
    assert_prepared_local_scope_origin(true).await;
}

async fn assert_prepared_local_scope_origin(different_definition_owner: bool) {
    use std::collections::BTreeMap;
    use svode_agents::{AgentRuntime, host::AgentSetupHost};

    let (f, host, owner, lease) = Fixture::new(true).await;
    let mut scope = f.scope(&host, "scope-run");
    if different_definition_owner {
        scope.owner.kind = RoutineOwnerKind::Project;
        scope.owner.space_id = "root".into();
    }
    let observation = boot(&host);
    let prepared = PreparedLocalRoutineExecution::prepare_with_boot(
        &host,
        &owner,
        &lease,
        scope.clone(),
        observation,
    )
    .unwrap();
    let (source, _) = resolve_physical_source(&host, &owner, &lease, &scope).unwrap();
    let runtime = open_prepared_runtime(&source, &lease).await;
    let lifecycle = lifecycle_for(&host);
    let work = accept_scope_work(&lifecycle, &host, &scope, &f.space);
    // Prepare the new database's exact identity before any reader or
    // admission is published. The same pool is verified throughout the
    // actual scope binding; no provision/close/reopen workaround.
    let pool = runtime
        .routines()
        .reopen_current_verified(&source.index_key, &source.space_path)
        .await
        .unwrap();
    let mut admission = RoutineRunAdmission {
        project_id: scope.project_id.clone(),
        owner: scope.owner.clone(),
        executor: RoutineExecutionAgent::Agent {
            actor_id: "actor".into(),
            agent: Some("scripted".into()),
        },
        trigger: RoutineExecutionTrigger::Manual,
        initiator: RoutineRunInitiator::Explicit {
            caller: host.identity().owner(),
        },
        runtime: scope.runtime,
        manual_request: None,
        boot_witness: None,
        execution_scope_id: None,
        property_owner_boot_witness: None,
    };
    prepared.bind_initial_admission(&mut admission).unwrap();
    let scope_id = admission.execution_scope_id.unwrap();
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
    assert!(matches!(
        admit_run(
            &pool,
            NewAdmittedRoutineRun {
                routine_run_id: &scope.routine_run_id,
                routine_id: &scope.routine_id,
                definition_fingerprint: "fixture",
                definition: &definition,
                admission: &admission,
                operation_key: None,
                launch_id: Some(&scope.launch_id),
                accepted_at: accepted_at(),
            }
        )
        .await
        .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    assert_eq!(
        svode_core::routines::operational::change_admitted_run(
            &pool,
            &scope.routine_run_id,
            scope.runtime,
            recovered_at(),
            svode_core::routines::operational::RoutineRunChange::FirstPrompt,
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition,
    );
    let agents = AgentSessionHost::new(
        AgentRuntime::default(),
        AgentSetupHost::new(&f.config, f.config.clone()),
        tokio::runtime::Handle::current(),
    );
    let marker = f.space.join("process-started");
    let launch = AcpLaunch {
        agent: "scripted".into(),
        program: PathBuf::from("/bin/sh"),
        // Independent actual DB reader in the executing process: if the
        // gate were released before the scope binding commit, startup fails.
        args: vec!["-c".into(), r#"
if [ -x /usr/bin/sqlite3 ]; then
  value=$(/usr/bin/sqlite3 -readonly "$SVODE_DB" "SELECT json_extract(execution_scope_json, '$.id') FROM routine_runs WHERE routine_run_id = 'scope-run'")
else
  value=$(/usr/bin/python3 -c 'import pathlib, sqlite3, sys; db = sqlite3.connect(pathlib.Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True); print(db.execute("SELECT json_extract(execution_scope_json, ?) FROM routine_runs WHERE routine_run_id = ?", ("$.id", "scope-run")).fetchone()[0])' "$SVODE_DB")
fi
[ "$value" = "$SVODE_EXPECTED_SCOPE" ] || exit 71
printf '%s' "$value" > "$SVODE_MARKER"
while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"scripted","version":"1"}}}\n' "$id";;
    *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"actual-scoped-session"}}\n' "$id";;
  esac
done
"#.into()],
        environment: None,
        env: BTreeMap::from([
            ("SVODE_DB".into(), storage::database_path(&source.space_path).to_string_lossy().into_owned()),
            ("SVODE_EXPECTED_SCOPE".into(), scope_id.to_string()),
            ("SVODE_MARKER".into(), marker.to_string_lossy().into_owned()),
        ]),
        cwd: f.space.clone(),
        acp_id_is_native: true,
        lists_catalog: false,
        read_only_open: false,
        reads_during_external_turn: false,
        writer_refusal: None,
        session_per_connection: false,
        keeps_loaded_sessions: false,
        draft_session: Default::default(),
    };
    let replay = PreparedLocalRoutineExecution::prepare_with_boot(
        &host,
        &owner,
        &lease,
        scope.clone(),
        observation,
    )
    .unwrap();
    assert!(
        replay
            .start_with_reader(
                &host,
                &owner,
                &lease,
                &runtime,
                &lifecycle,
                &work,
                &agents,
                launch.clone(),
                &LaunchValues::default(),
                || Ok(observation),
            )
            .await
            .is_err()
    );
    assert!(!marker.exists());
    assert!(
        read_run_by_id(&pool, "scope-run")
            .await
            .unwrap()
            .unwrap()
            .execution_scope
            .is_none()
    );

    let started = prepared
        .start_with_reader(
            &host,
            &owner,
            &lease,
            &runtime,
            &lifecycle,
            &work,
            &agents,
            launch.clone(),
            &LaunchValues::default(),
            || Ok(observation),
        )
        .await
        .unwrap();
    let session = started.session();
    let connection = started.connection();
    let witness = connection.execution_scope().unwrap();
    assert_eq!(witness.observation().id, scope_id);
    assert_eq!(fs::read_to_string(&marker).unwrap(), scope_id.to_string());
    assert_eq!(session.session_id, "actual-scoped-session");
    let origin = svode_core::runtime::session_origin::SessionOriginStore::new(
        &f.config,
        host.identity().machine.id,
        host.embedded_connection().identity().participant_id,
    )
    .lookup(&session.origin_storage_key())
    .unwrap()
    .unwrap();
    assert_eq!(origin.project_id, f.project_id);
    assert_eq!(origin.space_id.as_deref(), Some("space"));
    if different_definition_owner {
        assert_eq!(scope.owner.space_id, "root");
    }
    let bound = read_run_by_id(&pool, "scope-run").await.unwrap().unwrap();
    assert_eq!(bound.execution_scope.as_ref(), Some(witness.observation()));
    assert_eq!(bound.admission.as_ref(), Some(&admission));
    assert_eq!(
        bind_admitted_execution_scope(
            &pool,
            &scope,
            admission.boot_witness.as_ref().unwrap(),
            &witness
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    agents
        .runtime()
        .close_connection(connection.connection())
        .await
        .unwrap();
    assert!(witness.confirmed_cessation().is_some());
    assert_eq!(
        svode_core::routines::operational::change_admitted_run(
            &pool,
            &scope.routine_run_id,
            scope.runtime,
            recovered_at(),
            svode_core::routines::operational::RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Interrupted,
                reason: Some(RoutineRunReasonCode::ConnectionLost),
                detail: None,
                refusal: None,
            },
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition,
    );

    assert!(
        read_run_by_id(&pool, "scope-run")
            .await
            .unwrap()
            .unwrap()
            .terminal_status
            .is_none()
    );

    // A closed group does not by itself supply a terminal receipt.
    // The persisted witness and unresolved row survive store reopen.
    runtime.routines().close_key(&source.index_key).await;
    let reopened = runtime
        .routines()
        .reopen_current_verified(&source.index_key, &source.space_path)
        .await
        .unwrap();
    assert_eq!(
        read_run_by_id(&reopened, "scope-run")
            .await
            .unwrap()
            .unwrap(),
        bound
    );
}

// These fixtures use the actual native prepared gate, actual common host
// lease and verified SQLite owner, and a scripted ACP peer. Only the later
// changed-boot observation is synthetic; no reboot or provider is invoked.
#[cfg(any(target_os = "macos", target_os = "linux"))]
struct ScopedReceiptFixture {
    f: Fixture,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    lease: ProjectLease,
    runtime: ProjectRuntime,
    lifecycle: Lifecycle,
    work: Option<WorkLease>,
    agents: AgentSessionHost,
    execution: StartedLocalRoutineExecution,
    scope: RoutineBootScope,
    #[cfg(target_os = "macos")]
    original_boot: LocalBootObservation,
    admission: RoutineRunAdmission,
    definition: RoutineDefinition,
    pool: SqlitePool,
    trace: PathBuf,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ScopedReceiptFixture {
    async fn new() -> Self {
        Self::start_fixture(false).await.unwrap()
    }

    async fn start_fixture(retire_alias_first: bool) -> Option<Self> {
        Self::start_fixture_inner(retire_alias_first, None)
            .await
            .map(|(fixture, _)| fixture)
    }

    // Only the native peer tests replace the scripted wire fixture. The
    // original actual scope, admitted row, store, Work and ACP ownership
    // all follow the same production path as the receipt tests above.
    async fn start_fixture_inner(
        retire_alias_first: bool,
        native_peers: Option<bool>,
    ) -> Option<(Self, Option<crate::local::AgentListener>)> {
        use std::collections::BTreeMap;
        use svode_agents::host::AgentSetupHost;
        let (f, host, owner, lease) = Fixture::new(true).await;
        let scope = f.scope(&host, "receipt-run");
        #[cfg(target_os = "macos")]
        let original_boot = observe_local_boot_session(&host).unwrap();
        let prepared =
            PreparedLocalRoutineExecution::prepare(&host, &owner, &lease, scope.clone()).unwrap();
        let (source, _) = resolve_physical_source(&host, &owner, &lease, &scope).unwrap();
        let runtime = open_prepared_runtime(&source, &lease).await;
        let lifecycle = lifecycle_for(&host);
        let work = accept_scope_work(&lifecycle, &host, &scope, &f.space);
        let pool = runtime
            .routines()
            .reopen_current_verified(&source.index_key, &source.space_path)
            .await
            .unwrap();
        let mut admission = RoutineRunAdmission {
            project_id: scope.project_id.clone(),
            owner: scope.owner.clone(),
            executor: RoutineExecutionAgent::Agent {
                actor_id: "actor".into(),
                agent: Some("scripted".into()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: host.identity().owner(),
            },
            runtime: scope.runtime,
            manual_request: None,
            boot_witness: None,
            execution_scope_id: None,
            property_owner_boot_witness: None,
        };
        prepared.bind_initial_admission(&mut admission).unwrap();
        let definition = RoutineDefinition {
            name: Some("Receipt fixture".into()),
            description: None,
            enabled: Some(true),
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "actor".into(),
            },
            body: "Fixture".into(),
        };
        assert!(matches!(
            admit_run(
                &pool,
                NewAdmittedRoutineRun {
                    routine_run_id: &scope.routine_run_id,
                    routine_id: &scope.routine_id,
                    definition_fingerprint: "fixture",
                    definition: &definition,
                    admission: &admission,
                    operation_key: None,
                    launch_id: Some(&scope.launch_id),
                    accepted_at: accepted_at(),
                }
            )
            .await
            .unwrap(),
            RoutineRunAdmitResult::Admitted(_)
        ));

        let agents = AgentSessionHost::new(
            AgentRuntime::default(),
            AgentSetupHost::new(&f.config, f.config.clone()),
            tokio::runtime::Handle::current(),
        );
        let trace = f.space.join("receipt-prompts");
        let exec_marker = f.space.join("receipt-process-started");
        let mut launch = AcpLaunch {
            agent: "scripted".into(),
            program: PathBuf::from("/bin/sh"),
            // An independent native SQLite reader in the actual peer
            // verifies linkage before the first prompt reaches it. The
            // first-prompt marker must still be absent at this point.
            args: vec!["-c".into(), r#"
printf started > "$SVODE_EXEC_MARKER"
while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"scripted","version":"1"}}}\n' "$id";;
    *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"actual-receipt-session"}}\n' "$id";;
    *'"method":"session/prompt"'*)
      if [ -x /usr/bin/sqlite3 ]; then
        value=$(/usr/bin/sqlite3 -readonly "$SVODE_DB" "SELECT source_session_id || '|' || agent_session_id || '|' || (first_prompt_at IS NULL) FROM routine_runs WHERE routine_run_id = 'receipt-run'")
      else
        value=$(/usr/bin/python3 -c 'import pathlib, sqlite3, sys; db = sqlite3.connect(pathlib.Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True); row = db.execute("SELECT source_session_id, agent_session_id, first_prompt_at IS NULL FROM routine_runs WHERE routine_run_id = ?", ("receipt-run",)).fetchone(); print("|".join(str(value) for value in row))' "$SVODE_DB")
      fi
      [ "$value" = 'actual-receipt-session|scripted:actual-receipt-session|1' ] || exit 72
      printf '%s\n' "$value" >> "$SVODE_TRACE"
      case "$line" in
        *'"text":"max-tokens"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"max_tokens"}}\n' "$id";;
        *'"text":"max-turns"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"max_turn_requests"}}\n' "$id";;
        *'"text":"refusal"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"refusal"}}\n' "$id";;
        *'"text":"error"'*) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"fixture error"}}\n' "$id";;
        *'"text":"cancelled"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$id";;
        *'"text":"loss"'*) exit 0;;
        *) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
      esac;;
  esac
done
"#.into()],
            environment: None,
            env: BTreeMap::from([
                ("SVODE_DB".into(), storage::database_path(&f.space).to_string_lossy().into_owned()),
                ("SVODE_TRACE".into(), trace.to_string_lossy().into_owned()),
                ("SVODE_EXEC_MARKER".into(), exec_marker.to_string_lossy().into_owned()),
            ]),
            cwd: f.space.clone(),
            acp_id_is_native: true,
            lists_catalog: false,
            read_only_open: false,
            reads_during_external_turn: false,
            writer_refusal: None,
            session_per_connection: false,
            keeps_loaded_sessions: false,
            draft_session: Default::default(),
        };
        let listener = if let Some(change_root) = native_peers {
            let temp = f._root.path();
            let source =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/exclusive_first_host.c");
            let program = temp.join("peer");
            let replacement = temp.join("replacement");
            #[cfg(target_os = "macos")]
            let compiler = "/usr/bin/clang";
            #[cfg(target_os = "linux")]
            let compiler = "/usr/bin/cc";
            for (executable, define) in
                [(&program, None), (&replacement, Some("-DROOT_REPLACEMENT"))]
            {
                let mut command = std::process::Command::new(compiler);
                command.arg("-O2");
                if let Some(define) = define {
                    command.arg(define);
                }
                assert!(
                    command
                        .arg(&source)
                        .arg("-o")
                        .arg(executable)
                        .status()
                        .unwrap()
                        .success()
                );
                #[cfg(target_os = "macos")]
                assert!(
                    std::process::Command::new("/usr/bin/codesign")
                        .args([
                            "--force",
                            "--sign",
                            "-",
                            "--timestamp=none",
                            "--identifier",
                            "app.svode.qa.scoped-peer"
                        ])
                        .arg(executable)
                        .status()
                        .unwrap()
                        .success()
                );
            }
            let change = temp.join("change-root");
            if change_root {
                fs::write(&change, b"change").unwrap();
            }
            let listener =
                crate::local::AgentListener::bind_prepared(host.clone(), &owner, &lifecycle)
                    .await
                    .unwrap();
            launch.program = program;
            launch.args = [trace.clone(), temp.join("reply"), change, replacement]
                .into_iter()
                .map(|path| path.to_str().unwrap().to_owned())
                .collect();
            launch.env.insert(
                "SVODE_FIXTURE_AGENT_SOCKET".into(),
                f.config.join(".rt/as").to_str().unwrap().to_owned(),
            );
            launch.env.insert(
                "SVODE_FIXTURE_PEER_END".into(),
                temp.join("peer-end").to_str().unwrap().to_owned(),
            );
            Some(listener)
        } else {
            None
        };
        let former = lifecycle.status();
        let retirement = if retire_alias_first {
            let alias = f._root.path().join("retiring-alias");
            std::os::unix::fs::symlink(&f.project, &alias).unwrap();
            let alias_id = registry::register(&f.config, &alias).unwrap();
            Some(
                lifecycle
                    .begin_project_retirement(host.local_project_address(alias_id), &alias)
                    .unwrap(),
            )
        } else {
            None
        };
        let started = prepared
            .start(
                &host,
                &owner,
                &lease,
                &runtime,
                &lifecycle,
                &work,
                &agents,
                launch,
                &LaunchValues::default(),
            )
            .await;
        if retire_alias_first {
            assert!(started.is_err());
            assert!(!exec_marker.exists());
            let row = read_run_by_id(&pool, "receipt-run").await.unwrap().unwrap();
            assert!(row.execution_scope.is_none());
            assert!(row.source_session_id.is_none());
            assert!(row.terminal_status.is_none());
            assert!(row.scope_cessation_at.is_none());
            drop(retirement);
            drop(work);
            assert!(!lifecycle.has_pending_work());
            return None;
        }
        let execution = started.unwrap();
        if native_peers.is_some() {
            assert!(fs::read_to_string(&trace).unwrap().contains("initialize\n"));
        } else {
            assert!(exec_marker.exists());
            assert_eq!(execution.session().session_id, "actual-receipt-session");
        }
        assert_eq!(lifecycle.status().work, former.work);
        assert_ne!(lifecycle.status().confirmation, former.confirmation);
        #[cfg(target_os = "linux")]
        assert!(matches!(
            &execution
                .connection()
                .execution_scope()
                .unwrap()
                .observation()
                .kind,
            svode_core::process::execution_scope::ExecutionScopeKind::LinuxSystemd(_)
        ));
        Some((
            Self {
                f,
                host,
                owner,
                lease,
                runtime,
                lifecycle,
                work: Some(work),
                agents,
                execution,
                scope,
                #[cfg(target_os = "macos")]
                original_boot,
                admission,
                definition,
                pool,
                trace,
            },
            listener,
        ))
    }

    async fn record(&self) -> RoutineRunRecord {
        read_run_by_id(&self.pool, "receipt-run")
            .await
            .unwrap()
            .unwrap()
    }

    async fn accept(&mut self, text: &str) -> String {
        self.execution
            .accept_prompt(
                &self.host,
                &self.owner,
                &self.lease,
                &self.runtime,
                &[PromptPart::text(text)],
                None,
                None,
            )
            .await
            .unwrap()
    }

    async fn observe(&mut self) -> Option<RoutineRunChangeResult> {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.execution
                .observe_terminal(&self.host, &self.owner, &self.lease, &self.runtime),
        )
        .await
        .unwrap()
        .unwrap()
    }

    async fn next_admit(&self) -> RoutineRunAdmitResult {
        let mut next = self.admission.clone();
        next.boot_witness = None;
        next.execution_scope_id = None;
        admit_run(
            &self.pool,
            NewAdmittedRoutineRun {
                routine_run_id: "next",
                routine_id: &self.scope.routine_id,
                definition_fingerprint: "fixture",
                definition: &self.definition,
                admission: &next,
                operation_key: None,
                launch_id: Some("next"),
                accepted_at: Utc::now(),
            },
        )
        .await
        .unwrap()
    }

    async fn close_connection(&self) {
        self.agents
            .runtime()
            .close_connection(self.execution.connection().connection())
            .await
            .unwrap();
    }

    async fn matches_peer(
        &self,
        peer: &crate::local::AcceptedAgent,
        producer: &RoutinePromptProducer,
    ) -> bool {
        peer.matches_current_routine_peer(
            producer,
            &self.lifecycle,
            &self.owner,
            &self.lease,
            &self.execution,
            &self.runtime,
        )
        .await
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn assert_retained_stop_refusal(
    lifecycle: &Lifecycle,
    host: &RuntimeHost,
    f: &Fixture,
    expected: &[crate::lifecycle::ActiveWork],
) {
    use crate::{
        RuntimeError,
        channel::ResolvedAddress,
        lifecycle::{STOP_OPERATION, StopOutcome},
        registry::Invocation,
    };
    let status = lifecycle.status();
    assert_eq!(status.work, expected);
    assert!(!status.stopping);
    let operation = lifecycle.bind_channel();
    let first = (operation.dispatch)(
        STOP_OPERATION,
        Invocation::Channel {
            context: None,
            params: Default::default(),
            address: ResolvedAddress::Host,
        },
    )
    .await
    .unwrap();
    assert!(first.stop.is_none());
    assert_eq!(
        serde_json::from_str::<StopOutcome>(&first.encoded).unwrap(),
        StopOutcome::NeedsConfirmation {
            status: status.clone()
        }
    );
    let confirmed = (operation.dispatch)(
        STOP_OPERATION,
        Invocation::Channel {
            context: None,
            params: serde_json::json!({"confirmation": status.confirmation})
                .as_object()
                .unwrap()
                .clone(),
            address: ResolvedAddress::Host,
        },
    )
    .await;
    assert!(
        matches!(confirmed, Err(RuntimeError::Operation { code, .. }) if code == "routine_execution_fenced")
    );
    assert!(!lifecycle.stop_for_update(Some(&status.confirmation)));
    assert!(!lifecycle.stop_if_idle());
    assert!(lifecycle.has_pending_work());
    assert!(
        matches!(lifecycle.begin_project_retirement(host.local_project_address(f.project_id.clone()), &f.project), Err(crate::error::AppError::ProjectLiveWork { work }) if work == expected)
    );
    // A second registration identifier/alias cannot retire the exact
    // same physical project under the retained Work's original claim.
    let alias = f._root.path().join("protected-alias");
    if !alias.exists() {
        std::os::unix::fs::symlink(&f.project, &alias).unwrap();
    }
    let alias_id = registry::register(&f.config, &alias).unwrap();
    assert_ne!(alias_id, f.project_id);
    assert!(
        matches!(lifecycle.begin_project_retirement(host.local_project_address(alias_id.clone()), &alias), Err(crate::error::AppError::ProjectLiveWork { work }) if work == expected)
    );
    registry::remove(&f.config, &alias_id).unwrap();
    assert!(!lifecycle.status().stopping);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(30),
            lifecycle.until_shutdown()
        )
        .await
        .is_err()
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn scoped_retained_work_rejects_existing_physical_retirement_before_process() {
    assert!(ScopedReceiptFixture::start_fixture(true).await.is_none());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn scoped_retained_work_survives_terminal_eof_consumer_drop_and_unknown_release() {
    for (message, terminal) in [
        ("complete", Some(RoutineRunTerminalStatus::Done)),
        ("loss", None),
    ] {
        let mut x = ScopedReceiptFixture::new().await;
        let work = x.lifecycle.status().work;
        assert_eq!(work.len(), 1);
        let exact = x
            .host
            .observe_accepted_agent_work(&x.lifecycle, &x.owner, x.work.as_ref().unwrap(), &x.lease)
            .unwrap();
        assert_eq!(work[0].id, exact.work_id());
        assert_retained_stop_refusal(&x.lifecycle, &x.host, &x.f, &work).await;
        let scope_id = x.admission.execution_scope_id.unwrap();
        assert!(x.execution.protected.matches(&x.lease, &x.scope, scope_id));
        x.accept(message).await;
        // Producer activity ends with the actual task/hold, not only when
        // a settlement consumer decides to read its terminal receipt.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while x
                .host
                .validate_accepted_agent_work(&x.lifecycle, &x.owner, &x.lease, &exact)
                .is_ok()
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let observed = x.observe().await;
        assert_eq!(observed, terminal.map(|_| RoutineRunChangeResult::Applied));
        let row = x.record().await;
        assert_eq!(row.terminal_status, terminal);
        assert!(row.has_unreleased_execution_scope());
        assert!(
            x.host
                .validate_accepted_agent_work(&x.lifecycle, &x.owner, &x.lease, &exact)
                .is_err()
        );
        assert_retained_stop_refusal(&x.lifecycle, &x.host, &x.f, &work).await;
        sqlx::query("UPDATE routine_runs SET definition_fingerprint='different-row' WHERE routine_run_id='receipt-run'").execute(&x.pool).await.unwrap();
        assert!(
            x.execution
                .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
                .await
                .is_err()
        );
        sqlx::query(
            "UPDATE routine_runs SET definition_fingerprint=? WHERE routine_run_id='receipt-run'",
        )
        .bind(&row.definition_fingerprint)
        .execute(&x.pool)
        .await
        .unwrap();
        assert_eq!(
            x.execution
                .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
                .await
                .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        assert_eq!(x.record().await, row);
        if let Some(ended) = row.terminal_observed_at.as_deref() {
            // A durable marker alone is not a native positive proof for
            // this live generation. This deliberately inconsistent fixture
            // must still retain the Work (not a successful release).
            sqlx::query(
                "UPDATE routine_runs SET scope_cessation_at=? WHERE routine_run_id='receipt-run'",
            )
            .bind(ended)
            .execute(&x.pool)
            .await
            .unwrap();
            assert_eq!(
                x.execution
                    .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
                    .await
                    .unwrap(),
                RoutineRunChangeResult::InvalidTransition
            );
            sqlx::query("UPDATE routine_runs SET scope_cessation_at=NULL WHERE routine_run_id='receipt-run'").execute(&x.pool).await.unwrap();
            assert_eq!(x.record().await, row);
        }
        let other = x.f._root.path().join("other-protected");
        fs::create_dir(&other).unwrap();
        let other_lease = x.owner.claim_project(&other).unwrap();
        assert!(
            !x.execution
                .protected
                .matches(&other_lease, &x.scope, scope_id)
        );
        assert!(
            !x.execution
                .protected
                .matches(&x.lease, &x.scope, Uuid::new_v4())
        );
        assert!(!x.execution.protected.matches(
            &x.lease,
            &RoutineBootScope {
                routine_run_id: "different".into(),
                ..x.scope.clone()
            },
            scope_id
        ));
        assert!(
            x.execution
                .release_after_process_cessation(&x.host, &x.owner, &other_lease, &x.runtime)
                .await
                .is_err()
        );
        x.close_connection().await;
        // Deliberately omit the live-owner release to test retained
        // protection when the settlement consumer disappears.
        let original = x.lease.observe_generation();
        let ScopedReceiptFixture {
            f,
            host,
            owner,
            lease,
            runtime,
            lifecycle,
            work: consumer,
            execution,
            agents,
            ..
        } = x;
        drop(consumer);
        drop(execution);
        drop(agents);
        drop(runtime);
        drop(lease);
        // The same physical claim survives even when the runtime composer and
        // every consumer/settlement handle have released their own clones.
        let retained = owner.claim_project(&f.project).unwrap();
        assert!(retained.matches_generation(&original));
        drop(retained);
        assert_retained_stop_refusal(&lifecycle, &host, &f, &work).await;
        let contender = LocalOwner::embedded(&RuntimeHost::open(&f.config).unwrap()).unwrap();
        assert!(contender.claim_project(&f.project).is_err());
        // End the isolated owner fixture, not a positive process release.
        // The weak token cannot create an Arc cycle that outlives Lifecycle.
        drop(lifecycle);
        let fresh = owner.claim_project(&f.project).unwrap();
        assert!(!fresh.matches_generation(&original));
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn scoped_receipt_records_normal_protocol_mapping_then_releases_verified_scope() {
    let cases = [
        (
            "complete",
            RoutineRunTerminalStatus::Done,
            None,
            "ACP turn ended: end_turn",
        ),
        (
            "max-tokens",
            RoutineRunTerminalStatus::Done,
            None,
            "ACP turn ended: max_tokens",
        ),
        (
            "max-turns",
            RoutineRunTerminalStatus::Done,
            None,
            "ACP turn ended: max_turn_requests",
        ),
        (
            "refusal",
            RoutineRunTerminalStatus::Done,
            None,
            "ACP turn ended: refusal",
        ),
        (
            "error",
            RoutineRunTerminalStatus::Failed,
            Some(RoutineRunReasonCode::AgentError),
            "ACP turn ended: error",
        ),
        (
            "cancelled",
            RoutineRunTerminalStatus::Stopped,
            Some(RoutineRunReasonCode::Cancelled),
            "ACP turn ended: cancelled",
        ),
    ];
    // The native Linux acceptance exercises one representative exact
    // normal outcome and controlled scope cessation, without repeating
    // the established macOS protocol mapping matrix.
    let count = if cfg!(target_os = "linux") {
        1
    } else {
        cases.len()
    };
    for (text, status, reason, detail) in cases.into_iter().take(count) {
        let mut x = ScopedReceiptFixture::new().await;
        assert!(x.record().await.source_session_id.is_none());
        assert!(!x.trace.exists());
        let other_runtime = ProjectRuntime::default();
        assert!(matches!(
            x.execution
                .accept_prompt(
                    &x.host,
                    &x.owner,
                    &x.lease,
                    &other_runtime,
                    &[PromptPart::text("wrong")],
                    None,
                    None
                )
                .await,
            Err(RoutineBootRecoveryError::WrongScope)
        ));
        // Same actual physical owner, but the wrong held project lease.
        let other = x.f._root.path().join("other");
        fs::create_dir(&other).unwrap();
        let wrong_lease = x.owner.claim_project(&other).unwrap();
        assert!(
            x.execution
                .accept_prompt(
                    &x.host,
                    &x.owner,
                    &wrong_lease,
                    &x.runtime,
                    &[PromptPart::text("wrong")],
                    None,
                    None
                )
                .await
                .is_err()
        );
        assert!(x.record().await.source_session_id.is_none());
        assert!(!x.trace.exists());

        let turn = x.accept(text).await;
        assert!(!turn.is_empty());
        assert!(x.lifecycle.accepted_routine_prompts().is_empty());
        // A wrong store cannot consume/settle even an actual pending receipt.
        assert!(matches!(
            x.execution
                .observe_terminal(&x.host, &x.owner, &x.lease, &other_runtime)
                .await,
            Err(RoutineBootRecoveryError::WrongScope)
        ));
        assert!(x.record().await.first_prompt_at.is_none());
        assert_eq!(x.observe().await, Some(RoutineRunChangeResult::Applied));
        let terminal = x.record().await;
        assert_eq!(terminal.terminal_status, Some(status), "{text}");
        assert_eq!(terminal.reason_code, reason);
        assert_eq!(terminal.terminal_reason.as_deref(), Some(detail));
        assert_eq!(
            terminal.source_session_id.as_deref(),
            Some("actual-receipt-session")
        );
        assert_eq!(terminal.agent_session_id, "scripted:actual-receipt-session");
        assert_eq!(terminal.first_prompt_at, terminal.terminal_observed_at);
        assert!(terminal.first_prompt_at.is_some());
        assert!(terminal.has_unreleased_execution_scope());
        assert_eq!(
            fs::read_to_string(&x.trace).unwrap(),
            "actual-receipt-session|scripted:actual-receipt-session|1\n"
        );
        assert_eq!(
            x.next_admit().await,
            RoutineRunAdmitResult::Fenced(terminal.clone())
        );
        assert!(matches!(
            x.execution
                .accept_prompt(
                    &x.host,
                    &x.owner,
                    &x.lease,
                    &x.runtime,
                    &[PromptPart::text("repeat")],
                    None,
                    None
                )
                .await,
            Err(RoutineBootRecoveryError::TurnUnavailable)
        ));
        assert!(matches!(
            x.execution
                .observe_terminal(&x.host, &x.owner, &x.lease, &x.runtime)
                .await,
            Err(RoutineBootRecoveryError::TurnUnavailable)
        ));
        assert_eq!(
            x.execution
                .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
                .await
                .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        assert_eq!(x.record().await, terminal);
        x.close_connection().await;
        assert_eq!(
            x.execution
                .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
                .await
                .unwrap(),
            RoutineRunChangeResult::Applied
        );
        let released = x.record().await;
        assert!(released.scope_cessation_at.is_some());
        assert_eq!(released.terminal_status, terminal.terminal_status);
        assert!(x.lifecycle.status().work.is_empty());
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
struct ScopedProducerGate {
    lifecycle: Lifecycle,
    entered: Arc<tokio::sync::Semaphore>,
    release: Arc<tokio::sync::Semaphore>,
    callback_seen: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn accept_scoped_native_peer(
    listener: &mut crate::local::AgentListener,
) -> crate::local::AcceptedAgent {
    tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
        .await
        .expect("native scoped fixture connected")
        .unwrap()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[ignore = "requires native Unix compiler, own-account process observation and native Routine scope"]
async fn actual_native_routine_peer_frozen_accept_and_original_row_work_fence() {
    // Known exact root with a retained native peer at terminal, a peer
    // ending before the root/turn, and a changed root with missing sample.
    for (change_root, peer_loss) in [(false, false), (false, true), (true, false)] {
        let (mut x, listener) = ScopedReceiptFixture::start_fixture_inner(false, Some(change_root))
            .await
            .unwrap();
        let mut listener = listener.unwrap();
        let work = x.lifecycle.status().work;
        let generation = x.lease.observe_generation();
        let instance = x.host.identity().instance_id;
        let early = accept_scoped_native_peer(&mut listener).await;
        assert!(early.routine_publications().unwrap().is_empty());
        assert!(early.ordinary_publications().unwrap().is_empty());
        assert!(early.terminal_publications().unwrap().is_empty());
        let mut producer = None;
        let turn = x
            .execution
            .accept_prompt_observed(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &[PromptPart::text("hold")],
                None,
                None,
                |observed| {
                    producer = Some(observed);
                    Ok(())
                },
            )
            .await
            .unwrap();
        let producer = producer.unwrap();
        assert_eq!(producer.turn_id(), turn);
        assert_eq!(producer.work_id(), work[0].id);
        assert_eq!(producer.scope(), &x.scope);
        assert_eq!(Some(producer.scope_id()), x.admission.execution_scope_id);
        let late = accept_scoped_native_peer(&mut listener).await;
        assert!(early.native_peer(instance).is_some());
        assert!(early.native_peer(instance) == late.native_peer(instance));
        let cut = late.routine_publications().unwrap();
        assert_eq!(cut.len(), 1);
        assert!(cut[0].same_publication(&producer));
        assert!(late.ordinary_publications().unwrap().is_empty());
        assert!(late.terminal_publications().unwrap().is_empty());
        assert!(early.routine_publications().unwrap().is_empty());
        assert!(!x.matches_peer(&early, &producer).await);
        assert_eq!(producer.native_root().is_none(), change_root);
        assert_eq!(x.matches_peer(&late, &cut[0]).await, !change_root);
        // The raw original individual validator still works, but this
        // lower-level fixture never published actual current dispatch
        // custody. A native match alone must not supply an owned candidate.
        assert!(
            !late
                .matches_current_owned_routine_peer(&cut[0], &x.lifecycle, &x.owner, &x.runtime)
                .await
        );
        producer
            .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .unwrap();
        assert_eq!(x.lifecycle.status().work, work);

        // The actual original receiver is now in its own waiter. Poll
        // it before answering the still-held provider prompt; independent
        // native validation must succeed with that exact wait pending.
        let wait = x
            .execution
            .begin_terminal_wait(&x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .unwrap();
        let mut wait = Box::pin(wait.observe());
        tokio::select! {
            _ = &mut wait => panic!("receipt became ready before provider reply"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        assert!(matches!(
            x.execution
                .begin_terminal_wait(&x.host, &x.owner, &x.lease, &x.runtime)
                .await,
            Err(RoutineBootRecoveryError::TurnUnavailable)
        ));
        assert_eq!(x.matches_peer(&late, &cut[0]).await, !change_root);
        producer
            .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .unwrap();
        assert_eq!(x.lifecycle.status().work, work);

        // A real same-account external native stream may observe the
        // candidate, but it is not descended from this scoped root.
        let _foreign_stream = tokio::net::UnixStream::connect(x.f.config.join(".rt/as"))
            .await
            .unwrap();
        let foreign = accept_scoped_native_peer(&mut listener).await;
        assert_eq!(foreign.routine_publications().unwrap().len(), 1);
        assert!(foreign.native_peer(instance).is_some());
        assert!(!x.matches_peer(&foreign, &producer).await);

        let other_lifecycle = lifecycle_for(&x.host);
        assert!(
            !late
                .matches_current_routine_peer(
                    &producer,
                    &other_lifecycle,
                    &x.owner,
                    &x.lease,
                    &x.execution,
                    &x.runtime
                )
                .await
        );
        let other = x.f._root.path().join("foreign-claim");
        fs::create_dir(&other).unwrap();
        let other_claim = x.owner.claim_project(&other).unwrap();
        assert!(
            !late
                .matches_current_routine_peer(
                    &producer,
                    &x.lifecycle,
                    &x.owner,
                    &other_claim,
                    &x.execution,
                    &x.runtime
                )
                .await
        );
        assert!(
            !late
                .matches_current_routine_peer(
                    &producer,
                    &x.lifecycle,
                    &x.owner,
                    &x.lease,
                    &x.execution,
                    &ProjectRuntime::default()
                )
                .await
        );
        let before = x.record().await;
        assert!(before.first_prompt_at.is_none());
        assert!(before.terminal_status.is_none());
        if !change_root {
            // Neither matching peer ancestry nor frozen Work identity
            // permits a result for a changed physical source or row.
            sqlx::query("UPDATE routine_runs SET definition_fingerprint='foreign' WHERE routine_run_id='receipt-run'")
                .execute(&x.pool).await.unwrap();
            assert!(!x.matches_peer(&late, &producer).await);
            sqlx::query("UPDATE routine_runs SET definition_fingerprint=? WHERE routine_run_id='receipt-run'")
                .bind(&before.definition_fingerprint).execute(&x.pool).await.unwrap();
            assert!(x.matches_peer(&late, &producer).await);
            let config = x.f.project.join(".svode/config.json");
            let original = fs::read(&config).unwrap();
            write_config(&x.f.project, r#"{"name":"Project","spaces":[]}"#);
            assert!(!x.matches_peer(&late, &producer).await);
            fs::write(config, original).unwrap();
            assert!(x.matches_peer(&late, &producer).await);
        }

        if peer_loss {
            fs::write(x.f._root.path().join("peer-end"), b"end child").unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while late.native_peer(instance).is_some() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(!x.matches_peer(&late, &producer).await);
            // Peer loss alone does not settle the original ACP turn or
            // release any of its Work or scope protection.
            producer
                .validate_native_root(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
                .await
                .unwrap();
        }
        assert!(x.lease.matches_generation(&generation));
        assert_eq!(x.record().await, before);
        assert_eq!(x.lifecycle.status().work, work);
        fs::write(x.f._root.path().join("reply.1"), b"end turn").unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while x.agents.runtime().is_current_session_turn(&producer.turn) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if !peer_loss {
            assert!(
                late.native_peer(instance).is_some(),
                "the peer still exists after terminal"
            );
        }
        assert!(x.record().await.terminal_status.is_none());
        assert!(!x.matches_peer(&late, &producer).await);
        assert_eq!(x.lifecycle.status().work, work);
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), wait)
            .await
            .unwrap();
        assert_eq!(
            x.execution
                .complete_terminal_wait(&x.host, &x.owner, &x.lease, &x.runtime, receipt)
                .await
                .unwrap(),
            Some(RoutineRunChangeResult::Applied)
        );
        assert!(matches!(
            x.execution
                .observe_terminal(&x.host, &x.owner, &x.lease, &x.runtime)
                .await,
            Err(RoutineBootRecoveryError::TurnUnavailable)
        ));
        let terminal = x.record().await;
        assert_eq!(
            terminal.terminal_status,
            Some(RoutineRunTerminalStatus::Done)
        );
        assert!(terminal.has_unreleased_execution_scope());
        assert!(x.lifecycle.accepted_routine_prompts().is_empty());
        assert_eq!(late.routine_publications().unwrap().len(), 1);
        assert!(!x.matches_peer(&late, &producer).await);
        let _later_stream = tokio::net::UnixStream::connect(x.f.config.join(".rt/as"))
            .await
            .unwrap();
        let later = accept_scoped_native_peer(&mut listener).await;
        assert!(later.routine_publications().unwrap().is_empty());
        assert!(!x.matches_peer(&later, &producer).await);
        assert_eq!(
            x.next_admit().await,
            RoutineRunAdmitResult::Fenced(terminal)
        );
        assert_retained_stop_refusal(&x.lifecycle, &x.host, &x.f, &work).await;
        assert_eq!(
            fs::read_to_string(&x.trace)
                .unwrap()
                .lines()
                .filter(|line| *line == "session/prompt")
                .count(),
            1
        );
        x.close_connection().await;
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[ignore = "requires native Unix compiler, own-account process observation and native Routine scope"]
async fn actual_native_routine_peer_terminal_wait_abandon_and_unknown_keep_fence() {
    // Dropping the unpolled waiter, cancelling an actually polled waiter,
    // and losing the actual provider after dispatch revoke independently
    // of any receipt or settlement. The same Work/claim stays retained.
    for mode in ["unpolled", "pending", "connection-loss"] {
        let (mut x, listener) = ScopedReceiptFixture::start_fixture_inner(false, Some(false))
            .await
            .unwrap();
        let mut listener = listener.unwrap();
        let work = x.lifecycle.status().work;
        let generation = x.lease.observe_generation();
        let _early = accept_scoped_native_peer(&mut listener).await;
        let mut producer = None;
        x.execution
            .accept_prompt_observed(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &[PromptPart::text("hold")],
                None,
                None,
                |observed| {
                    producer = Some(observed);
                    Ok(())
                },
            )
            .await
            .unwrap();
        let producer = producer.unwrap();
        let late = accept_scoped_native_peer(&mut listener).await;
        assert!(x.matches_peer(&late, &producer).await);
        let before = x.record().await;
        let wait = x
            .execution
            .begin_terminal_wait(&x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .unwrap();
        if mode == "unpolled" {
            drop(wait);
        } else {
            let mut wait = Box::pin(wait.observe());
            tokio::select! {
                _ = &mut wait => panic!("receipt became ready before provider reply"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
            assert!(x.matches_peer(&late, &producer).await);
            if mode == "pending" {
                drop(wait);
            } else {
                x.close_connection().await;
                let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), wait)
                    .await
                    .unwrap();
                assert!(terminal.receipt.is_none());
                assert_eq!(
                    x.execution
                        .complete_terminal_wait(&x.host, &x.owner, &x.lease, &x.runtime, terminal)
                        .await
                        .unwrap(),
                    None
                );
            }
        }
        if mode != "connection-loss" {
            // Abandonment, not a terminal provider event, caused the
            // refusal. The underlying prompt still actually runs.
            assert!(x.agents.runtime().is_current_session_turn(&producer.turn));
        }
        assert!(!x.matches_peer(&late, &producer).await);
        assert!(x.lifecycle.accepted_routine_prompts().is_empty());
        assert_eq!(x.record().await, before);
        assert_eq!(x.lifecycle.status().work, work);
        assert!(x.lease.matches_generation(&generation));
        assert!(matches!(
            x.execution
                .observe_terminal(&x.host, &x.owner, &x.lease, &x.runtime)
                .await,
            Err(RoutineBootRecoveryError::TurnUnavailable)
        ));
        assert_eq!(
            x.next_admit().await,
            RoutineRunAdmitResult::Unsettled(before)
        );
        assert_retained_stop_refusal(&x.lifecycle, &x.host, &x.f, &work).await;
        if mode != "connection-loss" {
            x.close_connection().await;
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn scoped_receipt_split_wait_refuses_foreign_result_and_retries_exact_stale_source() {
    let mut x = ScopedReceiptFixture::new().await;
    let mut foreign = ScopedReceiptFixture::new().await;
    for fixture in [&mut x, &mut foreign] {
        fixture.accept("complete").await;
    }
    let own_wait = x
        .execution
        .begin_terminal_wait(&x.host, &x.owner, &x.lease, &x.runtime)
        .await
        .unwrap();
    let foreign_wait = foreign
        .execution
        .begin_terminal_wait(
            &foreign.host,
            &foreign.owner,
            &foreign.lease,
            &foreign.runtime,
        )
        .await
        .unwrap();
    let foreign_result =
        tokio::time::timeout(std::time::Duration::from_secs(5), foreign_wait.observe())
            .await
            .unwrap();
    assert!(foreign_result.receipt.is_some());
    let before = x.record().await;
    let other_before = foreign.record().await;
    assert!(matches!(
        x.execution
            .complete_terminal_wait(&x.host, &x.owner, &x.lease, &x.runtime, foreign_result)
            .await,
        Err(RoutineBootRecoveryError::WrongScope)
    ));
    assert_eq!(x.record().await, before);
    assert_eq!(foreign.record().await, other_before);
    let own_result = tokio::time::timeout(std::time::Duration::from_secs(5), own_wait.observe())
        .await
        .unwrap();
    assert!(own_result.receipt.is_some());
    // Even if the returned result is exact, the actual source must still
    // match. A stale source preserves its one received receipt for retry.
    let config = x.f.project.join(".svode/config.json");
    let original = fs::read(&config).unwrap();
    write_config(&x.f.project, r#"{"name":"Project","spaces":[]}"#);
    assert!(
        x.execution
            .complete_terminal_wait(&x.host, &x.owner, &x.lease, &x.runtime, own_result)
            .await
            .is_err()
    );
    assert!(matches!(
        x.execution.turn,
        LocalRoutineTurn::Received { .. }
    ));
    assert_eq!(x.record().await, before);
    fs::write(config, original).unwrap();
    assert_eq!(x.observe().await, Some(RoutineRunChangeResult::Applied));
    let after = x.record().await;
    assert!(after.has_unreleased_execution_scope());
    assert_eq!(after.terminal_status, Some(RoutineRunTerminalStatus::Done));
    assert!(matches!(
        x.execution
            .observe_terminal(&x.host, &x.owner, &x.lease, &x.runtime)
            .await,
        Err(RoutineBootRecoveryError::TurnUnavailable)
    ));
    assert_eq!(fs::read_to_string(&x.trace).unwrap().lines().count(), 1);
    assert_eq!(
        fs::read_to_string(&foreign.trace).unwrap().lines().count(),
        1
    );
    x.close_connection().await;
    foreign.close_connection().await;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl svode_agents::turns::TurnObserver for ScopedProducerGate {
    fn began(
        &self,
        turn: &svode_agents::turns::TurnBoundary,
        _: Option<svode_core::git::version_context::VersionWork>,
    ) -> svode_agents::turns::TurnFuture {
        let entered = self.entered.clone();
        let release = self.release.clone();
        assert!(
            self.callback_seen
                .load(std::sync::atomic::Ordering::Acquire)
        );
        // This is the original actual task boundary, before the
        // provider receives its one prompt (not a post-send snapshot).
        let publications = self.lifecycle.accepted_routine_prompts();
        assert_eq!(publications.len(), 1);
        assert_eq!(publications[0].session(), &turn.session);
        assert_eq!(publications[0].turn_id(), turn.turn_id);
        Box::pin(async move {
            entered.add_permits(1);
            release.acquire().await.unwrap().forget();
        })
    }
    fn ended(&self, _: &svode_agents::turns::TurnBoundary) {}
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn scoped_routine_producer_matches_actual_work_turn_store_and_retained_fence() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut x = ScopedReceiptFixture::new().await;
    let work = x.lifecycle.status().work;
    let generation = x.lease.observe_generation();
    let callback_seen = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(ScopedProducerGate {
        lifecycle: x.lifecycle.clone(),
        entered: Arc::new(tokio::sync::Semaphore::new(0)),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
        callback_seen: callback_seen.clone(),
    });
    x.agents.runtime().observe_turns(gate.clone());
    let mut producer = None;
    let turn_id = x
        .execution
        .accept_prompt_observed(
            &x.host,
            &x.owner,
            &x.lease,
            &x.runtime,
            &[PromptPart::text("complete")],
            None,
            None,
            |observed| {
                assert!(!callback_seen.swap(true, Ordering::Release));
                assert!(x.lifecycle.accepted_routine_prompts().is_empty());
                producer = Some(observed);
                Ok(())
            },
        )
        .await
        .unwrap();
    let producer = producer.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert_eq!(producer.scope(), &x.scope);
    assert_eq!(Some(producer.scope_id()), x.admission.execution_scope_id);
    assert_eq!(producer.work_id(), work[0].id);
    assert_eq!(producer.session(), x.execution.session());
    assert_eq!(producer.turn_id(), turn_id);
    let published = x.lifecycle.accepted_routine_prompts().pop().unwrap();
    assert!(published.same_publication(&producer));
    assert_eq!(x.lifecycle.accepted_routine_prompts().len(), 1);
    assert!(x.lifecycle.accepted_exclusive_turns().is_empty());
    assert_eq!(x.lifecycle.status().work, work);
    assert!(matches!(
        work[0].work,
        Work::AgentTurn { session: None, .. }
    ));
    assert!(x.lease.matches_generation(&generation));
    assert!(!x.trace.exists());
    let before = x.record().await;
    assert_eq!(
        before.source_session_id.as_deref(),
        Some("actual-receipt-session")
    );
    assert!(before.first_prompt_at.is_none());
    producer
        .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
        .await
        .unwrap();

    let root = published
        .validate_native_root(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
        .await
        .expect("the actual initialized scoped fixture root");
    assert!(root.is_for_turn(&producer.turn));
    assert!(
        x.execution
            .scope_witness()
            .unwrap()
            .confirmed_cessation()
            .is_none()
    );

    let foreign = ScopedReceiptFixture::new().await;
    assert!(
        producer
            .validate(
                &foreign.execution,
                &foreign.host,
                &foreign.owner,
                &foreign.lease,
                &foreign.runtime
            )
            .await
            .is_err()
    );
    foreign.close_connection().await;
    assert!(
        producer
            .validate(
                &x.execution,
                &x.host,
                &x.owner,
                &x.lease,
                &ProjectRuntime::default()
            )
            .await
            .is_err()
    );
    let other = x.f._root.path().join("other-producer-claim");
    fs::create_dir(&other).unwrap();
    let other_lease = x.owner.claim_project(&other).unwrap();
    assert!(
        producer
            .validate(&x.execution, &x.host, &x.owner, &other_lease, &x.runtime)
            .await
            .is_err()
    );

    sqlx::query("UPDATE routine_runs SET definition_fingerprint='foreign' WHERE routine_run_id='receipt-run'")
        .execute(&x.pool).await.unwrap();
    assert!(
        producer
            .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .is_err()
    );
    assert!(
        published
            .validate_native_root(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .is_err()
    );
    sqlx::query(
        "UPDATE routine_runs SET definition_fingerprint=? WHERE routine_run_id='receipt-run'",
    )
    .bind(&before.definition_fingerprint)
    .execute(&x.pool)
    .await
    .unwrap();
    let config = x.f.project.join(".svode/config.json");
    let original = fs::read(&config).unwrap();
    write_config(&x.f.project, r#"{"name":"Project","spaces":[]}"#);
    assert!(
        producer
            .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .is_err()
    );
    fs::write(config, original).unwrap();

    // Observing/dropping a weak producer generation itself does not
    // deactivate the actual running Work.
    let transient = x
        .execution
        .accepted
        .observe_routine_producer(
            &x.execution.protected,
            &x.lease,
            &x.scope,
            producer.scope_id(),
        )
        .unwrap();
    drop(transient);
    assert!(x.lifecycle.accepted_routine_prompts()[0].same_publication(&published));
    producer
        .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
        .await
        .unwrap();
    gate.release.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while x.agents.runtime().is_current_session_turn(&producer.turn) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Producer revokes independently of receipt consumer/settlement.
    assert!(x.record().await.terminal_status.is_none());
    assert!(
        published
            .validate_native_root(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .is_err()
    );
    assert!(
        producer
            .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .is_err()
    );
    assert_eq!(x.observe().await, Some(RoutineRunChangeResult::Applied));
    assert!(x.lifecycle.accepted_routine_prompts().is_empty());
    let terminal = x.record().await;
    assert_eq!(
        terminal.terminal_status,
        Some(RoutineRunTerminalStatus::Done)
    );
    assert!(terminal.has_unreleased_execution_scope());
    assert_eq!(
        x.next_admit().await,
        RoutineRunAdmitResult::Fenced(terminal)
    );
    assert_eq!(fs::read_to_string(&x.trace).unwrap().lines().count(), 1);
    assert_retained_stop_refusal(&x.lifecycle, &x.host, &x.f, &work).await;
    assert!(
        producer
            .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .is_err()
    );
    x.close_connection().await;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn scoped_routine_producer_refuses_callback_and_retained_inactive_work_without_dispatch() {
    let mut x = ScopedReceiptFixture::new().await;
    let work = x.lifecycle.status().work;
    let mut refused = None;
    assert!(
        x.execution
            .accept_prompt_observed(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &[PromptPart::text("refused")],
                None,
                None,
                |observed| {
                    refused = Some(observed);
                    Err(AgentRuntimeError::WriterRequired)
                }
            )
            .await
            .is_err()
    );
    assert!(x.lifecycle.accepted_routine_prompts().is_empty());
    let refused = refused.unwrap();
    assert!(
        refused
            .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .is_err()
    );
    assert!(matches!(
        x.execution
            .accept_prompt_observed(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &[PromptPart::text("repeat")],
                None,
                None,
                |_| panic!("a refusal after actual acceptance attempt cannot replay")
            )
            .await,
        Err(RoutineBootRecoveryError::TurnUnavailable)
    ));
    let record = x.record().await;
    assert!(record.first_prompt_at.is_none());
    assert_eq!(
        record.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert_eq!(
        record.reason_code,
        Some(RoutineRunReasonCode::DispatchFailed)
    );
    assert!(record.has_unreleased_execution_scope());
    assert!(x.lifecycle.accepted_routine_prompts().is_empty());
    assert!(!x.trace.exists());
    assert_retained_stop_refusal(&x.lifecycle, &x.host, &x.f, &work).await;
    x.close_connection().await;

    let mut x = ScopedReceiptFixture::new().await;
    let work = x.lifecycle.status().work;
    x.execution.protected.deactivate_producer();
    // This remains a retained operational fence, not a current producer.
    let id = x.admission.execution_scope_id.unwrap();
    assert!(x.execution.protected.matches(&x.lease, &x.scope, id));
    assert!(
        x.execution
            .accept_prompt_observed(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &[PromptPart::text("inactive")],
                None,
                None,
                |_| panic!("inactive protection is not producer evidence")
            )
            .await
            .is_err()
    );
    assert!(x.lifecycle.accepted_routine_prompts().is_empty());
    assert!(!x.trace.exists());
    assert!(x.record().await.first_prompt_at.is_none());
    assert_retained_stop_refusal(&x.lifecycle, &x.host, &x.f, &work).await;
    x.close_connection().await;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn scoped_routine_producer_rechecks_retirement_during_callback_and_connection_loss() {
    let mut x = ScopedReceiptFixture::new().await;
    let consumer = x.work.take().unwrap();
    let mut refused = None;
    assert!(
        x.execution
            .accept_prompt_observed(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &[PromptPart::text("retired")],
                None,
                None,
                |observed| {
                    refused = Some(observed);
                    drop(consumer);
                    Ok(())
                }
            )
            .await
            .is_err()
    );
    assert!(
        refused
            .unwrap()
            .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .is_err()
    );
    assert!(x.lifecycle.accepted_routine_prompts().is_empty());
    assert!(!x.trace.exists());
    assert!(x.record().await.first_prompt_at.is_none());
    x.close_connection().await;

    let mut x = ScopedReceiptFixture::new().await;
    let gate = Arc::new(ScopedProducerGate {
        lifecycle: x.lifecycle.clone(),
        entered: Arc::new(tokio::sync::Semaphore::new(0)),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
        callback_seen: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    x.agents.runtime().observe_turns(gate.clone());
    let work = x.lifecycle.status().work;
    let mut producer = None;
    x.execution
        .accept_prompt_observed(
            &x.host,
            &x.owner,
            &x.lease,
            &x.runtime,
            &[PromptPart::text("loss")],
            None,
            None,
            |observed| {
                producer = Some(observed);
                gate.callback_seen
                    .store(true, std::sync::atomic::Ordering::Release);
                Ok(())
            },
        )
        .await
        .unwrap();
    let producer = producer.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    producer
        .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
        .await
        .unwrap();
    gate.release.add_permits(1);
    assert_eq!(x.observe().await, None);
    assert!(x.lifecycle.accepted_routine_prompts().is_empty());
    assert!(
        producer
            .validate(&x.execution, &x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .is_err()
    );
    assert!(x.record().await.terminal_status.is_none());
    assert!(x.record().await.has_unreleased_execution_scope());
    assert_eq!(fs::read_to_string(&x.trace).unwrap().lines().count(), 1);
    assert_retained_stop_refusal(&x.lifecycle, &x.host, &x.f, &work).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn scoped_receipt_presend_cancel_does_not_invent_prompt_and_loss_does_not_invent_outcome() {
    use svode_agents::turns::{TurnBoundary, TurnFuture, TurnObserver};
    use svode_core::git::version_context::VersionWork;
    use tokio::sync::Semaphore;

    struct Gate {
        entered: Arc<Semaphore>,
        release: Arc<Semaphore>,
    }
    impl TurnObserver for Gate {
        fn began(&self, _turn: &TurnBoundary, _work: Option<VersionWork>) -> TurnFuture {
            let entered = self.entered.clone();
            let release = self.release.clone();
            Box::pin(async move {
                entered.add_permits(1);
                release.acquire().await.unwrap().forget();
            })
        }
        fn ended(&self, _turn: &TurnBoundary) {}
    }

    let mut x = ScopedReceiptFixture::new().await;
    let gate = Arc::new(Gate {
        entered: Arc::new(Semaphore::new(0)),
        release: Arc::new(Semaphore::new(0)),
    });
    x.agents.runtime().observe_turns(gate.clone());
    x.accept("never-sent").await;
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    x.agents.runtime().cancel(x.execution.session()).unwrap();
    gate.release.add_permits(1);
    assert_eq!(x.observe().await, Some(RoutineRunChangeResult::Applied));
    let stopped = x.record().await;
    assert_eq!(
        stopped.terminal_status,
        Some(RoutineRunTerminalStatus::Stopped)
    );
    assert_eq!(stopped.reason_code, Some(RoutineRunReasonCode::Cancelled));
    assert!(stopped.first_prompt_at.is_none());
    assert!(stopped.has_unreleased_execution_scope());
    assert!(!x.trace.exists());
    assert_eq!(x.next_admit().await, RoutineRunAdmitResult::Fenced(stopped));
    x.close_connection().await;

    let mut x = ScopedReceiptFixture::new().await;
    x.accept("loss").await;
    assert_eq!(x.observe().await, None);
    let unknown = x.record().await;
    assert!(unknown.terminal_status.is_none());
    assert!(
        unknown.first_prompt_at.is_none(),
        "no confirmed protocol response"
    );
    assert!(unknown.has_unreleased_execution_scope());
    assert_eq!(fs::read_to_string(&x.trace).unwrap().lines().count(), 1);
    assert_eq!(
        x.next_admit().await,
        RoutineRunAdmitResult::Unsettled(unknown)
    );
    assert_eq!(
        x.execution
            .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
            .await
            .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn scoped_receipt_rejects_foreign_turn_replaced_store_and_boot_release_preserves_history() {
    let mut x = ScopedReceiptFixture::new().await;
    let path = storage::database_path(&x.f.space);
    let parked = path.with_extension("parked");
    fs::rename(&path, &parked).unwrap();
    fs::copy(&parked, &path).unwrap();
    // The actual cached pool is bound to the parked incarnation. It
    // cannot be adopted as the new file and no prompt is accepted.
    assert!(
        x.execution
            .accept_prompt(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &[PromptPart::text("wrong")],
                None,
                None
            )
            .await
            .is_err()
    );
    assert!(!x.trace.exists());
    fs::rename(&parked, &path).unwrap();
    assert!(x.record().await.source_session_id.is_none());

    let turn = x.accept("complete").await;
    // Exercise the private receipt validation with a real receipt from
    // the accepted prompt, but a wrong turn. No public method can supply
    // a turn or receipt in place of the retained one.
    let LocalRoutineTurn::Accepted(prompt) =
        std::mem::replace(&mut x.execution.turn, LocalRoutineTurn::Consumed)
    else {
        panic!()
    };
    let receipt = tokio::time::timeout(std::time::Duration::from_secs(5), prompt.terminal())
        .await
        .unwrap()
        .unwrap();
    let before = x.record().await;
    let observation = Utc::now();
    assert!(matches!(
        x.execution
            .record_terminal_receipt(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                "wrong-turn",
                observation,
                &receipt
            )
            .await,
        Err(RoutineBootRecoveryError::WrongScope)
    ));
    assert_eq!(x.record().await, before);
    assert_eq!(
        x.execution
            .record_terminal_receipt(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &turn,
                observation,
                &receipt
            )
            .await
            .unwrap(),
        Some(RoutineRunChangeResult::Applied)
    );
    assert_eq!(
        x.execution
            .record_terminal_receipt(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &turn,
                observation,
                &receipt
            )
            .await
            .unwrap(),
        Some(RoutineRunChangeResult::Settled)
    );
    assert_eq!(
        x.execution
            .record_terminal_receipt(
                &x.host,
                &x.owner,
                &x.lease,
                &x.runtime,
                &turn,
                observation + chrono::Duration::seconds(1),
                &receipt
            )
            .await
            .unwrap(),
        Some(RoutineRunChangeResult::InvalidTransition)
    );
    let terminal = x.record().await;
    assert_eq!(
        terminal.terminal_status,
        Some(RoutineRunTerminalStatus::Done)
    );
    assert!(terminal.has_unreleased_execution_scope());
    let changed = boot(&x.host);
    assert!(matches!(
        recover_with_observation(
            &x.host,
            &x.owner,
            &x.lease,
            &x.runtime,
            &x.scope,
            changed,
            Utc::now()
        )
        .await,
        Err(RoutineBootRecoveryError::OldOwnerLive)
    ));
    x.close_connection().await;
    let (source, _) = resolve_physical_source(&x.host, &x.owner, &x.lease, &x.scope).unwrap();
    x.runtime.routines().close_key(&source.index_key).await;
    // A closed/reopened pool is not the live execution's original pool.
    x.runtime
        .routines()
        .reopen_current_verified(&source.index_key, &source.space_path)
        .await
        .unwrap();
    assert!(matches!(
        x.execution
            .release_after_process_cessation(&x.host, &x.owner, &x.lease, &x.runtime)
            .await,
        Err(RoutineBootRecoveryError::WrongScope)
    ));
    x.runtime.routines().close_key(&source.index_key).await;
    let ScopedReceiptFixture {
        f,
        owner: old_owner,
        lease: old_lease,
        execution,
        runtime: old_runtime,
        lifecycle: old_lifecycle,
        work: old_work,
        scope,
        original_boot,
        mut admission,
        definition,
        trace,
        ..
    } = x;
    drop(execution);
    drop(old_work);
    drop(old_runtime);
    drop(old_lifecycle);
    drop(old_lease);
    drop(old_owner);
    let (host, owner, lease) = f.replacement(&f.project).await;
    let runtime = ProjectRuntime::default();
    assert_eq!(observe_local_boot_session(&host).unwrap(), original_boot);
    assert_eq!(
        recover_with_observation(
            &host,
            &owner,
            &lease,
            &runtime,
            &scope,
            original_boot,
            Utc::now()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    let wrong_scope = RoutineBootScope {
        launch_id: "wrong-launch".into(),
        ..scope.clone()
    };
    assert_eq!(
        recover_with_observation(
            &host,
            &owner,
            &lease,
            &runtime,
            &wrong_scope,
            changed,
            Utc::now()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    let release_at = Utc::now();
    assert_eq!(
        recover_with_observation(&host, &owner, &lease, &runtime, &scope, changed, release_at)
            .await
            .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let (source, _) = resolve_physical_source(&host, &owner, &lease, &scope).unwrap();
    let pool = runtime
        .routines()
        .reopen_current_verified(&source.index_key, &source.space_path)
        .await
        .unwrap();
    let released = read_run_by_id(&pool, "receipt-run").await.unwrap().unwrap();
    assert_eq!(
        released,
        RoutineRunRecord {
            scope_cessation_at: Some(release_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            ..terminal
        }
    );
    assert!(!released.has_unreleased_execution_scope());
    assert_eq!(
        recover_with_observation(&host, &owner, &lease, &runtime, &scope, changed, release_at)
            .await
            .unwrap(),
        RoutineRunChangeResult::Settled
    );
    admission.runtime.instance_id = host.identity().instance_id;
    admission.boot_witness = None;
    admission.execution_scope_id = None;
    assert!(matches!(
        admit_run(
            &pool,
            NewAdmittedRoutineRun {
                routine_run_id: "next",
                routine_id: &scope.routine_id,
                definition_fingerprint: "fixture",
                definition: &definition,
                admission: &admission,
                operation_key: None,
                launch_id: Some("next"),
                accepted_at: Utc::now(),
            }
        )
        .await
        .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    assert_eq!(fs::read_to_string(trace).unwrap().lines().count(), 1);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn scoped_receipt_rejects_renewed_claim_generation_even_for_same_physical_source() {
    // Same physical installation, project, Space and runtime instance
    // are not authority to adopt a fresh lease generation.
    for already_accepted in [false, true] {
        let mut x = ScopedReceiptFixture::new().await;
        if already_accepted {
            x.accept("complete").await;
        }
        let (_, original) = resolve_physical_source(&x.host, &x.owner, &x.lease, &x.scope).unwrap();
        let before = x.record().await;
        let ScopedReceiptFixture {
            f,
            host,
            owner,
            lease,
            runtime,
            lifecycle,
            work,
            agents,
            mut execution,
            scope,
            pool,
            trace,
            ..
        } = x;
        drop(work);
        drop(lease);
        drop(runtime);
        let retained = owner.claim_project(&f.project).unwrap();
        assert!(retained.matches_generation(&execution.lease_generation));
        assert!(lifecycle.has_pending_work());
        drop(retained);
        // Simulate loss of the *actual* lifecycle owner, not a live rebind.
        // The settlement handle's weak token must not keep the claim alive.
        drop(lifecycle);
        let renewed = owner.claim_project(&f.project).unwrap();
        let runtime = ProjectRuntime::default();
        let (_, current) = resolve_physical_source(&host, &owner, &renewed, &scope).unwrap();
        assert_eq!(current, original);
        assert!(!renewed.matches_generation(&execution.lease_generation));
        if already_accepted {
            // The actual peer can complete its accepted turn, but the
            // new claim generation cannot record that former work.
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !trace.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(matches!(
                execution
                    .observe_terminal(&host, &owner, &renewed, &runtime)
                    .await,
                Err(RoutineBootRecoveryError::WrongScope)
            ));
        } else {
            assert!(matches!(
                execution
                    .accept_prompt(
                        &host,
                        &owner,
                        &renewed,
                        &runtime,
                        &[PromptPart::text("wrong")],
                        None,
                        None
                    )
                    .await,
                Err(RoutineBootRecoveryError::WrongScope)
            ));
            assert!(!trace.exists());
        }
        assert_eq!(
            read_run_by_id(&pool, "receipt-run").await.unwrap().unwrap(),
            before
        );
        agents
            .runtime()
            .close_connection(execution.connection().connection())
            .await
            .unwrap();
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn scoped_receipt_retains_actual_result_for_explicit_settlement_retry_without_second_prompt()
{
    for conflicting in [false, true] {
        let mut x = ScopedReceiptFixture::new().await;
        x.accept("complete").await;
        sqlx::query("CREATE TRIGGER fixture_terminal_failure BEFORE UPDATE OF terminal_status ON routine_runs WHEN NEW.routine_run_id = 'receipt-run' AND NEW.terminal_status IS NOT NULL BEGIN SELECT RAISE(ABORT, 'fixture terminal write failed'); END")
            .execute(&x.pool).await.unwrap();
        assert!(matches!(
            x.execution
                .observe_terminal(&x.host, &x.owner, &x.lease, &x.runtime)
                .await,
            Err(RoutineBootRecoveryError::Store(_))
        ));
        assert!(matches!(
            x.execution.turn,
            LocalRoutineTurn::Received { .. }
        ));
        let observed = x.record().await;
        assert!(observed.terminal_status.is_none());
        assert!(
            observed.first_prompt_at.is_some(),
            "actual receipt confirmed the prompt"
        );
        assert!(observed.has_unreleased_execution_scope());
        assert_eq!(
            x.next_admit().await,
            RoutineRunAdmitResult::Unsettled(observed.clone())
        );
        assert_eq!(fs::read_to_string(&x.trace).unwrap().lines().count(), 1);
        sqlx::query("DROP TRIGGER fixture_terminal_failure")
            .execute(&x.pool)
            .await
            .unwrap();
        if conflicting {
            // An inconsistent terminal row is a negative persisted fixture,
            // not evidence obtained from the actual receipt.
            let time = observed.first_prompt_at.as_deref().unwrap();
            sqlx::query("UPDATE routine_runs SET terminal_status = 'stopped', reason_code_json = ?, terminal_reason = 'conflicting', terminal_observed_at = ?, updated_at = ?, session_status = NULL WHERE routine_run_id = 'receipt-run'")
                .bind(serde_json::to_string(&RoutineRunReasonCode::Cancelled).unwrap()).bind(time).bind(time).execute(&x.pool).await.unwrap();
            let conflict = x.record().await;
            assert_eq!(
                x.observe().await,
                Some(RoutineRunChangeResult::InvalidTransition)
            );
            assert_eq!(x.record().await, conflict);
            assert!(matches!(
                x.execution.turn,
                LocalRoutineTurn::Received { .. }
            ));
        } else {
            assert_eq!(x.observe().await, Some(RoutineRunChangeResult::Applied));
            let terminal = x.record().await;
            assert_eq!(
                terminal.terminal_status,
                Some(RoutineRunTerminalStatus::Done)
            );
            assert_eq!(terminal.first_prompt_at, observed.first_prompt_at);
            assert_eq!(terminal.terminal_observed_at, observed.first_prompt_at);
            assert!(terminal.has_unreleased_execution_scope());
            assert!(matches!(x.execution.turn, LocalRoutineTurn::Consumed));
            assert_eq!(
                x.next_admit().await,
                RoutineRunAdmitResult::Fenced(terminal)
            );
        }
        assert_eq!(fs::read_to_string(&x.trace).unwrap().lines().count(), 1);
        assert!(matches!(
            x.execution
                .accept_prompt(
                    &x.host,
                    &x.owner,
                    &x.lease,
                    &x.runtime,
                    &[PromptPart::text("retry")],
                    None,
                    None
                )
                .await,
            Err(RoutineBootRecoveryError::TurnUnavailable)
        ));
        x.close_connection().await;
    }
}
