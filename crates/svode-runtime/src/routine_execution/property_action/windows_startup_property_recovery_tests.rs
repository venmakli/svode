use super::*;
use crate::project_runtime::StartupRecoveryState;
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test]
async fn windows_protected_property_normal_admission_and_exact_no_effect_retry() {
    let f = Fixture::new_protected_windows().await;
    let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
    let lifecycle = f.lifecycle();
    let work = f.work(&lifecycle);
    let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
    assert_eq!(f.markers().len(), 1);
    assert!(execution.record().execution_scope.is_none());
    assert!(
        execution
            .record()
            .admission
            .as_ref()
            .unwrap()
            .property_owner_boot_witness
            .is_some()
    );
    let result = f
        .execute_prepared(execution, |paths| std::future::ready(Ok(paths)))
        .await
        .unwrap();
    assert_eq!(result, RoutineRunTerminalStatus::Done);
    assert!(f.markers().is_empty());
    assert!(!lifecycle.has_pending_work());
    let content = fs::read(f.project.join("tasks/Item.md")).unwrap();
    let duplicate = f.work(&lifecycle);
    let result = f
        .prepared(&lifecycle, &duplicate, &seed, "distinct", "fixture-repo")
        .await
        .unwrap();
    assert!(matches!(
        result,
        PreparedPropertyAdmissionResult::Refused {
            result: AutomaticAdmitResult::Consumed,
            never_started_cleared: true,
        }
    ));
    assert!(f.markers().is_empty());
    assert_eq!(fs::read(f.project.join("tasks/Item.md")).unwrap(), content);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
            .fetch_one(&f.pool)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn windows_protected_property_prior_owner_before_and_after_permit_no_replay() {
    for cut in ["before", "after-no-write", "after-write"] {
        let after_permit = cut != "before";
        let f = Fixture::new_protected_windows().await;
        let seed = f.seed(fields(), CollectionEvent::ItemCreated).await;
        let lifecycle = f.lifecycle();
        let work = f.work(&lifecycle);
        let execution = f.admit_prepared(&lifecycle, &work, &seed).await;
        let before_page = fs::read(f.project.join("tasks/Item.md")).unwrap();
        if cut == "after-write" {
            // The actual Page and relation effects commit, then the existing
            // terminal writer aborts. Owner-loss recovery must preserve both.
            sqlx::query("CREATE TRIGGER lost_outcome BEFORE UPDATE OF terminal_status ON routine_runs BEGIN SELECT RAISE(ABORT,'fixture lost outcome'); END").execute(&f.pool).await.unwrap();
            assert!(
                f.execute_prepared(execution, |paths| std::future::ready(Ok(paths)))
                    .await
                    .is_err()
            );
            sqlx::query("DROP TRIGGER lost_outcome")
                .execute(&f.pool)
                .await
                .unwrap();
        } else if after_permit {
            // End the observation at the existing post-permission boundary;
            // the actual one-use permit remains durable, no Page write is retried.
            let lost = AtomicBool::new(false);
            let read = || {
                if lost.load(Ordering::SeqCst) {
                    Err(BootSessionReadError::InvalidIdentity)
                } else {
                    observe_local_boot_session(&f.host)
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
        } else {
            drop(execution);
        }
        let retained_page = fs::read(f.project.join("tasks/Item.md")).unwrap();
        let retained_relation = fs::read(f.project.join("people/Person.md")).unwrap();
        assert_eq!(retained_page != before_page, cut == "after-write");
        let before = read_run_by_id(&f.pool, "run").await.unwrap().unwrap();
        assert!(before.terminal_status.is_none());
        let phase: String = sqlx::query_scalar(
            "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            phase,
            if after_permit {
                "action_permitted"
            } else {
                "admitted"
            }
        );
        let queue: (String, String) = sqlx::query_as(
            "SELECT event_key,payload_json FROM routine_event_queue WHERE queue_key='queue'",
        )
        .fetch_one(&f.pool)
        .await
        .unwrap();
        let marker = f.markers().pop().unwrap();
        let marker_path = f
            .host
            .config_dir()
            .join(".rt")
            .join(format!("routine-discovery-v1-{}", marker.intent_id()));
        let config = f.host.config_dir().to_owned();
        let Fixture {
            _root,
            project,
            host,
            owner,
            claim,
            runtime,
            address,
            pool,
            startup_lifecycle,
            ..
        } = f;
        drop((work, lifecycle, startup_lifecycle));
        pool.close().await;
        drop((pool, runtime, claim, owner));
        let old_instance = host.identity().instance_id;
        drop(host);

        // A true new native instance and released old lock, but no reboot.
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        assert_ne!(host.identity().instance_id, old_instance);
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let (runtime, lifecycle) = ProjectRuntime::prepared_startup_recovery(
            host.clone(),
            owner.clone(),
            Fixture::fixture_guarantees(),
        )
        .unwrap();
        assert!(lifecycle.has_pending_work());
        assert!(runtime.index().project_roots().await.is_empty());
        let result = runtime
            .recover_complete_startup(&Default::default(), None)
            .await
            .unwrap();
        assert_eq!(result.state, StartupRecoveryState::Clean);
        assert!(!marker_path.exists());
        assert!(owner.routine_discovery_inventory(&host).unwrap().is_empty());
        assert!(!lifecycle.has_pending_work());
        assert!(runtime.hold_repository(&project).is_some());
        let claim = owner.claim_project(&project).unwrap();
        runtime
            .open_claimed_project(&NoEffects, &project, claim)
            .await
            .unwrap();
        runtime.await_index_tasks().await;
        let pool = runtime
            .routines()
            .reopen_current_verified(&IndexKey::Root(project.clone()), &project)
            .await
            .unwrap();
        let after = read_run_by_id(&pool, "run").await.unwrap().unwrap();
        assert_eq!(after.admission, before.admission);
        assert!(after.execution_scope.is_none() && after.scope_cessation_at.is_none());
        assert_eq!(
            after.terminal_status,
            Some(if after_permit {
                RoutineRunTerminalStatus::Interrupted
            } else {
                RoutineRunTerminalStatus::Failed
            })
        );
        assert_eq!(
            after.reason_code,
            Some(if after_permit {
                RoutineRunReasonCode::OwnerLost
            } else {
                RoutineRunReasonCode::DispatchFailed
            })
        );
        assert_eq!(sqlx::query_as::<_, (String,String,String)>("SELECT state,event_key,payload_json FROM routine_event_queue WHERE queue_key='queue'").fetch_one(&pool).await.unwrap(), ("failed".into(), queue.0, queue.1));
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='run'"
            )
            .fetch_one(&pool)
            .await
            .unwrap(),
            phase
        );
        assert_eq!(
            fs::read(project.join("tasks/Item.md")).unwrap(),
            retained_page
        );
        assert_eq!(
            fs::read(project.join("people/Person.md")).unwrap(),
            retained_relation
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
                .fetch_one(&pool)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            address,
            host.local_project_address(address.project_id.clone())
        );
        drop((pool, runtime, lifecycle, owner, host, _root));
    }
}
