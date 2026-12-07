use super::*;
use svode_core::routines::model::RoutineRunLaunch;

const PROPERTY_RUN: &str = "prior-remote-property";
const PROPERTY_ROUTINE: &str = "remote-property";

async fn prepare_property(
    f: &Fixture,
    remote: &Remote,
    access: &RepositoryAccessState,
    snapshot: &RepositoryAccessSnapshot,
) -> (
    RoutineDiscoveryIntent,
    AutomaticAdmission,
    RoutineClaimAttempt,
) {
    prepare_action(
        f,
        remote,
        access,
        snapshot,
        observe_local_boot_session(&f.host).unwrap(),
        true,
        true,
        PROPERTY_ROUTINE,
        PROPERTY_RUN,
        "prior",
    )
    .await
}

async fn recover_property(
    startup: &StartupFixture,
    remote: &Remote,
    observe: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
) -> Result<bool, RoutineDiscoveryError> {
    let access = RepositoryAccessState::new();
    startup
        .runtime
        .recover_startup_property_remote_with_test_observation(
            &startup.address,
            &access,
            &remote.cli,
            observe,
        )
        .await
}

async fn property_queue(pool: &SqlitePool) -> (String, serde_json::Value, String) {
    let (state, raw, observed): (String, String, String) = sqlx::query_as(
        "SELECT state,payload_json,observed_at FROM routine_event_queue WHERE queue_key='prior'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    (state, serde_json::from_str(&raw).unwrap(), observed)
}

async fn prepare_property_cut(
    f: &Fixture,
    remote: &Remote,
    access: &RepositoryAccessState,
    snapshot: &RepositoryAccessSnapshot,
    mode: &str,
) -> (
    RoutineDiscoveryIntent,
    AutomaticAdmission,
    RoutineClaimAttempt,
) {
    let (intent, request, attempt) = prepare_property(f, remote, access, snapshot).await;
    if mode == "lost" {
        let other = Fixture::new().await;
        let (other_access, other_snapshot) = remote.attach(&other).await;
        let (_, other_request, other_attempt) =
            prepare_property(&other, remote, &other_access, &other_snapshot).await;
        assert_eq!(
            submit(
                &other,
                remote,
                &other_access,
                &other_snapshot,
                &other_request,
                &other_attempt,
                true
            )
            .await,
            Some(true)
        );
    }
    if mode != "prepared" {
        assert_eq!(
            submit(
                f,
                remote,
                access,
                snapshot,
                &request,
                &attempt,
                mode != "unknown"
            )
            .await,
            match mode {
                "won" => Some(true),
                "lost" => Some(false),
                "unknown" => None,
                _ => panic!("unexpected cut"),
            }
        );
    }
    (intent, request, attempt)
}

#[tokio::test]
async fn startup_remote_property_prepared_lost_won_exact_event_and_no_action_or_replay() {
    for mode in ["prepared", "lost", "won"] {
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let (intent, request, attempt) =
            prepare_property_cut(&f, &remote, &access, &snapshot, mode).await;
        let winner = if mode == "prepared" {
            None
        } else {
            // Keep the conclusive property winner in retained history, not
            // just at the current claim ref head.
            assert!(matches!(
                access
                    .claim_routine(
                        &remote.cli,
                        &f.project,
                        &f.config.join(ACCESS_STORE_FILE),
                        &snapshot,
                        PROPERTY_ROUTINE,
                        "later-property-key",
                        request.definition_fingerprint(),
                        fixture_time().timestamp() + 3600,
                    )
                    .await
                    .unwrap(),
                RoutineClaimResult::Claimed { .. }
            ));
            let RoutineClaimObservation::Proven(winner) = access
                .observe_routine_claim(&remote.cli, &f.project, &attempt)
                .await
                .unwrap()
            else {
                panic!("missing retained real property winner")
            };
            assert_eq!(winner.won(), mode == "won");
            Some(winner)
        };
        let page = fs::read(f.project.join("tasks/Item.md")).unwrap();
        let before = property_queue(&f.root_pool().await).await;
        let marker = f.path(&intent);
        let anchor = f.config.join("routine-discovery-integrity-v1");
        let anchor_before = fs::read(&anchor).unwrap();
        let id = f.project_id.clone();
        let refs = remote.refs().await;
        remote.forbid_new_writes();
        let startup = StartupFixture::restart(f, id).await;
        startup.assert_fenced().await;
        // Same actual boot is insufficient even for prepared without CAS.
        let access = RepositoryAccessState::new();
        assert!(
            !startup
                .runtime
                .recover_startup_property_project_with_remote(
                    &startup.address,
                    &access,
                    &remote.cli
                )
                .await
                .unwrap()
        );
        assert!(marker.exists());
        let changed = fixture_boot(startup.host.identity().machine.id);
        assert!(
            recover_property(&startup, &remote, &|| Ok(changed))
                .await
                .unwrap(),
            "{mode}"
        );
        let p = pool(&startup).await;
        assert!(pending_remote_claims(&p).await.unwrap().is_empty());
        let phase: Option<String> =
            sqlx::query_scalar("SELECT phase FROM routine_automatic_admissions")
                .fetch_optional(&p)
                .await
                .unwrap();
        assert_eq!(
            phase.as_deref(),
            match mode {
                "won" => Some("admitted"),
                "lost" => Some("lost"),
                _ => None,
            }
        );
        let mut expected_queued = before;
        match mode {
            "won" => {
                let record = read_run_by_id(&p, PROPERTY_RUN).await.unwrap().unwrap();
                assert_eq!(record.launch, RoutineRunLaunch::Runtime);
                assert_eq!(
                    record.terminal_status,
                    Some(RoutineRunTerminalStatus::Failed)
                );
                assert_eq!(
                    record.reason_code,
                    Some(RoutineRunReasonCode::DispatchFailed)
                );
                assert_eq!(
                    record.admission.as_ref(),
                    Some(request.run().unwrap().admission)
                );
                assert!(record.execution_scope.is_none() && record.scope_cessation_at.is_none());
                assert!(record.first_prompt_at.is_none() && record.source_session_id.is_none());
                assert_eq!(
                    sqlx::query_scalar::<_, String>("SELECT claimed_by FROM routine_remote_claims")
                        .fetch_one(&p)
                        .await
                        .unwrap(),
                    winner.as_ref().unwrap().claimed_by()
                );
                assert!(
                    read_admitted_property_action(
                        &p,
                        PROPERTY_RUN,
                        request.run().unwrap().admission.runtime
                    )
                    .await
                    .unwrap()
                    .is_none()
                );
                expected_queued.0 = "failed".into();
                expected_queued.1["executionRunId"] = serde_json::json!(PROPERTY_RUN);
            }
            "lost" => {
                assert!(read_run_by_id(&p, PROPERTY_RUN).await.unwrap().is_none());
                assert_eq!(
                    sqlx::query_scalar::<_, String>("SELECT claimed_by FROM routine_remote_claims")
                        .fetch_one(&p)
                        .await
                        .unwrap(),
                    winner.as_ref().unwrap().claimed_by()
                );
                expected_queued.0 = "completed".into();
            }
            _ => {
                assert!(read_run_by_id(&p, PROPERTY_RUN).await.unwrap().is_none());
                assert_eq!(
                    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_remote_claims")
                        .fetch_one(&p)
                        .await
                        .unwrap(),
                    0
                );
            }
        }
        assert_eq!(property_queue(&p).await, expected_queued);
        assert_eq!(
            fs::read(startup.project.join("tasks/Item.md")).unwrap(),
            page
        );
        assert_ne!(fs::read(anchor).unwrap(), anchor_before);
        assert_cleared(&startup, &marker).await;
        assert_eq!(remote.refs().await, refs);
        remote.assert_no_push();
    }
}

#[tokio::test]
async fn startup_remote_property_distinct_pending_attempts_have_no_launch_collision() {
    let remote = Remote::new().await;
    let f = Fixture::new().await;
    let (access, snapshot) = remote.attach(&f).await;
    let (first, _, _) = prepare_property(&f, &remote, &access, &snapshot).await;
    let (second, _, _) = prepare_action(
        &f,
        &remote,
        &access,
        &snapshot,
        observe_local_boot_session(&f.host).unwrap(),
        true,
        true,
        "other-property",
        "other-run",
        "second",
    )
    .await;
    let paths = [f.path(&first), f.path(&second)];
    let id = f.project_id.clone();
    remote.forbid_new_writes();
    let startup = StartupFixture::restart(f, id).await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    assert!(
        recover_property(&startup, &remote, &|| Ok(changed))
            .await
            .unwrap()
    );
    for path in paths {
        assert!(!path.exists());
    }
    assert!(
        pending_remote_claims(&pool(&startup).await)
            .await
            .unwrap()
            .is_empty()
    );
    remote.assert_no_push();
}

#[tokio::test]
async fn startup_remote_property_unknown_unavailable_retarget_metadata_queue_and_sql_stay_fenced() {
    for mode in [
        "unknown",
        "unavailable",
        "retarget",
        "foreign-access",
        "stale-access",
        "store",
        "missing-witness",
        "wrong-witness",
        "foreign-candidate",
        "wrong-event-source",
        "wrong-event-observed",
        "wrong-event-key",
        "sql",
        "prepared-sql",
        "settlement-tamper",
    ] {
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let (intent, request, attempt) = prepare_property_cut(
            &f,
            &remote,
            &access,
            &snapshot,
            match mode {
                "prepared-sql" => "prepared",
                "unknown" => "unknown",
                _ => "won",
            },
        )
        .await;
        let p = f.root_pool().await;
        match mode {
            "missing-witness" | "wrong-witness" => {
                let mut data = serde_json::to_value(&request).unwrap();
                if mode == "missing-witness" {
                    data["admission"]["propertyOwnerBootWitness"] = serde_json::Value::Null;
                } else {
                    data["admission"]["propertyOwnerBootWitness"]["intentId"] =
                        serde_json::json!(Uuid::new_v4());
                }
                sqlx::query("UPDATE routine_automatic_admissions SET intent_json=?")
                    .bind(data.to_string())
                    .execute(&p)
                    .await
                    .unwrap();
            }
            "foreign-candidate" => {
                let mut data = serde_json::to_value(&attempt).unwrap();
                data["payload"]["claimed_by"] = serde_json::json!("foreign-owner");
                sqlx::query("UPDATE routine_automatic_admissions SET attempt_json=?")
                    .bind(data.to_string())
                    .execute(&p)
                    .await
                    .unwrap();
            }
            "wrong-event-source" => {
                sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.repositoryPath','/tmp/other')").execute(&p).await.unwrap();
            }
            "wrong-event-observed" => {
                sqlx::query("UPDATE routine_event_queue SET observed_at='2026-01-01T00:00:00Z'")
                    .execute(&p)
                    .await
                    .unwrap();
            }
            "wrong-event-key" => {
                sqlx::query("UPDATE routine_event_queue SET event_key='changed'")
                    .execute(&p)
                    .await
                    .unwrap();
            }
            "sql" => {
                sqlx::query("CREATE TRIGGER reject_property_recovery BEFORE UPDATE ON routine_automatic_admissions BEGIN SELECT RAISE(ABORT,'fixture SQL failure'); END").execute(&p).await.unwrap();
            }
            "prepared-sql" => {
                sqlx::query("CREATE TRIGGER reject_property_recovery BEFORE DELETE ON routine_automatic_admissions BEGIN SELECT RAISE(ABORT,'fixture SQL failure'); END").execute(&p).await.unwrap();
            }
            "settlement-tamper" => {
                sqlx::query("CREATE TRIGGER tamper_property_recovery AFTER UPDATE OF state ON routine_event_queue WHEN NEW.state='failed' BEGIN UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.origin','changed') WHERE queue_key=NEW.queue_key; END").execute(&p).await.unwrap();
            }
            _ => {}
        }
        let before = property_queue(&p).await;
        let journal: (String, String, String) = sqlx::query_as(
            "SELECT phase,attempt_json,intent_json FROM routine_automatic_admissions",
        )
        .fetch_one(&p)
        .await
        .unwrap();
        drop(p);
        let marker = f.path(&intent);
        let bytes = fs::read(&marker).unwrap();
        let page = fs::read(f.project.join("tasks/Item.md")).unwrap();
        let anchor = f.config.join("routine-discovery-integrity-v1");
        let anchor_before = fs::read(&anchor).unwrap();
        let id = f.project_id.clone();
        let project = f.project.clone();
        let config = f.config.clone();
        let replacement = Remote::new().await;
        let unavailable = remote.bare.with_extension("unavailable");
        remote.forbid_new_writes();
        let startup = StartupFixture::restart_with(f, id, || {
            if mode == "unavailable" {
                fs::rename(&remote.bare, &unavailable).unwrap();
            }
            if mode == "store" {
                let db = database_path(&project);
                let original = db.with_extension("original");
                fs::rename(&db, &original).unwrap();
                fs::copy(original, &db).unwrap();
            }
            if matches!(mode, "foreign-access" | "stale-access") {
                let path = config.join(ACCESS_STORE_FILE);
                let mut data: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                if mode == "foreign-access" {
                    data["installationId"] = serde_json::json!(Uuid::new_v4().to_string());
                } else {
                    for entry in data["evidence"].as_object_mut().unwrap().values_mut() {
                        entry["checkedAt"] = serde_json::json!(100);
                        entry["expiresAt"] = serde_json::json!(200);
                    }
                }
                fs::write(path, data.to_string()).unwrap();
            }
            if mode == "retarget" {
                let path = project.join(".git/config");
                let original = fs::read_to_string(&path).unwrap();
                fs::write(
                    path,
                    original.replace(
                        remote.bare.to_str().unwrap(),
                        replacement.bare.to_str().unwrap(),
                    ),
                )
                .unwrap();
            }
        })
        .await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        assert!(
            !recover_property(&startup, &remote, &|| Ok(changed))
                .await
                .unwrap_or(false),
            "{mode}"
        );
        let p = pool(&startup).await;
        assert_eq!(
            sqlx::query_as::<_, (String, String, String)>(
                "SELECT phase,attempt_json,intent_json FROM routine_automatic_admissions"
            )
            .fetch_one(&p)
            .await
            .unwrap(),
            journal,
            "{mode}"
        );
        assert_eq!(property_queue(&p).await, before);
        assert!(read_run_by_id(&p, PROPERTY_RUN).await.unwrap().is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_remote_claims")
                .fetch_one(&p)
                .await
                .unwrap(),
            0
        );
        assert_eq!(fs::read(marker).unwrap(), bytes);
        assert_eq!(fs::read(anchor).unwrap(), anchor_before);
        assert_eq!(
            fs::read(startup.project.join("tasks/Item.md")).unwrap(),
            page
        );
        startup.assert_fenced().await;
        if mode == "unavailable" {
            fs::rename(unavailable, &remote.bare).unwrap();
        }
        remote.assert_no_push();
    }
}

#[tokio::test]
async fn startup_remote_property_commit_before_clearance_distinguishes_winner_and_no_row() {
    for mode in ["prepared", "lost", "won"] {
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let (intent, _, _) = prepare_property_cut(&f, &remote, &access, &snapshot, mode).await;
        let marker = f.path(&intent);
        let bytes = fs::read(&marker).unwrap();
        let id = f.project_id.clone();
        remote.forbid_new_writes();
        let startup = StartupFixture::restart(f, id).await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        let calls = AtomicUsize::new(0);
        let observe = || {
            if calls.fetch_add(1, Ordering::SeqCst) < if mode != "prepared" { 11 } else { 10 } {
                Ok(changed)
            } else {
                Err(RoutineDiscoveryError::Unverified)
            }
        };
        assert!(
            recover_property(&startup, &remote, &observe).await.is_err(),
            "{mode}"
        );
        let p = pool(&startup).await;
        assert!(
            pending_remote_claims(&p).await.unwrap().is_empty(),
            "{mode}"
        );
        let before = read_run_by_id(&p, PROPERTY_RUN).await.unwrap();
        assert_eq!(before.is_some(), mode == "won");
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        let queued = property_queue(&p).await;
        if mode == "won" {
            // The admitted owner can reobserve the exact settled event,
            // not the terminal row alone after the pre-row proof was lost.
            sqlx::query("UPDATE routine_event_queue SET state='completed'")
                .execute(&p)
                .await
                .unwrap();
            assert!(
                !recover_property(&startup, &remote, &|| Ok(changed))
                    .await
                    .unwrap_or(false)
            );
            assert_eq!(fs::read(&marker).unwrap(), bytes);
            sqlx::query("UPDATE routine_event_queue SET state='failed'")
                .execute(&p)
                .await
                .unwrap();
        }
        assert_eq!(
            recover_property(&startup, &remote, &|| Ok(changed))
                .await
                .unwrap_or(false),
            mode == "won",
            "{mode}"
        );
        assert_eq!(read_run_by_id(&p, PROPERTY_RUN).await.unwrap(), before);
        assert_eq!(property_queue(&p).await, queued);
        if mode == "won" {
            assert_cleared(&startup, &marker).await;
        } else {
            assert_eq!(fs::read(&marker).unwrap(), bytes);
            startup.assert_fenced().await;
        }
        remote.assert_no_push();
    }
}

#[tokio::test]
async fn startup_remote_property_old_live_owner_has_no_recovery_authority() {
    let remote = Remote::new().await;
    let f = Fixture::new().await;
    let (access, snapshot) = remote.attach(&f).await;
    let (intent, _, attempt) = prepare_property_cut(&f, &remote, &access, &snapshot, "won").await;
    let marker = f.path(&intent);
    let bytes = fs::read(&marker).unwrap();
    let id = f.project_id.clone();
    let (startup, old) =
        StartupFixture::restart_with_old_identity(f, id, |old| LocalOwner::embedded(old).unwrap())
            .await;
    remote.forbid_new_writes();
    let changed = fixture_boot(startup.host.identity().machine.id);
    assert!(matches!(
        recover_property(&startup, &remote, &|| Ok(changed)).await,
        Err(RoutineDiscoveryError::Source(
            RoutineBootRecoveryError::OldOwnerLive
        ))
    ));
    let p = pool(&startup).await;
    assert_eq!(
        pending_remote_claims(&p).await.unwrap()[0].candidate,
        attempt
    );
    assert!(read_run_by_id(&p, PROPERTY_RUN).await.unwrap().is_none());
    assert_eq!(fs::read(marker).unwrap(), bytes);
    startup.assert_fenced().await;
    remote.assert_no_push();
    drop(old);
}

#[tokio::test]
async fn startup_remote_property_read_snapshot_rechecked_inside_waiting_writer() {
    for change in ["boot", "queue", "candidate", "git", "source"] {
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let (intent, _, attempt) =
            prepare_property_cut(&f, &remote, &access, &snapshot, "won").await;
        let marker = f.path(&intent);
        let bytes = fs::read(&marker).unwrap();
        let id = f.project_id.clone();
        remote.forbid_new_writes();
        let startup = StartupFixture::restart(f, id).await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        let later = fixture_boot(startup.host.identity().machine.id);
        let calls = AtomicUsize::new(0);
        let replace = AtomicUsize::new(0);
        let pending_read = tokio::sync::Notify::new();
        let before_writer = tokio::sync::Notify::new();
        let observe = || {
            match calls.fetch_add(1, Ordering::SeqCst) + 1 {
                4 => pending_read.notify_one(),
                7 => before_writer.notify_one(),
                _ => {}
            }
            Ok(if replace.load(Ordering::SeqCst) == 0 {
                changed
            } else {
                later
            })
        };
        let p = pool(&startup).await;
        let mut recovery = Box::pin(recover_property(&startup, &remote, &observe));
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                _ = pending_read.notified() => {},
                _ = &mut recovery => panic!("recovery did not wait before reading intent"),
            }
        })
        .await
        .unwrap();
        let mut writer = p.begin_with("BEGIN IMMEDIATE").await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                _ = before_writer.notified() => {},
                _ = &mut recovery => panic!("recovery crossed retained writer"),
            }
        })
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut recovery)
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 7);
        match change {
            "boot" => {
                replace.store(1, Ordering::SeqCst);
            }
            "queue" => {
                // Same key/state/source, but a changed immutable event payload.
                sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.origin','changed')")
                    .execute(&mut *writer).await.unwrap();
            }
            "candidate" => {
                let mut data = serde_json::to_value(&attempt).unwrap();
                data["payload"]["attempt_id"] = serde_json::json!(Uuid::new_v4());
                sqlx::query("UPDATE routine_automatic_admissions SET attempt_json=?")
                    .bind(data.to_string())
                    .execute(&mut *writer)
                    .await
                    .unwrap();
            }
            "git" => {
                // Keep exactly the same Git configuration/logical remote but
                // replace the currently observed Git directory incarnation.
                let git = startup.project.join(".git");
                let old = startup.project.join(".git-old");
                fs::rename(&git, &old).unwrap();
                remote.git(&startup.project, &["init"]).await;
                fs::copy(old.join("config"), git.join("config")).unwrap();
            }
            _ => {
                fs::write(
                    startup.project.join(".svode/config.json"),
                    r#"{"name":"Project"}"#,
                )
                .unwrap();
            }
        }
        writer.commit().await.unwrap();
        assert!(!recovery.await.unwrap_or(false), "{change}");
        assert_eq!(pending_remote_claims(&p).await.unwrap().len(), 1);
        assert!(read_run_by_id(&p, PROPERTY_RUN).await.unwrap().is_none());
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        startup.assert_fenced().await;
        remote.assert_no_push();
    }
}

#[tokio::test]
async fn startup_remote_property_exact_clearance_rechecks_complete_prior_inventory() {
    let remote = Remote::new().await;
    let f = Fixture::new().await;
    let (access, snapshot) = remote.attach(&f).await;
    let (intent, _, _) = prepare_property(&f, &remote, &access, &snapshot).await;
    let other = RoutineDiscoveryIntent::generate();
    admit_marker_acp(&f, &other, "independent-acp", false).await;
    let marker = f.path(&intent);
    let other_marker = f.path(&other);
    let bytes = fs::read(&other_marker).unwrap();
    let id = f.project_id.clone();
    remote.forbid_new_writes();
    let startup = StartupFixture::restart(f, id).await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    assert!(
        !recover_property(&startup, &remote, &|| Ok(changed))
            .await
            .unwrap()
    );
    assert!(!marker.exists());
    assert_eq!(fs::read(other_marker).unwrap(), bytes);
    assert_eq!(
        startup
            .owner
            .routine_discovery_inventory(&startup.host)
            .unwrap()[0]
            .intent_id(),
        other.id()
    );
    assert!(
        pending_remote_claims(&pool(&startup).await)
            .await
            .unwrap()
            .is_empty()
    );
    startup.assert_fenced().await;
    remote.assert_no_push();
}
