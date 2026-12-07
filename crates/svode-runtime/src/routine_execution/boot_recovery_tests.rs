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

struct Fixture {
    _root: tempfile::TempDir,
    config: PathBuf,
    project: PathBuf,
    space: PathBuf,
    project_id: String,
    child: bool,
}

fn write_config(path: &Path, json: &str) {
    fs::create_dir_all(path.join(".svode")).unwrap();
    fs::write(path.join(".svode/config.json"), json).unwrap();
}

impl Fixture {
    async fn new(child: bool) -> (Self, Arc<RuntimeHost>, LocalOwner, ProjectLease) {
        let root = tempfile::Builder::new()
            .prefix("boot-r-")
            .tempdir_in("/tmp")
            .unwrap();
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
        boot_witness: Some(witness),
        execution_scope_id: None,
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
    use std::collections::BTreeMap;
    use svode_agents::{AgentRuntime, host::AgentSetupHost};

    let (f, host, owner, lease) = Fixture::new(true).await;
    let scope = f.scope(&host, "scope-run");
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
    let runtime = ProjectRuntime::default();
    // Prepare the new database's exact identity before any reader or
    // admission is published. The same pool is verified throughout the
    // actual scope binding; no provision/close/reopen workaround.
    let pool = runtime
        .routines()
        .prepare_verified_initial(&source.index_key, &f.space)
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
        boot_witness: None,
        execution_scope_id: None,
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
            ("SVODE_DB".into(), storage::database_path(&f.space).to_string_lossy().into_owned()),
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

    let (session, connection) = prepared
        .start_with_reader(
            &host,
            &owner,
            &lease,
            &runtime,
            &agents,
            launch.clone(),
            &LaunchValues::default(),
            || Ok(observation),
        )
        .await
        .unwrap();
    let witness = connection.execution_scope().unwrap();
    assert_eq!(witness.observation().id, scope_id);
    assert_eq!(fs::read_to_string(&marker).unwrap(), scope_id.to_string());
    assert_eq!(session.session_id, "actual-scoped-session");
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
    assert!(witness.confirmed_cessation().is_none());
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

    // Same-boot group exit remains unknown, with no automatic dispatch.
    // The persisted witness stays exact on store reopen, independent of
    // the ended in-memory connection.
    runtime.routines().close_key(&source.index_key).await;
    let reopened = runtime
        .routines()
        .reopen_current_verified(&source.index_key, &f.space)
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
