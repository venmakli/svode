use super::*;
use crate::routine_execution::boot_witness::observe_local_boot_session;
use std::sync::atomic::{AtomicUsize, Ordering};

const RUN: &str = "prior-acp";

async fn startup_pool(startup: &StartupFixture) -> SqlitePool {
    startup
        .runtime
        .routines()
        .reopen_current_verified(&IndexKey::Root(startup.project.clone()), &startup.project)
        .await
        .unwrap()
}

async fn prior_record(f: &Fixture) -> svode_core::routines::model::RoutineRunRecord {
    read_run_by_id(&f.root_pool().await, RUN)
        .await
        .unwrap()
        .unwrap()
}

async fn current_record(startup: &StartupFixture) -> svode_core::routines::model::RoutineRunRecord {
    read_run_by_id(&startup_pool(startup).await, RUN)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn startup_acp_recovery_preserves_normal_outcome_and_interrupts_unsettled_once() {
    for terminal in [true, false] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let prior = fixture_boot(f.host.identity().machine.id);
        let intent = RoutineDiscoveryIntent::generate();
        let (_, _, _) =
            admit_marker_acp_with_state(&f, &intent, RUN, false, true, terminal, prior).await;
        let before = prior_record(&f).await;
        let marker_path = f.path(&intent);
        let startup = StartupFixture::restart(f, id).await;
        assert!(
            !startup
                .runtime
                .observe_startup_project(&startup.address)
                .await
                .unwrap()
        );
        startup.assert_fenced().await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        assert_ne!(prior, changed);
        assert!(
            startup
                .runtime
                .recover_startup_acp_with_test_observation(&startup.address, &|| Ok(changed))
                .await
                .unwrap()
        );
        assert!(!marker_path.exists());
        assert!(
            startup
                .owner
                .routine_discovery_inventory(&startup.host)
                .unwrap()
                .is_empty()
        );
        let mut after = current_record(&startup).await;
        assert!(after.scope_cessation_at.is_some());
        assert_eq!(after.execution_scope, before.execution_scope);
        if terminal {
            after.scope_cessation_at = before.scope_cessation_at.clone();
            assert_eq!(after, before); // no ordinary outcome/history rewrite
        } else {
            assert_eq!(
                after.terminal_status,
                Some(RoutineRunTerminalStatus::Interrupted)
            );
            assert_eq!(after.reason_code, Some(RoutineRunReasonCode::OwnerLost));
            assert_eq!(after.admission, before.admission);
            assert_eq!(after.first_prompt_at, before.first_prompt_at);
        }
        let pool = startup_pool(&startup).await;
        assert!(
            svode_core::routines::operational::read_recovery_blockers(&pool)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM routine_runs")
                .fetch_one(&pool)
                .await
                .unwrap(),
            1
        );
        assert!(startup.lifecycle.status().work.is_empty());
        let work = startup.lifecycle.admit(startup.operation("git")).unwrap();
        drop(work);
        assert!(!startup.lifecycle.has_pending_work());
        // A completed startup proof is not a route to a second recovery.
        assert!(
            startup
                .runtime
                .recover_startup_acp_with_test_observation(&startup.address, &|| Ok(changed))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn startup_acp_recovery_actual_native_same_boot_refuses() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let prior = observe_local_boot_session(&f.host).unwrap();
    let intent = RoutineDiscoveryIntent::generate();
    admit_marker_acp_with_state(&f, &intent, RUN, false, true, true, prior).await;
    let before = prior_record(&f).await;
    let marker_path = f.path(&intent);
    let bytes = fs::read(&marker_path).unwrap();
    let startup = StartupFixture::restart(f, id).await;
    assert!(
        !startup
            .runtime
            .recover_startup_acp_project(&startup.address)
            .await
            .unwrap()
    );
    assert_eq!(current_record(&startup).await, before);
    assert_eq!(fs::read(marker_path).unwrap(), bytes);
    startup.assert_fenced().await;
}

#[tokio::test]
async fn startup_acp_recovery_unbound_missing_wrong_row_and_unknown_boot_refuse() {
    for mode in [
        "unbound",
        "missing-row",
        "wrong-row",
        "wrong-scope",
        "boot-unavailable",
    ] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let intent = RoutineDiscoveryIntent::generate();
        let prior = fixture_boot(f.host.identity().machine.id);
        admit_marker_acp_with_state(&f, &intent, RUN, false, mode != "unbound", false, prior).await;
        let marker_path = f.path(&intent);
        let bytes = fs::read(&marker_path).unwrap();
        let pool = f.root_pool().await;
        match mode {
            "missing-row" => {
                sqlx::query("DELETE FROM routine_runs WHERE routine_run_id = ?")
                    .bind(RUN)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            "wrong-row" => {
                sqlx::query(
                    "UPDATE routine_runs SET routine_id = 'wrong' WHERE routine_run_id = ?",
                )
                .bind(RUN)
                .execute(&pool)
                .await
                .unwrap();
            }
            "wrong-scope" => {
                let record = read_run_by_id(&pool, RUN).await.unwrap().unwrap();
                let mut admission = record.admission.unwrap();
                let wrong = Uuid::new_v4();
                admission.execution_scope_id = Some(wrong);
                let scope = fixture_execution_scope(wrong);
                sqlx::query("UPDATE routine_runs SET admission_json = ?, execution_scope_json = ? WHERE routine_run_id = ?")
                    .bind(serde_json::to_string(&admission).unwrap())
                    .bind(serde_json::to_string(&scope).unwrap())
                    .bind(RUN).execute(&pool).await.unwrap();
                // This remains independently valid durable admission
                // evidence, just not the execution scope of this marker.
                let rows = svode_core::routines::operational::read_recovery_blockers(&pool)
                    .await
                    .unwrap();
                assert_eq!(rows[0].execution_scope.as_ref().unwrap().id, wrong);
            }
            _ => {}
        }
        drop(pool);
        let startup = StartupFixture::restart(f, id).await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        let observe = || {
            if mode == "boot-unavailable" {
                Err(RoutineDiscoveryError::Unverified)
            } else {
                Ok(changed)
            }
        };
        assert!(
            !startup
                .runtime
                .recover_startup_acp_with_test_observation(&startup.address, &observe)
                .await
                .unwrap_or(false)
        );
        assert_eq!(fs::read(marker_path).unwrap(), bytes);
        startup.assert_fenced().await;
        let pool = startup_pool(&startup).await;
        // Refused or malformed rows were never repaired or overwritten.
        let terminal = sqlx::query_scalar::<_, Option<String>>(
            "SELECT terminal_status FROM routine_runs WHERE routine_run_id = ?",
        )
        .bind(RUN)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(terminal, (mode != "missing-row").then_some(None));
    }
}

#[tokio::test]
async fn startup_acp_recovery_lost_anchor_marker_or_verified_store_refuses() {
    for mode in [
        "anchor",
        "marker",
        "store",
        "replaced-store",
        "old-instance",
    ] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let prior = fixture_boot(f.host.identity().machine.id);
        let intent = RoutineDiscoveryIntent::generate();
        admit_marker_acp_with_state(&f, &intent, RUN, false, true, true, prior).await;
        let path = f.path(&intent);
        let config = f.config.clone();
        let db = database_path(&f.project);
        let old_instance = config
            .join(".rt")
            .join(format!("i-{}", f.host.identity().instance_id.simple()));
        let original_db = db.with_extension("prior-db");
        let startup = StartupFixture::restart_with(f, id, || match mode {
            "anchor" => fs::remove_file(integrity_anchor(&config)).unwrap(),
            "marker" => fs::remove_file(&path).unwrap(),
            "old-instance" => fs::remove_file(&old_instance).unwrap(),
            "replaced-store" => {
                fs::rename(&db, &original_db).unwrap();
                fs::copy(&original_db, &db).unwrap();
            }
            _ => fs::remove_file(&db).unwrap(),
        })
        .await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        assert!(
            startup
                .runtime
                .recover_startup_acp_with_test_observation(&startup.address, &|| Ok(changed))
                .await
                .is_err()
        );
        startup.assert_fenced().await;
        if mode != "marker" {
            assert!(path.is_file());
        }
        if mode == "store" {
            assert!(!db.exists());
        } else if mode == "replaced-store" {
            assert!(original_db.is_file() && db.is_file());
        } else {
            assert!(current_record(&startup).await.scope_cessation_at.is_none());
        }
    }
}

#[tokio::test]
async fn startup_acp_recovery_original_space_retarget_refuses_without_reopening_old_store() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let intent = RoutineDiscoveryIntent::generate();
    let prior = fixture_boot(f.host.identity().machine.id);
    admit_marker_acp_with_state(&f, &intent, RUN, true, true, true, prior).await;
    let marker_path = f.path(&intent);
    let bytes = fs::read(&marker_path).unwrap();
    let original = f.project.join("child");
    let replacement = f.project.join("replacement");
    let project = f.project.clone();
    let startup = StartupFixture::restart_with(f, id, || {
        fs::create_dir_all(replacement.join(".svode")).unwrap();
        fs::write(
            replacement.join(".svode/config.json"),
            r#"{"name":"Replacement"}"#,
        )
        .unwrap();
        fs::write(
            project.join(".svode/config.json"),
            r#"{"name":"Project","spaces":[{"id":"child","path":"replacement"}]}"#,
        )
        .unwrap();
    })
    .await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    assert!(
        startup
            .runtime
            .recover_startup_acp_with_test_observation(&startup.address, &|| Ok(changed))
            .await
            .is_err()
    );
    startup.assert_fenced().await;
    assert_eq!(fs::read(marker_path).unwrap(), bytes);
    assert!(database_path(&original).is_file());
    assert!(!database_path(&replacement).exists());
}

#[tokio::test]
async fn startup_acp_recovery_old_owner_liveness_is_independent_of_changed_boot() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let prior = fixture_boot(f.host.identity().machine.id);
    let intent = RoutineDiscoveryIntent::generate();
    admit_marker_acp_with_state(&f, &intent, RUN, false, true, true, prior).await;
    let before = prior_record(&f).await;
    let marker_path = f.path(&intent);
    // Preserve the real prior instance's liveness lock, independently of
    // the released project and standalone election. A controlled positive
    // boot observation must not overwrite evidence that owner is alive.
    let (startup, old_live) = StartupFixture::restart_with_old_identity(f, id, |old_host| {
        LocalOwner::embedded(old_host).unwrap()
    })
    .await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    assert!(matches!(
        startup
            .runtime
            .recover_startup_acp_with_test_observation(&startup.address, &|| Ok(changed))
            .await,
        Err(RoutineDiscoveryError::Source(
            RoutineBootRecoveryError::OldOwnerLive
        ))
    ));
    assert_eq!(current_record(&startup).await, before);
    assert!(marker_path.is_file());
    startup.assert_fenced().await;
    drop(old_live);
}

#[tokio::test]
async fn startup_acp_recovery_rechecks_source_marker_and_boot_after_actual_sqlite_writer_wait() {
    for mode in ["source", "marker", "boot"] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let prior = fixture_boot(f.host.identity().machine.id);
        let intent = RoutineDiscoveryIntent::generate();
        admit_marker_acp_with_state(&f, &intent, RUN, false, true, true, prior).await;
        let before = prior_record(&f).await;
        let marker_path = f.path(&intent);
        let startup = StartupFixture::restart(f, id).await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        let later = fixture_boot(startup.host.identity().machine.id);
        let pool = startup_pool(&startup).await;
        let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let calls = AtomicUsize::new(0);
        let replace = AtomicUsize::new(0);
        let waiting = tokio::sync::Notify::new();
        let observe = || {
            if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                waiting.notify_one();
            }
            Ok(if replace.load(Ordering::SeqCst) == 0 {
                changed
            } else {
                later
            })
        };
        let mut recovery = Box::pin(
            startup
                .runtime
                .recover_startup_acp_with_test_observation(&startup.address, &observe),
        );
        // Poll until the real pre-transaction owner check was reached,
        // while the existing SQLite writer still excludes recovery.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                _ = waiting.notified() => {},
                _ = &mut recovery => panic!("recovery passed the retained writer"),
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        match mode {
            "source" => fs::write(
                startup.project.join(".svode/config.json"),
                r#"{"name":"Project"}"#,
            )
            .unwrap(),
            "marker" => fs::remove_file(&marker_path).unwrap(),
            _ => replace.store(1, Ordering::SeqCst),
        }
        writer.rollback().await.unwrap();
        assert!(recovery.await.is_err());
        assert_eq!(current_record(&startup).await, before);
        assert_eq!(marker_path.exists(), mode != "marker");
        startup.assert_fenced().await;
    }
}

#[tokio::test]
async fn startup_acp_recovery_interrupted_after_settlement_resumes_clearance_not_action() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let prior = fixture_boot(f.host.identity().machine.id);
    let intent = RoutineDiscoveryIntent::generate();
    admit_marker_acp_with_state(&f, &intent, RUN, false, true, false, prior).await;
    let marker_path = f.path(&intent);
    let bytes = fs::read(&marker_path).unwrap();
    let startup = StartupFixture::restart(f, id).await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    let calls = AtomicUsize::new(0);
    let observe = || {
        // Initial and namespace checks, then exactly three transaction
        // rechecks, succeed. The first post-commit observation fails.
        if calls.fetch_add(1, Ordering::SeqCst) < 5 {
            Ok(changed)
        } else {
            Err(RoutineDiscoveryError::Unverified)
        }
    };
    assert!(
        startup
            .runtime
            .recover_startup_acp_with_test_observation(&startup.address, &observe)
            .await
            .is_err()
    );
    let settled = current_record(&startup).await;
    assert_eq!(
        settled.terminal_status,
        Some(RoutineRunTerminalStatus::Interrupted)
    );
    assert!(settled.scope_cessation_at.is_some());
    assert_eq!(fs::read(&marker_path).unwrap(), bytes);
    startup.assert_fenced().await;
    assert!(
        startup
            .runtime
            .recover_startup_acp_with_test_observation(&startup.address, &|| Ok(changed))
            .await
            .unwrap()
    );
    assert_eq!(current_record(&startup).await, settled);
    assert!(!marker_path.exists());
    assert!(startup.runtime.hold_repository(&startup.project).is_some());
}

#[tokio::test]
async fn startup_acp_recovery_positive_clearance_cannot_hide_another_prior_action() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let prior = fixture_boot(f.host.identity().machine.id);
    let acp = RoutineDiscoveryIntent::generate();
    let property = RoutineDiscoveryIntent::generate();
    admit_marker_acp_with_state(&f, &acp, RUN, false, true, false, prior).await;
    let other = admit_marker_property(&f, &property, "prior-property").await;
    let acp_path = f.path(&acp);
    let other_path = f.path(&property);
    let bytes = fs::read(&other_path).unwrap();
    let startup = StartupFixture::restart(f, id).await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    // The exact ACP row and marker settle, but the same full startup
    // inventory must still see the independent prior action protection.
    assert!(
        !startup
            .runtime
            .recover_startup_acp_with_test_observation(&startup.address, &|| Ok(changed))
            .await
            .unwrap()
    );
    assert!(current_record(&startup).await.scope_cessation_at.is_some());
    assert!(!acp_path.exists());
    assert_eq!(fs::read(&other_path).unwrap(), bytes);
    let markers = startup
        .owner
        .routine_discovery_inventory(&startup.host)
        .unwrap();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].intent_id(), other.intent_id());
    let pool = startup_pool(&startup).await;
    let blockers = svode_core::routines::operational::read_recovery_blockers(&pool)
        .await
        .unwrap();
    assert_eq!(blockers.len(), 1);
    assert_eq!(blockers[0].routine_run_id, "prior-property");
    startup.assert_fenced().await;
}
