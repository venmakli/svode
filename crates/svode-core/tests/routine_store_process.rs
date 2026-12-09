use std::sync::Arc;

use svode_core::index::IndexKey;
use svode_core::routines::{authority, local, store_state::RoutineStoreState};

#[tokio::test]
async fn core_opens_one_operational_store_and_preserves_it_across_reopen() {
    let temporary = tempfile::tempdir().unwrap();
    let owner = temporary.path().to_path_buf();
    let key = IndexKey::Root(owner.clone());
    let stores = Arc::new(RoutineStoreState::new());
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let stores = stores.clone();
        let key = key.clone();
        let owner = owner.clone();
        tasks.push(tokio::spawn(async move {
            stores.get_or_create(&key, &owner).await.unwrap()
        }));
    }
    let mut pools = Vec::new();
    for task in tasks {
        pools.push(task.await.unwrap());
    }
    assert!(authority::storage_was_created(&owner).unwrap());
    sqlx::query("INSERT INTO routine_owner_roots VALUES ('scope')")
        .execute(&pools[0])
        .await
        .unwrap();
    assert_eq!(
        stores.owner_paths(&key, &owner).await.unwrap(),
        vec!["scope".to_string()]
    );
    assert!(
        !local::read(&owner)
            .unwrap()
            .routines
            .unwrap()
            .automatic_authority
            .contains_key("scope")
    );

    stores.close_project(&owner).await;
    assert!(pools.iter().all(sqlx::SqlitePool::is_closed));
    let reopened = stores.reopen_current(&key, &owner).await.unwrap();
    let reader = stores.get_or_create(&key, &owner).await.unwrap();
    assert_eq!(
        stores.owner_paths(&key, &owner).await.unwrap(),
        vec!["scope".to_string()]
    );
    assert!(!reopened.is_closed());
    stores.close_key(&key).await;
    assert!(reopened.is_closed());
    assert!(reader.is_closed());
}

mod run_admission {
    use std::path::Path;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    use svode_core::routines::model::{
        RoutineAction, RoutineDefinition, RoutineExecutionAgent, RoutineExecutionOwner,
        RoutineExecutionTrigger, RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunAdmission,
        RoutineRunInitiator, RoutineTrigger,
    };
    use svode_core::routines::operational::{
        NewAdmittedRoutineRun, RoutineRunAdmitResult, admit_run, read_run_by_id, read_run_by_key,
    };
    use svode_core::routines::storage;
    use svode_core::runtime::identity::CallerIdentity;
    use uuid::Uuid;

    const KEY: Uuid = Uuid::from_u128(1);
    const MACHINE: Uuid = Uuid::from_u128(2);
    const PARTICIPANT: Uuid = Uuid::from_u128(3);
    const DEVICE: Uuid = Uuid::from_u128(4);
    const CHILD_PATH: &str = "SVODE_TEST_ROUTINE_DB_PATH";

    fn metadata(instance: u128) -> RoutineRunAdmission {
        RoutineRunAdmission {
            project_id: "project".into(),
            owner: RoutineOwnerDescriptor {
                kind: RoutineOwnerKind::Project,
                space_id: "root".into(),
                owner_path: ".".into(),
            },
            executor: RoutineExecutionAgent::Agent {
                actor_id: "actor".into(),
                agent: Some("codex".into()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: CallerIdentity {
                    participant_id: PARTICIPANT,
                    device_id: DEVICE,
                },
            },
            runtime: RoutineExecutionOwner {
                machine_id: MACHINE,
                instance_id: Uuid::from_u128(instance),
            },
            manual_request: None,
            boot_witness: None,
            execution_scope_id: None,
            property_owner_boot_witness: None,
        }
    }

    fn definition() -> RoutineDefinition {
        RoutineDefinition {
            name: Some("Example".into()),
            description: None,
            enabled: Some(true),
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "actor".into(),
            },
            body: String::new(),
        }
    }

    fn attempt<'a>(
        id: &'a str,
        metadata: &'a RoutineRunAdmission,
        definition: &'a RoutineDefinition,
    ) -> NewAdmittedRoutineRun<'a> {
        NewAdmittedRoutineRun {
            routine_run_id: id,
            routine_id: "routine",
            definition_fingerprint: "fingerprint",
            definition,
            admission: metadata,
            operation_key: Some(KEY),
            launch_id: Some(id),
            accepted_at: "2026-12-05T12:00:00Z".parse().unwrap(),
        }
    }

    async fn open(path: &Path) -> sqlx::SqlitePool {
        storage::open_pool(path, false).await.unwrap().pool
    }

    #[tokio::test]
    #[ignore = "child process of the durable-admission test"]
    async fn admission_writer_child() {
        let path = std::env::var_os(CHILD_PATH).expect("test fixture path");
        let id = std::env::var("SVODE_TEST_ROUTINE_RUN_ID").unwrap();
        let path = Path::new(&path);
        let directory = path.parent().unwrap();
        let pool = open(path).await;
        std::fs::write(directory.join(format!("{id}.ready")), "").unwrap();
        let start = Instant::now();
        while !directory.join("go").exists() {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "fixture timed out"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let instance = if id == "one" { 5 } else { 6 };
        let result = admit_run(&pool, attempt(&id, &metadata(instance), &definition()))
            .await
            .unwrap();
        // Deliberately exit before dropping the pool, closing connections or
        // delivering a receipt. The next process sees the committed record.
        match result {
            RoutineRunAdmitResult::Admitted(_) => std::process::exit(31),
            RoutineRunAdmitResult::Existing(_) => std::process::exit(32),
            _ => panic!("unexpected outcome {result:?}"),
        }
    }

    fn spawn_writer(path: &Path, id: &str) -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "run_admission::admission_writer_child",
            ])
            .env(CHILD_PATH, path)
            .env("SVODE_TEST_ROUTINE_RUN_ID", id)
            .spawn()
            .unwrap()
    }

    #[tokio::test]
    async fn independent_writers_admit_one_run_and_reopen_after_abrupt_exit() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("routines.db");
        open(&path).await.close().await;
        let mut one = spawn_writer(&path, "one");
        let mut two = spawn_writer(&path, "two");
        let start = Instant::now();
        while !(fixture.path().join("one.ready").exists()
            && fixture.path().join("two.ready").exists())
        {
            if start.elapsed() >= Duration::from_secs(20) {
                let _ = one.kill();
                let _ = two.kill();
                let _ = one.wait();
                let _ = two.wait();
                panic!("writers did not reach admission barrier");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::fs::write(fixture.path().join("go"), "").unwrap();
        let first = one.wait().unwrap().code();
        let second = two.wait().unwrap().code();
        let mut exits = [first, second];
        exits.sort();
        assert_eq!(exits, [Some(31), Some(32)]);

        let pool = open(&path).await;
        let next = metadata(7);
        let accepted = read_run_by_key(&pool, &next.owner, "routine", KEY)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(accepted.routine_run_id.as_str(), "one" | "two"));
        assert_eq!(
            admit_run(&pool, attempt("retry", &next, &definition()))
                .await
                .unwrap(),
            RoutineRunAdmitResult::Existing(accepted),
        );
        assert!(read_run_by_id(&pool, "retry").await.unwrap().is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
                .fetch_one(&pool)
                .await
                .unwrap(),
            1,
        );
    }
}
