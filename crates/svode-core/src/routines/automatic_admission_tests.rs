use super::*;
use crate::git::access::{
    RepositoryAccessSnapshot, RepositoryAccessState, RoutineClaimObservation, RoutineClaimResult,
};
use crate::git::cli::GitCli;
use crate::routines::boot_witness::{
    LocalBootObservation, RoutineBootScope, RoutineBootWitness, RoutinePhysicalBootBinding,
};
use crate::routines::model::{
    CollectionEvent, MissedRuns, RoutineAction, RoutineActionTarget, RoutineExecutionAgent,
    RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunInitiator, RoutineRunLaunch,
    RoutineTimeBasis,
};
use crate::routines::schedule::ScheduleOccurrence;
use crate::routines::storage;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn admit_marked_manual_fixture(
    pool: &SqlitePool,
    run: NewAdmittedRoutineRun<'_>,
    recheck: impl FnOnce() -> Result<(), RoutineStoreError>,
) -> Result<(RoutineRunAdmitResult, bool), RoutineStoreError> {
    use operational::clearance_pending::TransactionClearance;
    let (result, no_effect) =
        operational::admit_marked_manual(pool, run, TransactionClearance::HostFreeFixture, recheck)
            .await?;
    Ok((result.fixture_ordinary(), no_effect))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn admit_marked_local_fixture(
    pool: &SqlitePool,
    request: &AutomaticAdmission,
    expires_at: DateTime<Utc>,
    recheck: impl FnOnce() -> Result<(), RoutineStoreError> + Send,
) -> Result<(AutomaticAdmitResult, bool, Option<AdmittedPropertyAction>), RoutineStoreError> {
    use operational::clearance_pending::TransactionClearance;
    let (result, no_effect, property) = admit_marked_local_automatic(
        pool,
        request,
        expires_at,
        TransactionClearance::HostFreeFixture,
        async || recheck(),
    )
    .await?;
    Ok((result.fixture_ordinary(), no_effect, property))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn prepare_marked_remote_fixture<
    F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
>(
    pool: &SqlitePool,
    request: &AutomaticAdmission,
    candidate: &RoutineClaimAttempt,
    recheck: impl FnOnce() -> F + Send,
) -> Result<(PrepareRemoteResult, bool), RoutineStoreError> {
    use operational::clearance_pending::TransactionClearance;
    let (result, no_effect) = remote_marked::prepare_marked_remote(
        pool,
        request,
        candidate,
        TransactionClearance::HostFreeFixture,
        recheck,
    )
    .await?;
    Ok((result.fixture_ordinary(), no_effect))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn fixture_clearance<'a>(
    request: &'a AutomaticAdmission,
    physical: &'a RoutinePhysicalBootBinding,
) -> operational::clearance_pending::MarkedAdmissionClearance<'a> {
    use operational::clearance_pending::{MarkedAdmissionClearance, RoutineClearanceSource};
    MarkedAdmissionClearance {
        source: RoutineClearanceSource {
            project_id: &request.admission.project_id,
            owner: &request.admission.owner,
            routine_id: request.routine_id(),
            runtime: request.admission.runtime,
            physical,
        },
        other: Default::default(),
        retained_unknown: false,
    }
}

const BEFORE: &str = "2026-12-05T08:45:00Z";
const DUE: &str = "2026-12-05T09:00:00Z";
const CLAIM: &str = "2026-12-05T09:00:01Z";
const LATER: &str = "2026-12-05T09:01:00Z";
const NEXT: &str = "2026-12-05T10:00:00Z";

fn physical_binding() -> RoutinePhysicalBootBinding {
    RoutinePhysicalBootBinding::new(
        "p-1-1".into(),
        "p-1-2".into(),
        "p-1-3".into(),
        "p-1-4".into(),
    )
    .unwrap()
}

fn runtime() -> RoutineExecutionOwner {
    RoutineExecutionOwner {
        machine_id: Uuid::new_v4(),
        instance_id: Uuid::new_v4(),
    }
}

fn schedule_state(checkpoint_at: &str, next_run_at: &str) -> RoutineScheduleState {
    RoutineScheduleState {
        definition_fingerprint: "fp".into(),
        checkpoint_at: checkpoint_at.into(),
        next_run_at: next_run_at.into(),
    }
}

#[test]
fn due_schedule_intent_only_selects_a_current_nominal_occurrence() {
    let mut definition = RoutineDefinition {
        name: Some("Schedule".into()),
        description: None,
        enabled: Some(true),
        trigger: RoutineTrigger::Schedule {
            cron: "0 * * * *".into(),
            time_basis: RoutineTimeBasis::Fixed {
                timezone: "UTC".into(),
            },
            missed_runs: MissedRuns::RunOnce,
        },
        action: RoutineAction::RunAgent {
            executor: "actor".into(),
        },
        body: "test".into(),
    };
    let expected = schedule_state("2026-12-05T07:59:00Z", "2026-12-05T08:00:00Z");
    let now = date("2026-12-05T09:30:00Z").unwrap();
    let (coordination, trigger) =
        AutomaticCoordination::due_schedule(&definition, "fp", &expected, now)
            .unwrap()
            .unwrap();
    assert_eq!(
        trigger,
        RoutineExecutionTrigger::Schedule {
            nominal_civil_time: "2026-12-05T09:00".into(),
            due_at: "2026-12-05T09:00:00Z".into(),
        }
    );
    assert_eq!(
        coordination,
        AutomaticCoordination::Schedule {
            expected: expected.clone(),
            next: schedule_state("2026-12-05T09:30:00Z", "2026-12-05T10:00:00Z"),
            discarded: Some(super::super::model::RoutineSkipRecord::new(
                date("2026-12-05T08:00:00Z").unwrap(),
                super::super::model::RoutineSkipReason::CoalescedSchedule,
            )),
        }
    );
    assert!(
        AutomaticCoordination::due_schedule(&definition, "new", &expected, now)
            .unwrap()
            .is_none()
    );
    assert!(
        AutomaticCoordination::due_schedule(
            &definition,
            "fp",
            &expected,
            date("2026-12-05T07:59:30Z").unwrap(),
        )
        .unwrap()
        .is_none()
    );
    let RoutineTrigger::Schedule { missed_runs, .. } = &mut definition.trigger else {
        unreachable!()
    };
    *missed_runs = MissedRuns::Skip;
    assert!(
        AutomaticCoordination::due_schedule(&definition, "fp", &expected, now)
            .unwrap()
            .is_none()
    );
    definition.enabled = Some(false);
    assert!(
        AutomaticCoordination::due_schedule(&definition, "fp", &expected, now)
            .unwrap()
            .is_none()
    );
}

fn schedule_request(
    repository: &str,
    run_id: &str,
    owner: RoutineExecutionOwner,
) -> AutomaticAdmission {
    let definition = RoutineDefinition {
        name: Some("Schedule".into()),
        description: None,
        enabled: Some(true),
        trigger: RoutineTrigger::Schedule {
            cron: "0 * * * *".into(),
            time_basis: RoutineTimeBasis::Fixed {
                timezone: "UTC".into(),
            },
            missed_runs: MissedRuns::RunOnce,
        },
        action: RoutineAction::RunAgent {
            executor: "actor".into(),
        },
        body: "Test".into(),
    };
    let admission = RoutineRunAdmission {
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
        trigger: RoutineExecutionTrigger::from(&ScheduleOccurrence {
            due_at: date(DUE).unwrap(),
            nominal_civil_time: "2026-12-05T09:00".into(),
        }),
        initiator: RoutineRunInitiator::Automatic {
            participant_id: Uuid::new_v4(),
        },
        runtime: owner,
        manual_request: None,
        boot_witness: None,
        execution_scope_id: None,
        property_owner_boot_witness: None,
    };
    AutomaticAdmission::new(
        repository,
        AutomaticCoordination::Schedule {
            expected: schedule_state(BEFORE, DUE),
            next: schedule_state(CLAIM, NEXT),
            discarded: None,
        },
        NewAdmittedRoutineRun {
            routine_run_id: run_id,
            routine_id: "routine",
            definition_fingerprint: "fp",
            definition: &definition,
            admission: &admission,
            operation_key: None,
            launch_id: Some(run_id),
            accepted_at: date(CLAIM).unwrap(),
        },
    )
    .unwrap()
}

fn event_request(
    repository: &str,
    run_id: &str,
    owner: RoutineExecutionOwner,
) -> AutomaticAdmission {
    let definition = RoutineDefinition {
        name: Some("Properties".into()),
        description: None,
        enabled: Some(true),
        trigger: RoutineTrigger::Event {
            event: CollectionEvent::ItemCreated,
            match_: None,
        },
        action: RoutineAction::UpdateProperties {
            target: RoutineActionTarget::TriggerItem,
            set: [("status".into(), serde_json::json!("done"))].into(),
        },
        body: String::new(),
    };
    let admission = RoutineRunAdmission {
        project_id: "project".into(),
        owner: RoutineOwnerDescriptor {
            kind: RoutineOwnerKind::Collection,
            space_id: "root".into(),
            owner_path: "tasks".into(),
        },
        executor: RoutineExecutionAgent::Runtime,
        trigger: RoutineExecutionTrigger::Event {
            event: CollectionEvent::ItemCreated,
            entry_path: "tasks/one.md".into(),
        },
        initiator: RoutineRunInitiator::Automatic {
            participant_id: Uuid::new_v4(),
        },
        runtime: owner,
        manual_request: None,
        boot_witness: None,
        execution_scope_id: None,
        property_owner_boot_witness: None,
    };
    AutomaticAdmission::new(
        repository,
        AutomaticCoordination::Event {
            queue_key: "queue".into(),
            event_key: "event".into(),
        },
        NewAdmittedRoutineRun {
            routine_run_id: run_id,
            routine_id: "routine",
            definition_fingerprint: "fp",
            definition: &definition,
            admission: &admission,
            operation_key: None,
            launch_id: None,
            accepted_at: date(CLAIM).unwrap(),
        },
    )
    .unwrap()
}

async fn pool(path: &Path) -> SqlitePool {
    storage::open_pool(path, false).await.unwrap().pool
}

async fn seed_schedule(pool: &SqlitePool) {
    operational::write_schedule_state(pool, ".", "routine", "fp", BEFORE, DUE)
        .await
        .unwrap();
}

fn coalesced_request(request: &mut AutomaticAdmission) -> RoutineScheduleState {
    let expected = schedule_state("2026-12-05T07:45:00Z", "2026-12-05T08:00:00Z");
    let (coordination, trigger) = AutomaticCoordination::due_schedule(
        &request.definition,
        &request.definition_fingerprint,
        &expected,
        date(CLAIM).unwrap(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(trigger, request.admission.trigger);
    request.coordination = coordination;
    expected
}

async fn seed_coalesced_request(db: &SqlitePool, request: &mut AutomaticAdmission) {
    let expected = coalesced_request(request);
    operational::write_schedule_state(
        db,
        request.owner_path(),
        request.routine_id(),
        &expected.definition_fingerprint,
        &expected.checkpoint_at,
        &expected.next_run_at,
    )
    .await
    .unwrap();
}

async fn seed_event(pool: &SqlitePool) {
    let payload = serde_json::json!({
        "repositoryPath": "/repo", "collectionPath": "tasks", "entryPath": "tasks/one.md",
        "eventType": "collection.entry_created", "observedAt": BEFORE, "sourceKind": "managed",
        "lineageDepth": 0
    });
    sqlx::query("INSERT INTO routine_event_queue (queue_key, event_key, owner_path, routine_id, definition_fingerprint, event_type, entry_path, payload_json, observed_at, state) VALUES ('queue', 'event', 'tasks', 'routine', 'fp', 'collection.entry_created', 'tasks/one.md', ?, ?, 'pending')")
        .bind(payload.to_string()).bind(BEFORE).execute(pool).await.unwrap();
}

async fn current_schedule(pool: &SqlitePool) -> RoutineScheduleState {
    operational::schedule_state(pool, ".", "routine")
        .await
        .unwrap()
        .unwrap()
}

async fn event_state(pool: &SqlitePool) -> (String, Option<String>) {
    let row = sqlx::query("SELECT state, json_extract(payload_json, '$.executionRunId') AS execution FROM routine_event_queue WHERE queue_key = 'queue'")
        .fetch_one(pool).await.unwrap();
    (row.get("state"), row.get("execution"))
}

async fn run_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM routine_runs")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn local_claim_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM routine_automatic_leases")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn local_schedule_claim_record_checkpoint_atomic_and_one_action_permission_after_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let a = pool(&path).await;
    seed_schedule(&a).await;
    let b = pool(&path).await;
    let owner = runtime();
    let first = schedule_request("local-repo", "first", owner);
    let second = schedule_request("local-repo", "second", owner);
    assert_eq!(
        first.run_key(),
        scheduled_run_key("local-repo", "routine", "fixed:UTC", "2026-12-05T09:00")
    );
    let (one, two) = tokio::join!(
        admit_local_automatic(&a, &first, date(LATER).unwrap()),
        admit_local_automatic(&b, &second, date(LATER).unwrap())
    );
    let results = [one.unwrap(), two.unwrap()];
    let winner = results
        .iter()
        .find_map(|r| match r {
            AutomaticAdmitResult::Admitted(r) => Some(r),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, AutomaticAdmitResult::Admitted(_)))
            .count(),
        1
    );
    assert!(results.contains(&AutomaticAdmitResult::Consumed));
    assert_eq!(run_count(&b).await, 1);
    assert_eq!(local_claim_count(&b).await, 1);
    assert_eq!(current_schedule(&b).await, schedule_state(CLAIM, NEXT));
    a.close().await;
    b.close().await;
    let c = pool(&path).await;
    assert!(
        !permit_automatic_action(&c, &winner.routine_run_id, runtime())
            .await
            .unwrap()
    );
    let (first_permit, second_permit) = tokio::join!(
        permit_automatic_action(&c, &winner.routine_run_id, owner),
        permit_automatic_action(&c, &winner.routine_run_id, owner)
    );
    assert_ne!(first_permit.unwrap(), second_permit.unwrap());
    // A committed permission is not evidence that execution actually began;
    // recovery may not repeat or settle until the separate termination gate.
    assert_eq!(
        recover_automatic_before_action(
            &c,
            &winner.routine_run_id,
            EndedRoutineOwner { owner },
            date(LATER).unwrap()
        )
        .await
        .unwrap(),
        AutomaticRecoveryResult::RequiresExecutionEvidence
    );
    let run = operational::read_run_by_id(&c, &winner.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert!(run.terminal_status.is_none());
    assert_eq!(
        admit_local_automatic(&c, &second, date(NEXT).unwrap())
            .await
            .unwrap(),
        AutomaticAdmitResult::Consumed
    );
}

#[tokio::test]
async fn local_event_transaction_rollback_and_failed_before_action_are_not_replayed() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let db = pool(&path).await;
    seed_event(&db).await;
    let owner = runtime();
    let req = event_request("repo", "property", owner);
    // Failure after the local claim + run insert but before activating the
    // queue must roll back all three rows, not leave a consumed lease.
    sqlx::query("CREATE TRIGGER fail_activation BEFORE UPDATE OF state ON routine_event_queue WHEN NEW.state='active' BEGIN SELECT RAISE(ABORT, 'fixture crash boundary'); END")
        .execute(&db).await.unwrap();
    assert!(
        admit_local_automatic(&db, &req, date(LATER).unwrap())
            .await
            .is_err()
    );
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(local_claim_count(&db).await, 0);
    assert_eq!(event_state(&db).await, ("pending".into(), None));
    sqlx::query("DROP TRIGGER fail_activation")
        .execute(&db)
        .await
        .unwrap();
    let AutomaticAdmitResult::Admitted(record) =
        admit_local_automatic(&db, &req, date(LATER).unwrap())
            .await
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(record.launch, RoutineRunLaunch::Runtime);
    assert!(record.source_session_id.is_none());
    assert!(record.agent_session_id.is_empty());
    assert_eq!(
        event_state(&db).await,
        ("active".into(), Some("property".into()))
    );
    assert_eq!(
        operational::change_admitted_run(
            &db,
            "property",
            owner,
            date(LATER).unwrap(),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Done,
                reason: None,
                detail: None,
                refusal: None
            }
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    db.close().await;
    let db = pool(&path).await;
    assert_eq!(
        recover_automatic_before_action(
            &db,
            "property",
            EndedRoutineOwner { owner },
            date(LATER).unwrap()
        )
        .await
        .unwrap(),
        AutomaticRecoveryResult::FailedBeforeAction
    );
    let record = operational::read_run_by_id(&db, "property")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert_eq!(
        record.reason_code,
        Some(RoutineRunReasonCode::DispatchFailed)
    );
    assert_eq!(
        event_state(&db).await,
        ("failed".into(), Some("property".into()))
    );
    assert_eq!(
        recover_automatic_before_action(
            &db,
            "property",
            EndedRoutineOwner { owner },
            date(NEXT).unwrap()
        )
        .await
        .unwrap(),
        AutomaticRecoveryResult::AlreadySettled
    );
    assert_eq!(
        operational::read_run_by_id(&db, "property")
            .await
            .unwrap()
            .unwrap(),
        record
    );
    assert!(
        !permit_automatic_action(&db, "property", owner)
            .await
            .unwrap()
    );
    assert_eq!(
        admit_local_automatic(
            &db,
            &event_request("repo", "retry", runtime()),
            date(NEXT).unwrap()
        )
        .await
        .unwrap(),
        AutomaticAdmitResult::Consumed
    );
}

#[tokio::test]
async fn local_won_admission_coalesces_only_discarded_slot_in_the_claim_transaction() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let db = pool(&path).await;
    let mut request = schedule_request("repo", "coalesced", runtime());
    seed_coalesced_request(&db, &mut request).await;
    let expected = current_schedule(&db).await;
    sqlx::query("CREATE TRIGGER fail_skip BEFORE INSERT ON routine_latest_skip BEGIN SELECT RAISE(ABORT, 'fixture crash boundary'); END")
        .execute(&db).await.unwrap();
    assert!(
        admit_local_automatic(&db, &request, date(NEXT).unwrap())
            .await
            .is_err()
    );
    assert_eq!(current_schedule(&db).await, expected);
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(local_claim_count(&db).await, 0);
    assert_eq!(
        operational::latest_confirmed_skip(&db, request.owner_path(), request.routine_id())
            .await
            .unwrap(),
        None
    );
    sqlx::query("DROP TRIGGER fail_skip")
        .execute(&db)
        .await
        .unwrap();
    assert!(matches!(
        admit_local_automatic(&db, &request, date(NEXT).unwrap())
            .await
            .unwrap(),
        AutomaticAdmitResult::Admitted(_)
    ));
    let skip = RoutineSkipRecord::new(
        date("2026-12-05T08:00:00Z").unwrap(),
        RoutineSkipReason::CoalescedSchedule,
    );
    assert_eq!(
        operational::latest_confirmed_skip(&db, request.owner_path(), request.routine_id())
            .await
            .unwrap(),
        Some(skip.clone())
    );
    assert_eq!(run_count(&db).await, 1);
    db.close().await;
    let db = pool(&path).await;
    assert_eq!(current_schedule(&db).await, schedule_state(CLAIM, NEXT));
    assert_eq!(
        operational::latest_confirmed_skip(&db, request.owner_path(), request.routine_id())
            .await
            .unwrap(),
        Some(skip)
    );
    assert_eq!(run_count(&db).await, 1);
}

#[tokio::test]
async fn legacy_expired_local_lease_consumes_key_without_inventing_run_or_skip() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let db = pool(&path).await;
    // Leave a valid old schema without the additive journal. The schema
    // version and portable key are not changed by opening it again.
    sqlx::query("DROP TABLE routine_automatic_admissions")
        .execute(&db)
        .await
        .unwrap();
    seed_schedule(&db).await;
    let mut req = schedule_request("repo", "old-claim", runtime());
    seed_coalesced_request(&db, &mut req).await;
    operational::claim_local_run(&db, req.run_key(), req.routine_id(), BEFORE, DUE)
        .await
        .unwrap();
    db.close().await;
    let db = pool(&path).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
            .fetch_one(&db)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        admit_local_automatic(&db, &req, date(NEXT).unwrap())
            .await
            .unwrap(),
        AutomaticAdmitResult::Consumed
    );
    assert_eq!(current_schedule(&db).await, schedule_state(CLAIM, NEXT));
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(local_claim_count(&db).await, 1);
    assert_eq!(
        operational::latest_confirmed_skip(&db, req.owner_path(), req.routine_id())
            .await
            .unwrap(),
        None
    );
}

struct Remote {
    _temp: tempfile::TempDir,
    cli: GitCli,
    first: PathBuf,
    second: PathBuf,
    bare: PathBuf,
    first_state: RepositoryAccessState,
    second_state: RepositoryAccessState,
    first_store: PathBuf,
    second_store: PathBuf,
    first_access: RepositoryAccessSnapshot,
    second_access: RepositoryAccessSnapshot,
}

async fn git(cli: &GitCli, path: &Path, args: &[&str]) -> String {
    let output = cli.exec(path, args).await.unwrap();
    assert_eq!(output.exit_code, 0, "{args:?}: {}", output.stderr);
    output.stdout.trim().to_owned()
}

impl Remote {
    async fn new(shared_installation: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let cli = GitCli::detect().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let bare = temp.path().join("remote.git");
        for path in [&first, &second, &bare] {
            std::fs::create_dir_all(path).unwrap();
        }
        git(&cli, &bare, &["init", "--bare"]).await;
        for path in [&first, &second] {
            git(&cli, path, &["init"]).await;
            git(
                &cli,
                path,
                &["remote", "add", "origin", bare.to_str().unwrap()],
            )
            .await;
        }
        let first_store = temp.path().join("access-first.json");
        let second_store = if shared_installation {
            first_store.clone()
        } else {
            temp.path().join("access-second.json")
        };
        let first_state = RepositoryAccessState::new();
        let second_state = RepositoryAccessState::new();
        let first_access = first_state
            .verify(&cli, &first, &first_store)
            .await
            .unwrap();
        let second_access = second_state
            .verify(&cli, &second, &second_store)
            .await
            .unwrap();
        Self {
            _temp: temp,
            cli,
            first,
            second,
            bare,
            first_state,
            second_state,
            first_store,
            second_store,
            first_access,
            second_access,
        }
    }

    async fn repo_id(&self) -> String {
        self.first_state
            .routine_repository_id(&self.cli, &self.first, &self.first_access)
            .await
            .unwrap()
            .unwrap()
    }

    async fn prepare(
        &self,
        db: &SqlitePool,
        request: &AutomaticAdmission,
        first: bool,
    ) -> RoutineClaimAttempt {
        let (state, dir, store, snapshot) = if first {
            (
                &self.first_state,
                &self.first,
                &self.first_store,
                &self.first_access,
            )
        } else {
            (
                &self.second_state,
                &self.second,
                &self.second_store,
                &self.second_access,
            )
        };
        let attempt = state
            .prepare_routine_claim(
                &self.cli,
                dir,
                store,
                snapshot,
                request.routine_id(),
                request.run_key(),
                request.definition_fingerprint(),
                date(CLAIM).unwrap().timestamp(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            prepare_remote_automatic(db, request, &attempt)
                .await
                .unwrap(),
            PrepareRemoteResult::Prepared
        ));
        attempt
    }

    async fn claim(&self, permit: RoutineClaimPermit, first: bool) -> RoutineClaimObservation {
        let (state, dir, store, snapshot) = if first {
            (
                &self.first_state,
                &self.first,
                &self.first_store,
                &self.first_access,
            )
        } else {
            (
                &self.second_state,
                &self.second,
                &self.second_store,
                &self.second_access,
            )
        };
        state
            .claim_routine_attempt(&self.cli, dir, store, snapshot, permit)
            .await
            .unwrap()
    }

    async fn observe(&self, attempt: &RoutineClaimAttempt, first: bool) -> RoutineClaimObservation {
        let (state, dir) = if first {
            (&self.first_state, &self.first)
        } else {
            (&self.second_state, &self.second)
        };
        state
            .observe_routine_claim(&self.cli, dir, attempt)
            .await
            .unwrap()
    }

    fn db_path(&self, name: &str) -> PathBuf {
        self._temp.path().join(name)
    }
}

fn proof(observation: RoutineClaimObservation) -> RoutineClaimProof {
    match observation {
        RoutineClaimObservation::Proven(proof) => *proof,
        other => panic!("claim not proven: {other:?}"),
    }
}

#[tokio::test]
async fn shared_claim_competes_exactly_even_for_two_clones_of_one_installation_and_retains_history()
{
    for shared_installation in [true, false] {
        let remote = Remote::new(shared_installation).await;
        let first_db = pool(&remote.db_path("first.db")).await;
        let second_db = pool(&remote.db_path("second.db")).await;
        seed_schedule(&first_db).await;
        seed_schedule(&second_db).await;
        let repo = remote.repo_id().await;
        let mut one = schedule_request(&repo, "first-run", runtime());
        let mut two = schedule_request(&repo, "second-run", runtime());
        seed_coalesced_request(&first_db, &mut one).await;
        seed_coalesced_request(&second_db, &mut two).await;
        // Synthetic native evidence stays in each local automatic intent and
        // durable run; it is not part of the shared Git claim.
        for (index, request) in [&mut one, &mut two].into_iter().enumerate() {
            let scope = RoutineBootScope {
                project_id: request.admission.project_id.clone(),
                owner: request.admission.owner.clone(),
                runtime: request.admission.runtime,
                routine_id: request.routine_id.clone(),
                routine_run_id: request.routine_run_id.clone(),
                launch_id: request.launch_id.clone().unwrap(),
            };
            let observe = if index == 0 {
                LocalBootObservation::from_macos_read
            } else {
                LocalBootObservation::from_linux_read
            };
            let observation = observe(scope.runtime.machine_id, Uuid::new_v4()).unwrap();
            request.admission.boot_witness = RoutineBootWitness::new(scope, observation);
            assert!(request.admission.boot_witness.is_some());
        }
        let attempt_one = remote.prepare(&first_db, &one, true).await;
        let attempt_two = remote.prepare(&second_db, &two, false).await;
        assert_ne!(attempt_one.attempt_id(), attempt_two.attempt_id());
        assert_eq!(attempt_one.claimed_at(), attempt_two.claimed_at());
        let permit_one = permit_remote_cas(&first_db, &attempt_one, one.admission.runtime)
            .await
            .unwrap()
            .unwrap();
        let permit_two = permit_remote_cas(&second_db, &attempt_two, two.admission.runtime)
            .await
            .unwrap()
            .unwrap();
        let (first, second) = tokio::join!(
            remote.claim(permit_one, true),
            remote.claim(permit_two, false)
        );
        // A push failure can be ambiguous, but a fresh observation must
        // identify exactly one candidate winner in the retained history.
        assert!(
            matches!(first, RoutineClaimObservation::Proven(_))
                || matches!(second, RoutineClaimObservation::Proven(_))
        );
        let prior_one = proof(remote.observe(&attempt_one, true).await);
        let prior_two = proof(remote.observe(&attempt_two, false).await);
        assert_ne!(prior_one.won(), prior_two.won());
        assert_eq!(prior_one.claimed_by(), prior_two.claimed_by());
        // Both stores still contain only intents (simulated response loss).
        assert_eq!(run_count(&first_db).await + run_count(&second_db).await, 0);
        first_db.close().await;
        second_db.close().await;
        // A different later accepted slot moves the ref head; the legacy
        // public writer/parser still sees the version-1 claim and parents.
        let later = remote
            .first_state
            .claim_routine(
                &remote.cli,
                &remote.first,
                &remote.first_store,
                &remote.first_access,
                "routine",
                "later-slot",
                "fp",
                date(LATER).unwrap().timestamp(),
            )
            .await
            .unwrap();
        assert!(matches!(later, RoutineClaimResult::Claimed { .. }));
        let reference = git(
            &remote.cli,
            &remote.bare,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/svode/routines/",
            ],
        )
        .await;
        let old_message = git(
            &remote.cli,
            &remote.bare,
            &["log", "-1", "--format=%B", &format!("{reference}^")],
        )
        .await;
        let old_parser = old_message
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(old_parser.get("version"), Some(&"1"));
        assert_eq!(old_parser.get("run-key"), Some(&one.run_key()));
        assert_eq!(old_parser.get("definition-hash"), Some(&"fp"));
        assert_eq!(old_parser.get("claimed-by"), Some(&prior_one.claimed_by()));
        assert_eq!(
            old_parser
                .get("claimed-at")
                .unwrap()
                .parse::<i64>()
                .unwrap(),
            attempt_one.claimed_at()
        );
        assert_eq!(old_parser.len(), 6);
        assert!(old_parser.contains_key("attempt-id"));
        assert_eq!(
            git(
                &remote.cli,
                &remote.bare,
                &["rev-list", "--count", &reference]
            )
            .await,
            "2"
        );
        // A new owner can recover only the proven candidate and never
        // dispatch its action. The losing store gets only coordination.
        let a = pool(&remote.db_path("first.db")).await;
        let b = pool(&remote.db_path("second.db")).await;
        for (db, request, attempt, first, original_proof) in [
            (&a, &one, &attempt_one, true, prior_one),
            (&b, &two, &attempt_two, false, prior_two),
        ] {
            let after_head = proof(remote.observe(attempt, first).await);
            assert_eq!(after_head, original_proof);
            let result = resolve_remote_automatic(
                db,
                &after_head,
                RemoteClaimResolver::Recovery(EndedRoutineOwner {
                    owner: request.admission.runtime,
                }),
                date(LATER).unwrap(),
            )
            .await
            .unwrap();
            if after_head.won() {
                let AutomaticAdmitResult::Admitted(run) = result else {
                    panic!()
                };
                assert_eq!(run.terminal_status, Some(RoutineRunTerminalStatus::Failed));
                assert_eq!(run.reason_code, Some(RoutineRunReasonCode::DispatchFailed));
                assert_eq!(
                    run.admission.as_ref().unwrap().boot_witness,
                    request.admission.boot_witness
                );
                assert!(
                    !permit_automatic_action(db, &run.routine_run_id, request.admission.runtime)
                        .await
                        .unwrap()
                );
                assert_eq!(run_count(db).await, 1);
            } else {
                assert_eq!(result, AutomaticAdmitResult::Consumed);
                assert_eq!(run_count(db).await, 0);
            }
            assert_eq!(current_schedule(db).await, schedule_state(CLAIM, NEXT));
            let skip =
                operational::latest_confirmed_skip(db, request.owner_path(), request.routine_id())
                    .await
                    .unwrap();
            assert_eq!(
                skip,
                after_head.won().then(|| RoutineSkipRecord::new(
                    date("2026-12-05T08:00:00Z").unwrap(),
                    RoutineSkipReason::CoalescedSchedule
                ))
            );
            assert_eq!(
                resolve_remote_automatic(
                    db,
                    &after_head,
                    RemoteClaimResolver::Recovery(EndedRoutineOwner {
                        owner: request.admission.runtime
                    }),
                    date(NEXT).unwrap()
                )
                .await
                .unwrap(),
                AutomaticAdmitResult::Consumed
            );
        }
        assert_eq!(run_count(&a).await + run_count(&b).await, 1);
    }
}

#[tokio::test]
async fn remote_prepared_and_unknown_intent_never_allow_action_or_new_claim() {
    let remote = Remote::new(false).await;
    let path = remote.db_path("unknown.db");
    let db = pool(&path).await;
    seed_event(&db).await;
    let request = event_request(&remote.repo_id().await, "property", runtime());
    let attempt = remote.prepare(&db, &request, true).await;
    assert!(!pending_remote_claims(&db).await.unwrap()[0].may_have_submitted);
    assert!(
        recover_unsubmitted_claim(
            &db,
            &attempt,
            EndedRoutineOwner {
                owner: request.admission.runtime
            }
        )
        .await
        .unwrap()
    );
    assert_eq!(event_state(&db).await, ("pending".into(), None));
    assert_eq!(run_count(&db).await, 0);
    let attempt = remote.prepare(&db, &request, true).await;
    let permit = permit_remote_cas(&db, &attempt, request.admission.runtime)
        .await
        .unwrap()
        .unwrap();
    // Crash before or during the external CAS: no permission to replay; the
    // absence of visible history is inconclusive.
    drop(permit);
    db.close().await;
    let db = pool(&path).await;
    let pending = pending_remote_claims(&db).await.unwrap();
    assert_eq!(pending[0].candidate, attempt);
    assert!(pending[0].may_have_submitted);
    assert!(matches!(
        remote.observe(&attempt, true).await,
        RoutineClaimObservation::Unresolved(_)
    ));
    assert!(
        !recover_unsubmitted_claim(
            &db,
            &attempt,
            EndedRoutineOwner {
                owner: request.admission.runtime
            }
        )
        .await
        .unwrap()
    );
    assert!(
        permit_remote_cas(&db, &attempt, request.admission.runtime)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !permit_automatic_action(&db, "property", request.admission.runtime)
            .await
            .unwrap()
    );
    assert_eq!(
        admit_local_automatic(&db, &request, date(NEXT).unwrap())
            .await
            .unwrap(),
        AutomaticAdmitResult::Blocked
    );
    assert!(matches!(
        prepare_remote_automatic(&db, &request, &attempt)
            .await
            .unwrap(),
        PrepareRemoteResult::Pending
    ));
    assert!(
        operational::admit_run(&db, request.run().unwrap())
            .await
            .is_err()
    );
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(event_state(&db).await, ("pending".into(), None));
}

#[tokio::test]
async fn remote_won_property_claim_recovers_after_sql_rollback_and_preserves_event_identity() {
    let remote = Remote::new(false).await;
    let path = remote.db_path("rollback.db");
    let db = pool(&path).await;
    seed_event(&db).await;
    let request = event_request(&remote.repo_id().await, "property", runtime());
    let attempt = remote.prepare(&db, &request, true).await;
    let permit = permit_remote_cas(&db, &attempt, request.admission.runtime)
        .await
        .unwrap()
        .unwrap();
    let won = proof(remote.claim(permit, true).await);
    assert!(won.won());
    sqlx::query("CREATE TRIGGER fail_admission BEFORE INSERT ON routine_runs BEGIN SELECT RAISE(ABORT, 'fixture crash boundary'); END")
        .execute(&db).await.unwrap();
    assert!(
        resolve_remote_automatic(
            &db,
            &won,
            RemoteClaimResolver::AdmittingOwner(request.admission.runtime),
            date(LATER).unwrap()
        )
        .await
        .is_err()
    );
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(event_state(&db).await, ("pending".into(), None));
    assert_eq!(pending_remote_claims(&db).await.unwrap().len(), 1);
    assert!(
        operational::latest_remote_claim(&db, "tasks", "routine")
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query("DROP TRIGGER fail_admission")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
    let reopened = pool(&path).await;
    let won = proof(remote.observe(&attempt, true).await);
    let AutomaticAdmitResult::Admitted(record) = resolve_remote_automatic(
        &reopened,
        &won,
        RemoteClaimResolver::Recovery(EndedRoutineOwner {
            owner: request.admission.runtime,
        }),
        date(LATER).unwrap(),
    )
    .await
    .unwrap() else {
        panic!()
    };
    assert_eq!(
        record.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert_eq!(record.launch, RoutineRunLaunch::Runtime);
    assert_eq!(record.admission.unwrap().trigger, request.admission.trigger);
    assert_eq!(
        event_state(&reopened).await,
        ("failed".into(), Some("property".into()))
    );
    assert_eq!(run_count(&reopened).await, 1);
    assert!(
        !permit_automatic_action(&reopened, "property", request.admission.runtime)
            .await
            .unwrap()
    );
    assert!(pending_remote_claims(&reopened).await.unwrap().is_empty());
}

#[tokio::test]
async fn remote_owner_can_admit_property_once_and_settle_with_exact_queue() {
    let remote = Remote::new(false).await;
    let db = pool(&remote.db_path("property.db")).await;
    seed_event(&db).await;
    let owner = runtime();
    let request = event_request(&remote.repo_id().await, "property", owner);
    let attempt = remote.prepare(&db, &request, true).await;
    let permit = permit_remote_cas(&db, &attempt, owner)
        .await
        .unwrap()
        .unwrap();
    let won = proof(remote.claim(permit, true).await);
    assert!(won.won());
    assert!(
        resolve_remote_automatic(
            &db,
            &won,
            RemoteClaimResolver::AdmittingOwner(runtime()),
            date(LATER).unwrap()
        )
        .await
        .is_err()
    );
    let AutomaticAdmitResult::Admitted(record) = resolve_remote_automatic(
        &db,
        &won,
        RemoteClaimResolver::AdmittingOwner(owner),
        date(LATER).unwrap(),
    )
    .await
    .unwrap() else {
        panic!()
    };
    assert!(record.terminal_status.is_none());
    assert_eq!(record.launch, RoutineRunLaunch::Runtime);
    assert_eq!(
        event_state(&db).await,
        ("active".into(), Some("property".into()))
    );
    // If the retained journal points to a different owner, fail closed
    // rather than treating a valid run ID as proof of its claim scope.
    sqlx::query("UPDATE routine_automatic_admissions SET owner_path='wrong' WHERE routine_run_id='property'")
        .execute(&db).await.unwrap();
    assert!(
        permit_automatic_action(&db, "property", owner)
            .await
            .is_err()
    );
    sqlx::query("UPDATE routine_automatic_admissions SET owner_path='tasks' WHERE routine_run_id='property'")
        .execute(&db).await.unwrap();
    // If an external change removed the active queue association, even the
    // exact original writer may not receive a new action permission.
    sqlx::query("UPDATE routine_event_queue SET state='pending'")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        permit_automatic_action(&db, "property", owner)
            .await
            .is_err()
    );
    sqlx::query("UPDATE routine_event_queue SET state='active'")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        permit_automatic_action(&db, "property", owner)
            .await
            .unwrap()
    );
    assert!(
        !permit_automatic_action(&db, "property", owner)
            .await
            .unwrap()
    );
    assert_eq!(
        recover_automatic_before_action(
            &db,
            "property",
            EndedRoutineOwner { owner },
            date(LATER).unwrap()
        )
        .await
        .unwrap(),
        AutomaticRecoveryResult::RequiresExecutionEvidence
    );
    assert_eq!(
        operational::change_admitted_run(
            &db,
            "property",
            owner,
            date(LATER).unwrap(),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Done,
                reason: None,
                detail: None,
                refusal: None
            }
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert_eq!(
        event_state(&db).await,
        ("completed".into(), Some("property".into()))
    );
    assert_eq!(
        resolve_remote_automatic(
            &db,
            &won,
            RemoteClaimResolver::AdmittingOwner(owner),
            date(NEXT).unwrap()
        )
        .await
        .unwrap(),
        AutomaticAdmitResult::Consumed
    );
    assert_eq!(run_count(&db).await, 1);
}

#[tokio::test]
async fn unavailable_or_unreadable_remote_history_does_not_resolve_or_reclaim() {
    let remote = Remote::new(false).await;
    let db = pool(&remote.db_path("history.db")).await;
    seed_event(&db).await;
    let request = event_request(&remote.repo_id().await, "property", runtime());
    let attempt = remote.prepare(&db, &request, true).await;
    let permit = permit_remote_cas(&db, &attempt, request.admission.runtime)
        .await
        .unwrap()
        .unwrap();
    let winner = proof(remote.claim(permit, true).await);
    assert!(winner.won());
    let unavailable = remote.db_path("unavailable.git");
    std::fs::rename(&remote.bare, &unavailable).unwrap();
    assert!(matches!(
        remote.observe(&attempt, true).await,
        RoutineClaimObservation::Unresolved(_)
    ));
    std::fs::rename(&unavailable, &remote.bare).unwrap();
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(event_state(&db).await, ("pending".into(), None));
    assert_eq!(pending_remote_claims(&db).await.unwrap().len(), 1);
    assert_eq!(
        remote.observe(&attempt, true).await,
        RoutineClaimObservation::Proven(Box::new(winner.clone()))
    );

    let reference = git(
        &remote.cli,
        &remote.bare,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/svode/routines/",
        ],
    )
    .await;
    let head = git(&remote.cli, &remote.bare, &["rev-parse", &reference]).await;
    let tree = git(
        &remote.cli,
        &remote.bare,
        &["rev-parse", &format!("{head}^{{tree}}")],
    )
    .await;
    let malformed = git(
        &remote.cli,
        &remote.bare,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit-tree",
            &tree,
            "-p",
            &head,
            "-m",
            "not a Routine claim",
        ],
    )
    .await;
    git(
        &remote.cli,
        &remote.bare,
        &["update-ref", &reference, &malformed, &head],
    )
    .await;
    // An unreadable retained chain must never be considered an empty history
    // allowing a new CAS, even when an exact older winner is present.
    assert!(matches!(
        remote.observe(&attempt, true).await,
        RoutineClaimObservation::Unresolved(_)
    ));
    let result = remote
        .first_state
        .claim_routine(
            &remote.cli,
            &remote.first,
            &remote.first_store,
            &remote.first_access,
            "routine",
            "another-slot",
            "fp",
            date(LATER).unwrap().timestamp(),
        )
        .await
        .unwrap();
    assert!(matches!(result, RoutineClaimResult::Unavailable { .. }));
    assert_eq!(
        git(&remote.cli, &remote.bare, &["rev-parse", &reference]).await,
        malformed
    );
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(event_state(&db).await, ("pending".into(), None));
    assert_eq!(pending_remote_claims(&db).await.unwrap().len(), 1);
}

#[tokio::test]
async fn legacy_remote_winner_with_identical_installation_and_time_is_not_our_attempt() {
    let remote = Remote::new(true).await;
    let db = pool(&remote.db_path("legacy.db")).await;
    seed_schedule(&db).await;
    let request = schedule_request(&remote.repo_id().await, "new-attempt", runtime());
    let attempt = remote.prepare(&db, &request, true).await;
    assert!(matches!(
        remote
            .second_state
            .claim_routine(
                &remote.cli,
                &remote.second,
                &remote.second_store,
                &remote.second_access,
                "routine",
                request.run_key(),
                request.definition_fingerprint(),
                attempt.claimed_at()
            )
            .await
            .unwrap(),
        RoutineClaimResult::Claimed { .. }
    ));
    let permit = permit_remote_cas(&db, &attempt, request.admission.runtime)
        .await
        .unwrap()
        .unwrap();
    let observed = proof(remote.claim(permit, true).await);
    assert!(!observed.won());
    assert_eq!(observed.claimed_at(), attempt.claimed_at());
    assert_eq!(
        resolve_remote_automatic(
            &db,
            &observed,
            RemoteClaimResolver::AdmittingOwner(request.admission.runtime),
            date(LATER).unwrap()
        )
        .await
        .unwrap(),
        AutomaticAdmitResult::Consumed
    );
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(current_schedule(&db).await, schedule_state(CLAIM, NEXT));
    assert!(pending_remote_claims(&db).await.unwrap().is_empty());
}

fn attach_boot_witness(
    request: &mut AutomaticAdmission,
) -> (RoutineBootScope, LocalBootObservation) {
    let scope = RoutineBootScope {
        project_id: request.admission.project_id.clone(),
        owner: request.admission.owner.clone(),
        runtime: request.admission.runtime,
        routine_id: request.routine_id.clone(),
        routine_run_id: request.routine_run_id.clone(),
        launch_id: request.launch_id.clone().unwrap(),
    };
    let boot =
        LocalBootObservation::from_linux_read(scope.runtime.machine_id, Uuid::new_v4()).unwrap();
    request.admission.boot_witness =
        Some(RoutineBootWitness::new_bound(scope.clone(), boot, physical_binding()).unwrap());
    let changed =
        LocalBootObservation::from_linux_read(scope.runtime.machine_id, Uuid::new_v4()).unwrap();
    (scope, changed)
}

#[tokio::test]
async fn boot_recovery_keeps_automatic_pre_action_failure_and_requires_its_journal() {
    let temp = tempfile::tempdir().unwrap();
    let db = pool(&temp.path().join("pre-action.db")).await;
    let owner = runtime();
    let mut request = schedule_request("repo", "scheduled", owner);
    let (scope, changed) = attach_boot_witness(&mut request);
    seed_schedule(&db).await;
    let AutomaticAdmitResult::Admitted(admitted) =
        admit_local_automatic(&db, &request, date(NEXT).unwrap())
            .await
            .unwrap()
    else {
        panic!()
    };
    // Positive boot evidence cannot turn a failure before action into an
    // interrupted execution. Nothing in this path grants action permission.
    assert_eq!(
        operational::recover_admitted_run_after_boot(
            &db,
            &scope,
            &physical_binding(),
            Some(changed),
            date(LATER).unwrap(),
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        operational::read_run_by_id(&db, "scheduled").await.unwrap(),
        Some(*admitted)
    );
    assert_eq!(
        recover_automatic_before_action(
            &db,
            "scheduled",
            EndedRoutineOwner { owner },
            date(LATER).unwrap(),
        )
        .await
        .unwrap(),
        AutomaticRecoveryResult::FailedBeforeAction
    );
    let failed = operational::read_run_by_id(&db, "scheduled")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        failed.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert_eq!(
        failed.reason_code,
        Some(RoutineRunReasonCode::DispatchFailed)
    );
    assert_eq!(
        operational::recover_admitted_run_after_boot(
            &db,
            &scope,
            &physical_binding(),
            Some(changed),
            date(NEXT).unwrap(),
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        operational::read_run_by_id(&db, "scheduled").await.unwrap(),
        Some(failed)
    );
    assert_eq!(current_schedule(&db).await, schedule_state(CLAIM, NEXT));
    assert_eq!(run_count(&db).await, 1);
    assert_eq!(local_claim_count(&db).await, 1);

    // A row by itself, without a corresponding automatic journal, cannot
    // be recovered as an execution whose action had permission. The normal
    // compatibility read path doesn't reconstruct the missing evidence.
    let missing = pool(&temp.path().join("missing-journal.db")).await;
    let RoutineRunAdmitResult::Admitted(record) =
        operational::admit_run(&missing, request.run().unwrap())
            .await
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        operational::recover_admitted_run_after_boot(
            &missing,
            &scope,
            &physical_binding(),
            Some(changed),
            date(LATER).unwrap(),
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        operational::read_run_by_id(&missing, "scheduled")
            .await
            .unwrap(),
        Some(record)
    );
}

#[tokio::test]
async fn boot_recovery_settles_permitted_automatic_event_atomically_and_never_replays() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let db = pool(&path).await;
    let owner = runtime();
    let mut request = event_request("repo", "agent", owner);
    request.definition.action = RoutineAction::RunAgent {
        executor: "actor".into(),
    };
    request.admission.executor = RoutineExecutionAgent::Agent {
        actor_id: "actor".into(),
        agent: Some("codex".into()),
    };
    request.launch_id = Some("agent".into());
    let (scope, changed) = attach_boot_witness(&mut request);
    seed_event(&db).await;
    let AutomaticAdmitResult::Admitted(admitted) =
        admit_local_automatic(&db, &request, date(NEXT).unwrap())
            .await
            .unwrap()
    else {
        panic!()
    };
    let admitted = *admitted;
    assert!(permit_automatic_action(&db, "agent", owner).await.unwrap());
    db.close().await;
    let db = pool(&path).await;
    assert_eq!(
        event_state(&db).await,
        ("active".into(), Some("agent".into()))
    );
    assert_eq!(
        recover_automatic_before_action(
            &db,
            "agent",
            EndedRoutineOwner { owner },
            date(LATER).unwrap(),
        )
        .await
        .unwrap(),
        AutomaticRecoveryResult::RequiresExecutionEvidence
    );
    // The exact permission must still refer to the run's active event.
    sqlx::query("UPDATE routine_event_queue SET state='completed' WHERE queue_key='queue'")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        operational::recover_admitted_run_after_boot(
            &db,
            &scope,
            &physical_binding(),
            Some(changed),
            date(LATER).unwrap()
        )
        .await
        .is_err()
    );
    assert_eq!(
        operational::read_run_by_id(&db, "agent").await.unwrap(),
        Some(admitted.clone())
    );
    sqlx::query("UPDATE routine_event_queue SET state='active' WHERE queue_key='queue'")
        .execute(&db)
        .await
        .unwrap();

    // Failure while settling the active event rolls back the interrupted
    // run too. A successful fresh recovery finishes both rows once.
    sqlx::query("CREATE TRIGGER fail_recovery BEFORE UPDATE OF state ON routine_event_queue WHEN NEW.state='failed' BEGIN SELECT RAISE(ABORT, 'fixture crash boundary'); END")
        .execute(&db).await.unwrap();
    assert!(
        operational::recover_admitted_run_after_boot(
            &db,
            &scope,
            &physical_binding(),
            Some(changed),
            date(LATER).unwrap(),
        )
        .await
        .is_err()
    );
    assert_eq!(
        operational::read_run_by_id(&db, "agent").await.unwrap(),
        Some(admitted.clone())
    );
    assert_eq!(
        event_state(&db).await,
        ("active".into(), Some("agent".into()))
    );
    sqlx::query("DROP TRIGGER fail_recovery")
        .execute(&db)
        .await
        .unwrap();
    let other = pool(&path).await;
    let physical = physical_binding();
    let (one, two) = tokio::join!(
        operational::recover_admitted_run_after_boot(
            &db,
            &scope,
            &physical,
            Some(changed),
            date(LATER).unwrap()
        ),
        operational::recover_admitted_run_after_boot(
            &other,
            &scope,
            &physical,
            Some(changed),
            date(LATER).unwrap()
        )
    );
    assert!(matches!(
        (one.unwrap(), two.unwrap()),
        (
            RoutineRunChangeResult::Applied,
            RoutineRunChangeResult::InvalidTransition
        ) | (
            RoutineRunChangeResult::InvalidTransition,
            RoutineRunChangeResult::Applied
        )
    ));
    let terminal = RoutineRunRecord {
        terminal_status: Some(RoutineRunTerminalStatus::Interrupted),
        reason_code: Some(RoutineRunReasonCode::OwnerLost),
        terminal_observed_at: Some(LATER.into()),
        updated_at: LATER.into(),
        session_status: None,
        ..admitted
    };
    assert_eq!(
        operational::read_run_by_id(&other, "agent").await.unwrap(),
        Some(terminal)
    );
    assert_eq!(
        event_state(&other).await,
        ("failed".into(), Some("agent".into()))
    );
    assert_eq!(
        recover_automatic_before_action(
            &other,
            "agent",
            EndedRoutineOwner { owner },
            date(NEXT).unwrap()
        )
        .await
        .unwrap(),
        AutomaticRecoveryResult::AlreadySettled
    );
    assert!(
        !permit_automatic_action(&other, "agent", owner)
            .await
            .unwrap()
    );
    assert_eq!(
        admit_local_automatic(&other, &request, date(NEXT).unwrap())
            .await
            .unwrap(),
        AutomaticAdmitResult::Consumed
    );
    assert_eq!(run_count(&other).await, 1);
    assert_eq!(local_claim_count(&other).await, 1);
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn terminal_scope_fences_local_and_remote_automatic_admission_until_exact_release() {
    use crate::process::execution_scope::ExecutionScopePlan;
    use std::ffi::OsStr;

    let remote = Remote::new(false).await;
    let path = remote.db_path("terminal-fence.db");
    let db = pool(&path).await;
    let repo = remote.repo_id().await;
    let owner = runtime();
    let mut request = event_request(&repo, "agent", owner);
    request.definition.action = RoutineAction::RunAgent {
        executor: "actor".into(),
    };
    request.admission.executor = RoutineExecutionAgent::Agent {
        actor_id: "actor".into(),
        agent: Some("codex".into()),
    };
    request.launch_id = Some("agent".into());
    let scope = RoutineBootScope {
        project_id: request.admission.project_id.clone(),
        owner: request.admission.owner.clone(),
        runtime: owner,
        routine_id: request.routine_id.clone(),
        routine_run_id: request.routine_run_id.clone(),
        launch_id: request.launch_id.clone().unwrap(),
    };
    let prior = LocalBootObservation::from_macos_read(owner.machine_id, Uuid::new_v4()).unwrap();
    let boot = RoutineBootWitness::new_bound(scope.clone(), prior, physical_binding()).unwrap();
    let plan = ExecutionScopePlan::new();
    request.admission.boot_witness = Some(boot.clone());
    request.admission.execution_scope_id = Some(plan.id());

    seed_event(&db).await;
    assert!(matches!(
        admit_local_automatic(&db, &request, date(NEXT).unwrap())
            .await
            .unwrap(),
        AutomaticAdmitResult::Admitted(_)
    ));
    assert!(permit_automatic_action(&db, "agent", owner).await.unwrap());
    let prepared = plan
        .command(
            OsStr::new("/bin/sh"),
            &["-c".into(), "read -r input".into()],
        )
        .prepare()
        .await
        .unwrap();
    let witness = prepared.witness().clone();
    assert_eq!(
        operational::bind_admitted_execution_scope(&db, &scope, &boot, &witness)
            .await
            .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let tree = prepared.activate().await.unwrap();
    for change in [
        RoutineRunChange::LinkSession {
            source_session_id: "native",
            agent_session_id: "codex:native",
        },
        RoutineRunChange::FirstPrompt,
    ] {
        assert_eq!(
            operational::change_admitted_run(&db, "agent", owner, date(LATER).unwrap(), change)
                .await
                .unwrap(),
            RoutineRunChangeResult::Applied
        );
    }
    assert_eq!(
        operational::record_admitted_run_protocol_outcome(
            &db,
            "agent",
            owner,
            date(LATER).unwrap(),
            operational::RoutineProtocolOutcome::Completed,
            "native",
            "codex:native",
            None,
            &witness
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert_eq!(
        event_state(&db).await,
        ("completed".into(), Some("agent".into()))
    );
    let terminal = operational::read_run_by_id(&db, "agent")
        .await
        .unwrap()
        .unwrap();
    assert!(terminal.has_unreleased_execution_scope());
    assert_eq!(
        terminal.terminal_status,
        Some(RoutineRunTerminalStatus::Done)
    );
    tree.kill().await;
    assert!(witness.confirmed_cessation().is_some());
    // A live scope observation does not edit the durable fence by itself.
    // Exercise the prior-owner recovery path without publishing that proof.

    // A later event is pending and otherwise current. Neither a local
    // lease nor a shared CAS intent may be created while the preceding
    // terminal outcome retains its scope fence.
    sqlx::query("INSERT INTO routine_event_queue (queue_key, event_key, owner_path, routine_id, definition_fingerprint, event_type, entry_path, property_key, payload_json, observed_at, state) SELECT 'next-queue', 'next-event', owner_path, routine_id, definition_fingerprint, event_type, entry_path, property_key, json_remove(payload_json, '$.executionRunId'), observed_at, 'pending' FROM routine_event_queue WHERE queue_key = 'queue'")
        .execute(&db).await.unwrap();
    let next = event_request(&repo, "next", owner);
    let next = AutomaticAdmission::new(
        &repo,
        AutomaticCoordination::Event {
            queue_key: "next-queue".into(),
            event_key: "next-event".into(),
        },
        next.run().unwrap(),
    )
    .unwrap();
    let attempt = remote
        .first_state
        .prepare_routine_claim(
            &remote.cli,
            &remote.first,
            &remote.first_store,
            &remote.first_access,
            next.routine_id(),
            next.run_key(),
            next.definition_fingerprint(),
            date(CLAIM).unwrap().timestamp(),
        )
        .await
        .unwrap()
        .unwrap();

    db.close().await;
    let db = pool(&path).await;
    assert_eq!(
        operational::read_run_by_id(&db, "agent").await.unwrap(),
        Some(terminal.clone())
    );
    assert_eq!(
        admit_local_automatic(&db, &request, date(NEXT).unwrap())
            .await
            .unwrap(),
        AutomaticAdmitResult::Consumed
    );
    assert_eq!(
        admit_local_automatic(&db, &next, date(NEXT).unwrap())
            .await
            .unwrap(),
        AutomaticAdmitResult::Blocked
    );
    assert!(matches!(
        prepare_remote_automatic(&db, &next, &attempt)
            .await
            .unwrap(),
        PrepareRemoteResult::Blocked
    ));
    assert!(pending_remote_claims(&db).await.unwrap().is_empty());
    assert_eq!(run_count(&db).await, 1);
    assert_eq!(local_claim_count(&db).await, 1);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM routine_event_queue WHERE queue_key = 'next-queue'"
        )
        .fetch_one(&db)
        .await
        .unwrap(),
        "pending"
    );

    // A persisted intent prepared by the old v1 writer could coexist
    // with the terminal scope before this schema recognized its fence.
    // An existing unsubmitted intent is not fresh CAS permission either.
    sqlx::query("INSERT INTO routine_automatic_admissions (run_key, owner_path, routine_id, attempt_json, intent_json, event_queue_key, phase) VALUES (?, ?, ?, ?, ?, ?, 'prepared')")
        .bind(next.run_key()).bind(next.owner_path()).bind(&next.routine_id)
        .bind(encode(&attempt).unwrap()).bind(encode(&next).unwrap()).bind(next.queue_key())
        .execute(&db).await.unwrap();
    assert!(
        permit_remote_cas(&db, &attempt, owner)
            .await
            .unwrap()
            .is_none()
    );
    let pending = pending_remote_claims(&db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].candidate, attempt);
    assert!(!pending[0].may_have_submitted);

    let changed = LocalBootObservation::from_macos_read(owner.machine_id, Uuid::new_v4());
    // The positive physical reboot proof does not erase an inconsistent
    // automatic queue journal. Both durable facts must remain consistent.
    sqlx::query("UPDATE routine_event_queue SET state = 'active' WHERE queue_key = 'queue'")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        operational::release_admitted_scope_after_boot(
            &db,
            &scope,
            &physical_binding(),
            changed,
            date(NEXT).unwrap()
        )
        .await
        .is_err()
    );
    assert_eq!(
        operational::read_run_by_id(&db, "agent").await.unwrap(),
        Some(terminal.clone())
    );
    sqlx::query("UPDATE routine_event_queue SET state = 'completed' WHERE queue_key = 'queue'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        operational::release_admitted_scope_after_boot(
            &db,
            &scope,
            &physical_binding(),
            changed,
            date(NEXT).unwrap()
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let released = RoutineRunRecord {
        scope_cessation_at: Some(NEXT.into()),
        ..terminal
    };
    assert_eq!(
        operational::read_run_by_id(&db, "agent").await.unwrap(),
        Some(released)
    );
    assert_eq!(
        event_state(&db).await,
        ("completed".into(), Some("agent".into()))
    );
    assert!(matches!(
        prepare_remote_automatic(&db, &next, &attempt)
            .await
            .unwrap(),
        PrepareRemoteResult::Pending
    ));
    assert!(
        permit_remote_cas(&db, &attempt, owner)
            .await
            .unwrap()
            .is_some()
    );
    // No external CAS or new action is triggered in this fixture.
    assert_eq!(run_count(&db).await, 1);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn manual_no_effect_rechecks_own_automatic_intent_inside_definite_nonadmission() {
    use crate::runtime::identity::CallerIdentity;
    let dir = tempfile::tempdir().unwrap();
    let db = pool(&dir.path().join("manual.db")).await;
    let owner = runtime();
    let template = schedule_request("repo", "template", owner);
    let key = Uuid::new_v4();
    let caller = CallerIdentity {
        participant_id: Uuid::new_v4(),
        device_id: Uuid::new_v4(),
    };
    let admitted_metadata = |id: &str| {
        let mut metadata = template.admission.clone();
        metadata.trigger = RoutineExecutionTrigger::Manual;
        metadata.initiator = RoutineRunInitiator::Explicit { caller };
        let scope = RoutineBootScope {
            project_id: metadata.project_id.clone(),
            owner: metadata.owner.clone(),
            runtime: owner,
            routine_id: "routine".into(),
            routine_run_id: id.into(),
            launch_id: id.into(),
        };
        #[cfg(target_os = "macos")]
        let boot = LocalBootObservation::from_macos_read(owner.machine_id, Uuid::new_v4()).unwrap();
        #[cfg(target_os = "linux")]
        let boot = LocalBootObservation::from_linux_read(owner.machine_id, Uuid::new_v4()).unwrap();
        metadata.boot_witness =
            Some(RoutineBootWitness::new_bound(scope, boot, physical_binding()).unwrap());
        metadata.execution_scope_id = Some(Uuid::new_v4());
        metadata
    };
    fn manual<'a>(
        id: &'a str,
        metadata: &'a RoutineRunAdmission,
        definition: &'a RoutineDefinition,
        key: Uuid,
    ) -> NewAdmittedRoutineRun<'a> {
        NewAdmittedRoutineRun {
            routine_run_id: id,
            routine_id: "routine",
            definition_fingerprint: "fp",
            definition,
            admission: metadata,
            operation_key: Some(key),
            launch_id: Some(id),
            accepted_at: date(CLAIM).unwrap(),
        }
    }
    let first = admitted_metadata("original");
    assert!(
        admit_marked_manual_fixture(
            &db,
            manual("original", &first, &template.definition, key),
            || Err(invalid(
                "fixture: source changed while acquiring write lock"
            )),
        )
        .await
        .is_err()
    );
    assert_eq!(run_count(&db).await, 0);
    let (result, no_effect) = admit_marked_manual_fixture(
        &db,
        manual("original", &first, &template.definition, key),
        || Ok(()),
    )
    .await
    .unwrap();
    assert!(matches!(result, RoutineRunAdmitResult::Admitted(_)));
    assert!(!no_effect);

    let retry = admitted_metadata("retry");
    let (result, no_effect) = admit_marked_manual_fixture(
        &db,
        manual("retry", &retry, &template.definition, key),
        || Ok(()),
    )
    .await
    .unwrap();
    assert!(matches!(result, RoutineRunAdmitResult::Existing(_)));
    assert!(no_effect);

    // Old persisted writers can have an unresolved prepared/CAS intent
    // alongside a blocking row. A manual key replay still returns its
    // existing result, but cannot establish new no-effect clearance.
    let same_routine = schedule_request("repo", "pending-other-run", owner);
    let conflicting_run = AutomaticAdmission::new(
        "repo",
        template.coordination.clone(),
        NewAdmittedRoutineRun {
            routine_run_id: "retry",
            routine_id: "other",
            launch_id: Some("retry"),
            ..template.run().unwrap()
        },
    )
    .unwrap();
    for pending in [same_routine, conflicting_run] {
        let attempt = RoutineClaimAttempt::new(
            pending.repository_id.clone(),
            pending.routine_id.clone(),
            pending.run_key.clone(),
            pending.definition_fingerprint.clone(),
            "fixture-owner".into(),
            date(CLAIM).unwrap().timestamp(),
        );
        sqlx::query("INSERT INTO routine_automatic_admissions (run_key, owner_path, routine_id, attempt_json, intent_json, phase) VALUES (?, ?, ?, ?, ?, 'intent')")
            .bind(pending.run_key()).bind(pending.owner_path()).bind(pending.routine_id())
            .bind(encode(&attempt).unwrap()).bind(encode(&pending).unwrap())
            .execute(&db).await.unwrap();
        let (result, no_effect) = admit_marked_manual_fixture(
            &db,
            manual("retry", &retry, &template.definition, key),
            || Ok(()),
        )
        .await
        .unwrap();
        assert!(matches!(result, RoutineRunAdmitResult::Existing(_)));
        assert!(!no_effect);
        assert_eq!(run_count(&db).await, 1);
        sqlx::query("DELETE FROM routine_automatic_admissions WHERE run_key = ?")
            .bind(pending.run_key())
            .execute(&db)
            .await
            .unwrap();
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn prepared_schedule(
    repository: &str,
    run_id: &str,
    owner: RoutineExecutionOwner,
) -> AutomaticAdmission {
    let request = schedule_request(repository, run_id, owner);
    let mut admission = request.admission.clone();
    let scope = RoutineBootScope {
        project_id: admission.project_id.clone(),
        owner: admission.owner.clone(),
        runtime: owner,
        routine_id: request.routine_id.clone(),
        routine_run_id: run_id.into(),
        launch_id: run_id.into(),
    };
    #[cfg(target_os = "macos")]
    let boot = LocalBootObservation::from_macos_read(owner.machine_id, Uuid::new_v4()).unwrap();
    #[cfg(target_os = "linux")]
    let boot = LocalBootObservation::from_linux_read(owner.machine_id, Uuid::new_v4()).unwrap();
    admission.boot_witness =
        Some(RoutineBootWitness::new_bound(scope, boot, physical_binding()).unwrap());
    admission.execution_scope_id = Some(Uuid::new_v4());
    AutomaticAdmission::new(
        repository,
        request.coordination.clone(),
        NewAdmittedRoutineRun {
            admission: &admission,
            ..request.run().unwrap()
        },
    )
    .unwrap()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn admit_marked_local_acp_fixture(
    pool: &SqlitePool,
    request: &AutomaticAdmission,
    expires_at: DateTime<Utc>,
    recheck: impl FnOnce() -> Result<(), RoutineStoreError> + Send,
) -> Result<(AutomaticAdmitResult, bool), RoutineStoreError> {
    let (result, no_effect, property) =
        admit_marked_local_fixture(pool, request, expires_at, recheck).await?;
    assert!(property.is_none());
    Ok((result, no_effect))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn marked_automatic_local_definite_claim_and_exact_one_use_permission() {
    let root = tempfile::tempdir().unwrap();
    let db = pool(&root.path().join("automatic.db")).await;
    seed_schedule(&db).await;
    let execution = runtime();
    let request = prepared_schedule("repo", "original", execution);
    let expiration = date(NEXT).unwrap();

    assert!(
        admit_marked_local_acp_fixture(&db, &request, expiration, || Err(invalid(
            "host changed after BEGIN"
        )))
        .await
        .is_err()
    );
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(local_claim_count(&db).await, 0);
    assert_eq!(current_schedule(&db).await, schedule_state(BEFORE, DUE));

    let (AutomaticAdmitResult::Admitted(record), false) =
        admit_marked_local_acp_fixture(&db, &request, expiration, || Ok(()))
            .await
            .unwrap()
    else {
        panic!("exact admission")
    };
    assert_eq!(local_claim_count(&db).await, 1);
    assert_eq!(current_schedule(&db).await, schedule_state(CLAIM, NEXT));
    let expect = || ExpectedLocalAutomatic {
        request: &request,
        expires_at: expiration,
        record: &record,
    };
    assert!(
        permit_marked_local_automatic_action(&db, expect(), async || Err(invalid(
            "host changed at action barrier"
        )))
        .await
        .is_err()
    );
    // A prior local record or claim is not a fresh permission. The
    // exact journal (not merely its run ID) must still be present.
    sqlx::query("UPDATE routine_automatic_admissions SET run_key = 'different'")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        !permit_marked_local_automatic_action(&db, expect(), async || Ok(()))
            .await
            .unwrap()
    );
    sqlx::query("UPDATE routine_automatic_admissions SET run_key = ?")
        .bind(request.run_key())
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER ignore_action_permission BEFORE UPDATE ON routine_automatic_admissions BEGIN SELECT RAISE(IGNORE); END")
        .execute(&db).await.unwrap();
    assert!(
        !permit_marked_local_automatic_action(&db, expect(), async || Ok(()))
            .await
            .unwrap()
    );
    sqlx::query("DROP TRIGGER ignore_action_permission")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        permit_marked_local_automatic_action(&db, expect(), async || Ok(()))
            .await
            .unwrap()
    );
    assert!(
        !permit_marked_local_automatic_action(&db, expect(), async || Ok(()))
            .await
            .unwrap()
    );

    let replay = prepared_schedule("repo", "distinct", execution);
    assert_eq!(
        admit_marked_local_acp_fixture(&db, &replay, expiration, || Ok(()))
            .await
            .unwrap(),
        (AutomaticAdmitResult::Consumed, true)
    );
    assert_eq!(
        admit_marked_local_acp_fixture(&db, &request, expiration, || Ok(()))
            .await
            .unwrap(),
        (AutomaticAdmitResult::Consumed, false)
    );
    let other_key = prepared_schedule("different-repo", "blocked", execution);
    assert_eq!(
        admit_marked_local_acp_fixture(&db, &other_key, expiration, || Ok(()))
            .await
            .unwrap(),
        (AutomaticAdmitResult::Blocked, true)
    );
    let foreign = prepared_schedule(
        "different-repo",
        "foreign",
        RoutineExecutionOwner {
            machine_id: execution.machine_id,
            instance_id: Uuid::new_v4(),
        },
    );
    assert_eq!(
        admit_marked_local_acp_fixture(&db, &foreign, expiration, || Ok(()))
            .await
            .unwrap(),
        (AutomaticAdmitResult::Blocked, false)
    );
    assert_eq!(run_count(&db).await, 1);
    assert_eq!(local_claim_count(&db).await, 1);
    assert_eq!(current_schedule(&db).await, schedule_state(CLAIM, NEXT));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn marked_automatic_local_stale_legacy_consumed_and_pending_intent() {
    let root = tempfile::tempdir().unwrap();
    let db = pool(&root.path().join("automatic.db")).await;
    let owner = runtime();
    let request = prepared_schedule("repo", "candidate", owner);
    let expiration = date(NEXT).unwrap();
    assert_eq!(
        admit_marked_local_acp_fixture(&db, &request, expiration, || Ok(()))
            .await
            .unwrap(),
        (AutomaticAdmitResult::Stale, true)
    );
    // An orphaned permit in this scope cannot prove a distinct known run
    // even when the ordinary coordination outcome is Stale.
    sqlx::query("INSERT INTO routine_automatic_admissions (run_key, owner_path, routine_id, routine_run_id, phase) VALUES ('orphan', ?, ?, 'other-run', 'action_permitted')")
        .bind(request.owner_path()).bind(request.routine_id()).execute(&db).await.unwrap();
    assert_eq!(
        admit_marked_local_acp_fixture(&db, &request, expiration, || Ok(()))
            .await
            .unwrap(),
        (AutomaticAdmitResult::Stale, false)
    );
    sqlx::query("DELETE FROM routine_automatic_admissions WHERE run_key = 'orphan'")
        .execute(&db)
        .await
        .unwrap();
    seed_schedule(&db).await;

    let pending = prepared_schedule("pending", "pending-run", owner);
    let attempt = RoutineClaimAttempt::new(
        pending.repository_id.clone(),
        pending.routine_id.clone(),
        pending.run_key.clone(),
        pending.definition_fingerprint.clone(),
        "fixture-owner".into(),
        date(CLAIM).unwrap().timestamp(),
    );
    assert!(matches!(
        prepare_remote_automatic(&db, &pending, &attempt)
            .await
            .unwrap(),
        PrepareRemoteResult::Prepared
    ));
    // Existing persisted remote preparation, not a CAS or external action.
    assert_eq!(
        admit_marked_local_acp_fixture(&db, &request, expiration, || Ok(()))
            .await
            .unwrap(),
        (AutomaticAdmitResult::Blocked, false)
    );
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(current_schedule(&db).await, schedule_state(BEFORE, DUE));

    // Independent fixture for the existing legacy local consumed-key path.
    let db = pool(&root.path().join("legacy.db")).await;
    seed_schedule(&db).await;
    sqlx::query("INSERT INTO routine_automatic_leases (run_key,routine_id,leased_at,expires_at) VALUES (?, ?, ?, ?)")
        .bind(request.run_key()).bind(request.routine_id()).bind(CLAIM).bind(NEXT)
        .execute(&db).await.unwrap();
    assert_eq!(
        admit_marked_local_acp_fixture(&db, &request, expiration, || Ok(()))
            .await
            .unwrap(),
        (AutomaticAdmitResult::Consumed, true)
    );
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(current_schedule(&db).await, schedule_state(CLAIM, NEXT));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn property_test_witness(request: &AutomaticAdmission, intent: Uuid) -> RoutineRunAdmission {
    use crate::routines::boot_witness::PropertyOwnerBootWitness;
    use crate::runtime::identity::CallerIdentity;
    let mut admission = request.admission.clone();
    let witness = PropertyOwnerBootWitness::new(
        &admission,
        request.routine_id(),
        &request.routine_run_id,
        intent,
        CallerIdentity {
            participant_id: admission.initiator.participant_id(),
            device_id: Uuid::new_v4(),
        },
        physical_binding(),
        LocalBootObservation::from_linux_read(admission.runtime.machine_id, Uuid::new_v4())
            .unwrap(),
    )
    .unwrap();
    admission.property_owner_boot_witness = Some(Box::new(witness));
    admission
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn marked_local_property_captures_actual_event_before_separate_permission() {
    let root = tempfile::tempdir().unwrap();
    let db = pool(&root.path().join("property.db")).await;
    seed_event(&db).await;
    let template = event_request("repo", "property", runtime());
    let admission = property_test_witness(&template, Uuid::new_v4());
    let fingerprint = super::super::parser::execution_fingerprint(&template.definition);
    let request = AutomaticAdmission::new(
        "repo",
        template.coordination.clone(),
        NewAdmittedRoutineRun {
            definition_fingerprint: &fingerprint,
            admission: &admission,
            ..template.run().unwrap()
        },
    )
    .unwrap();
    sqlx::query("UPDATE routine_event_queue SET definition_fingerprint=? WHERE queue_key='queue'")
        .bind(&fingerprint)
        .execute(&db)
        .await
        .unwrap();
    let expires = date(NEXT).unwrap();
    assert!(
        admit_marked_local_fixture(&db, &request, expires, || Err(invalid(
            "host changed after acquiring writer"
        )))
        .await
        .is_err()
    );
    assert_eq!(run_count(&db).await, 0);
    assert_eq!(local_claim_count(&db).await, 0);
    let (AutomaticAdmitResult::Admitted(record), false, Some(action)) =
        admit_marked_local_fixture(&db, &request, expires, || Ok(()))
            .await
            .unwrap()
    else {
        panic!("actual committed event admission")
    };
    assert_eq!(action.record(), record.as_ref());
    assert_eq!(
        event_state(&db).await,
        ("active".into(), Some("property".into()))
    );
    assert_eq!(local_claim_count(&db).await, 1);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='property'"
        )
        .fetch_one(&db)
        .await
        .unwrap(),
        "admitted"
    );
    let expected = ExpectedLocalAutomatic {
        request: &request,
        expires_at: expires,
        record: &record,
    };
    // The ACP permit wrapper may not consume the property's permission.
    assert!(
        !permit_marked_local_automatic_action(&db, expected, async || Ok(()))
            .await
            .unwrap()
    );
    sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.origin','other') WHERE queue_key='queue'").execute(&db).await.unwrap();
    assert!(
        !permit_automatic_action_inner(
            &db,
            "property",
            request.admission.runtime,
            Some(&action),
            Some(ExpectedMarkedAutomatic::Local(ExpectedLocalAutomatic {
                request: &request,
                expires_at: expires,
                record: &record,
            })),
            async || Ok(())
        )
        .await
        .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT phase FROM routine_automatic_admissions WHERE routine_run_id='property'"
        )
        .fetch_one(&db)
        .await
        .unwrap(),
        "admitted"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn marked_remote_core_exact_preparation_permit_resolution_and_remote_loss() {
    let remote = Remote::new(false).await;
    let repo_id = remote.repo_id().await;
    let first = pool(&remote.db_path("marked-first.db")).await;
    let second = pool(&remote.db_path("marked-second.db")).await;
    seed_schedule(&first).await;
    seed_schedule(&second).await;
    let a = prepared_schedule(&repo_id, "first", runtime());
    let b = prepared_schedule(&repo_id, "second", runtime());
    let candidate = |first: bool, request: &AutomaticAdmission| {
        let (state, dir, store, snapshot) = if first {
            (
                &remote.first_state,
                &remote.first,
                &remote.first_store,
                &remote.first_access,
            )
        } else {
            (
                &remote.second_state,
                &remote.second,
                &remote.second_store,
                &remote.second_access,
            )
        };
        let (routine, key, fingerprint) = (
            request.routine_id().to_owned(),
            request.run_key().to_owned(),
            request.definition_fingerprint().to_owned(),
        );
        let cli = &remote.cli;
        async move {
            state
                .prepare_routine_claim(
                    cli,
                    dir,
                    store,
                    snapshot,
                    &routine,
                    &key,
                    &fingerprint,
                    date(CLAIM).unwrap().timestamp(),
                )
                .await
                .unwrap()
                .unwrap()
        }
    };
    let ca = candidate(true, &a).await;
    let cb = candidate(false, &b).await;
    assert!(
        prepare_marked_remote_fixture(&first, &a, &ca, async || Err(invalid("changed host")))
            .await
            .is_err()
    );
    assert!(pending_remote_claims(&first).await.unwrap().is_empty());
    assert!(matches!(
        prepare_marked_remote_fixture(&first, &a, &ca, async || Ok(()))
            .await
            .unwrap(),
        (PrepareRemoteResult::Prepared, false)
    ));
    assert!(matches!(
        prepare_marked_remote_fixture(&first, &a, &ca, async || Ok(()))
            .await
            .unwrap(),
        (PrepareRemoteResult::Pending, false)
    ));
    assert!(
        permit_remote_cas_inner(&first, &ca, a.admission.runtime, Some(&b), async || Ok(()))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        permit_remote_cas_inner(&first, &ca, a.admission.runtime, Some(&a), async || Err(
            invalid("host changed at CAS permit")
        ))
        .await
        .is_err()
    );
    let permit =
        permit_remote_cas_inner(&first, &ca, a.admission.runtime, Some(&a), async || Ok(()))
            .await
            .unwrap()
            .unwrap();
    assert!(
        permit_remote_cas_inner(&first, &ca, a.admission.runtime, Some(&a), async || Ok(()))
            .await
            .unwrap()
            .is_none()
    );
    let won = proof(remote.claim(permit, true).await);
    assert!(won.won());
    assert!(
        resolve_remote_automatic_inner(
            &first,
            &won,
            RemoteClaimResolver::AdmittingOwner(a.admission.runtime),
            date(CLAIM).unwrap(),
            Some(ExpectedRemoteResolution {
                request: &b,
                prior_property_event: None
            }),
            async || Ok(())
        )
        .await
        .is_err()
    );
    let (AutomaticAdmitResult::Admitted(record), false, None) = resolve_remote_automatic_inner(
        &first,
        &won,
        RemoteClaimResolver::AdmittingOwner(a.admission.runtime),
        date(CLAIM).unwrap(),
        Some(ExpectedRemoteResolution {
            request: &a,
            prior_property_event: None,
        }),
        async || Ok(()),
    )
    .await
    .unwrap() else {
        panic!("exact win")
    };
    let exact = || {
        ExpectedMarkedAutomatic::Remote(remote_marked::ExpectedRemoteAutomatic {
            request: &a,
            proof: &won,
            record: &record,
        })
    };
    sqlx::query("UPDATE routine_remote_claims SET claimed_by='changed'")
        .execute(&first)
        .await
        .unwrap();
    assert!(
        !permit_automatic_action_inner(
            &first,
            "first",
            a.admission.runtime,
            None,
            Some(exact()),
            async || Ok(())
        )
        .await
        .unwrap()
    );
    sqlx::query("UPDATE routine_remote_claims SET claimed_by=?")
        .bind(won.claimed_by())
        .execute(&first)
        .await
        .unwrap();
    assert!(
        permit_automatic_action_inner(
            &first,
            "first",
            a.admission.runtime,
            None,
            Some(exact()),
            async || Ok(())
        )
        .await
        .unwrap()
    );
    assert!(
        !permit_automatic_action_inner(
            &first,
            "first",
            a.admission.runtime,
            None,
            Some(exact()),
            async || Ok(())
        )
        .await
        .unwrap()
    );

    assert!(matches!(
        prepare_marked_remote_fixture(&second, &b, &cb, async || Ok(()))
            .await
            .unwrap(),
        (PrepareRemoteResult::Prepared, false)
    ));
    let permit =
        permit_remote_cas_inner(&second, &cb, b.admission.runtime, Some(&b), async || Ok(()))
            .await
            .unwrap()
            .unwrap();
    let lost = proof(remote.claim(permit, false).await);
    assert!(!lost.won());
    assert_eq!(lost.claimed_by(), won.claimed_by());
    assert!(matches!(
        resolve_remote_automatic_inner(
            &second,
            &lost,
            RemoteClaimResolver::AdmittingOwner(b.admission.runtime),
            date(CLAIM).unwrap(),
            Some(ExpectedRemoteResolution {
                request: &b,
                prior_property_event: None
            }),
            async || Ok(())
        )
        .await
        .unwrap(),
        (AutomaticAdmitResult::Consumed, true, None)
    ));
    assert_eq!(run_count(&second).await, 0);
    assert_eq!(current_schedule(&second).await, schedule_state(CLAIM, NEXT));
    assert!(
        resolve_remote_automatic_inner(
            &second,
            &lost,
            RemoteClaimResolver::AdmittingOwner(b.admission.runtime),
            date(CLAIM).unwrap(),
            Some(ExpectedRemoteResolution {
                request: &b,
                prior_property_event: None
            }),
            async || Ok(())
        )
        .await
        .is_err()
    );
    let retry = prepared_schedule(&repo_id, "later", b.admission.runtime);
    let retry_candidate = candidate(false, &retry).await;
    assert!(matches!(
        prepare_marked_remote_fixture(&second, &retry, &retry_candidate, async || Ok(()))
            .await
            .unwrap(),
        (PrepareRemoteResult::Consumed, false)
    ));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn marked_remote_core_submission_requires_original_repository_witness() {
    use super::super::store_state::{
        MarkedRemotePrepareStoreResult, RoutineStoreScopeGuard, RoutineStoreState,
    };
    use crate::git::access::PreparedRoutineRepository;
    use crate::index::IndexKey;
    use std::{future::Future, pin::Pin, sync::Arc};
    struct Scope;
    impl RoutineStoreScopeGuard for Scope {
        fn hold<'a>(
            &'a self,
            key: &'a IndexKey,
            space: &'a Path,
        ) -> Pin<
            Box<dyn Future<Output = Result<Box<dyn Send + Sync>, RoutineStoreError>> + Send + 'a>,
        > {
            Box::pin(async move {
                if key.project() != space {
                    return Err(invalid("wrong scope"));
                }
                Ok(Box::new(()) as Box<dyn Send + Sync>)
            })
        }
    }
    let remote = Remote::new(true).await; // both clones share the same installation id
    let original = PreparedRoutineRepository::observe(
        &remote.first_state,
        &remote.cli,
        &remote.first,
        &remote.first_store,
        &remote.first_access,
    )
    .await
    .unwrap()
    .unwrap();
    let foreign = PreparedRoutineRepository::observe(
        &remote.second_state,
        &remote.cli,
        &remote.second,
        &remote.second_store,
        &remote.second_access,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(original.repository_id(), foreign.repository_id());
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".svode")).unwrap();
    let key = IndexKey::Root(root.path().to_path_buf());
    let store = RoutineStoreState::protected_initial_open(Arc::new(Scope));
    let db = store
        .prepare_verified_initial(&key, root.path())
        .await
        .unwrap();
    seed_schedule(&db).await;
    let request = prepared_schedule(original.repository_id(), "candidate", runtime());
    let candidate = original
        .prepare_candidate(
            request.routine_id(),
            request.run_key(),
            request.definition_fingerprint(),
            date(CLAIM).unwrap().timestamp(),
        )
        .await
        .unwrap()
        .unwrap();
    let verified = store
        .hold_verified_discovery_store(&key, root.path())
        .await
        .unwrap();
    let MarkedRemotePrepareStoreResult::Submit(submit) = verified
        .prepare_marked_remote(
            Uuid::new_v4(),
            &request,
            &candidate,
            &original,
            &fixture_clearance(&request, &physical_binding()),
            async || Ok(()),
        )
        .await
        .unwrap()
    else {
        panic!("committed permit")
    };
    assert!(matches!(
        submit.submit(&foreign).await.unwrap(),
        MarkedRemoteObservation::Unresolved(_)
    ));
    assert_eq!(
        pending_remote_claims(&db).await.unwrap()[0].may_have_submitted,
        true
    );
    assert!(
        git(
            &remote.cli,
            &remote.bare,
            &["for-each-ref", "refs/svode/routines/"]
        )
        .await
        .is_empty()
    );
    assert_eq!(run_count(&db).await, 0);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn marked_remote_property_core_captures_exact_snapshot_before_one_permission_and_settlement()
{
    use super::super::store_state::{
        MarkedRemotePrepareStoreResult, MarkedRemoteResolveStoreResult, RoutineStoreScopeGuard,
        RoutineStoreState,
    };
    use crate::git::access::PreparedRoutineRepository;
    use crate::index::IndexKey;
    use std::{future::Future, pin::Pin, sync::Arc};
    struct Scope;
    impl RoutineStoreScopeGuard for Scope {
        fn hold<'a>(
            &'a self,
            key: &'a IndexKey,
            space: &'a Path,
        ) -> Pin<
            Box<dyn Future<Output = Result<Box<dyn Send + Sync>, RoutineStoreError>> + Send + 'a>,
        > {
            Box::pin(async move {
                if key.project() != space {
                    return Err(invalid("wrong scope"));
                }
                Ok(Box::new(()) as Box<dyn Send + Sync>)
            })
        }
    }
    let remote = Remote::new(true).await;
    let original = PreparedRoutineRepository::observe(
        &remote.first_state,
        &remote.cli,
        &remote.first,
        &remote.first_store,
        &remote.first_access,
    )
    .await
    .unwrap()
    .unwrap();
    let foreign = PreparedRoutineRepository::observe(
        &remote.second_state,
        &remote.cli,
        &remote.second,
        &remote.second_store,
        &remote.second_access,
    )
    .await
    .unwrap()
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".svode")).unwrap();
    let key = IndexKey::Root(root.path().to_path_buf());
    let store = RoutineStoreState::protected_initial_open(Arc::new(Scope));
    let db = store
        .prepare_verified_initial(&key, root.path())
        .await
        .unwrap();
    seed_event(&db).await;
    let template = event_request(original.repository_id(), "property", runtime());
    let intent = Uuid::new_v4();
    let admission = property_test_witness(&template, intent);
    let fingerprint = super::super::parser::execution_fingerprint(&template.definition);
    let request = AutomaticAdmission::new(
        original.repository_id(),
        template.coordination.clone(),
        NewAdmittedRoutineRun {
            definition_fingerprint: &fingerprint,
            admission: &admission,
            ..template.run().unwrap()
        },
    )
    .unwrap();
    sqlx::query("UPDATE routine_event_queue SET definition_fingerprint=?")
        .bind(&fingerprint)
        .execute(&db)
        .await
        .unwrap();
    let candidate = original
        .prepare_candidate(
            request.routine_id(),
            request.run_key(),
            request.definition_fingerprint(),
            date(CLAIM).unwrap().timestamp(),
        )
        .await
        .unwrap()
        .unwrap();
    let verified = store
        .hold_verified_discovery_store(&key, root.path())
        .await
        .unwrap();
    let MarkedRemotePrepareStoreResult::Submit(submission) = verified
        .prepare_marked_remote(
            intent,
            &request,
            &candidate,
            &original,
            &fixture_clearance(&request, &physical_binding()),
            async || Ok(()),
        )
        .await
        .unwrap()
    else {
        panic!("actual CAS permit")
    };
    let MarkedRemoteObservation::Conclusive(proof) = submission.submit(&original).await.unwrap()
    else {
        panic!("direct proof")
    };
    let MarkedRemoteResolveStoreResult::PropertyAdmitted(action) = verified
        .resolve_marked_remote(intent, *proof, &original, async || Ok(()))
        .await
        .unwrap()
    else {
        panic!("actual property handoff, not ACP")
    };
    assert_eq!(action.remote_candidate(), Some(&candidate));
    assert_eq!(
        event_state(&db).await,
        ("active".into(), Some("property".into()))
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
            .fetch_one(&db)
            .await
            .unwrap(),
        "admitted"
    );
    assert!(action.repository_candidate(Some(&foreign)).is_err());
    assert!(action.repository_candidate(None).is_err());
    let permit = verified
        .permit_marked_property_action(intent, *action, Some(&original), || Ok(()))
        .await
        .unwrap()
        .unwrap();
    assert!(
        verify_permitted_property_action(&db, &permit, request.admission.runtime)
            .await
            .unwrap()
    );
    let owner = sqlx::query_scalar::<_, String>("SELECT claimed_by FROM routine_remote_claims")
        .fetch_one(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE routine_remote_claims SET claimed_by='changed'")
        .execute(&db)
        .await
        .unwrap();
    assert!(
        !verify_permitted_property_action(&db, &permit, request.admission.runtime)
            .await
            .unwrap()
    );
    sqlx::query("UPDATE routine_remote_claims SET claimed_by=?")
        .bind(owner)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        verify_permitted_property_action(&db, &permit, request.admission.runtime)
            .await
            .unwrap()
    );
    assert_eq!(
        verified
            .settle_marked_property_action(
                intent,
                permit,
                request.admission.runtime,
                Ok(()),
                Some(&original),
                || Ok(())
            )
            .await
            .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert_eq!(
        event_state(&db).await,
        ("completed".into(), Some("property".into()))
    );
    assert_eq!(run_count(&db).await, 1);
    assert!(
        read_admitted_property_action(&db, "property", request.admission.runtime)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(local_claim_count(&db).await, 0);
}

#[test]
fn windows_uptime_property_owner_loss_needs_no_reset_but_live_recheck_is_exact() {
    use crate::routines::boot_witness::PropertyOwnerBootWitness;
    use crate::runtime::identity::CallerIdentity;

    let template = event_request("repo", "property", runtime());
    let execution = template.admission.runtime;
    let account = CallerIdentity {
        participant_id: template.admission.initiator.participant_id(),
        device_id: Uuid::new_v4(),
    };
    let physical = physical_binding();
    let observe =
        |ms| LocalBootObservation::from_windows_uptime_read(execution.machine_id, ms).unwrap();
    let witness = PropertyOwnerBootWitness::new(
        &template.admission,
        template.routine_id(),
        &template.routine_run_id,
        Uuid::new_v4(),
        account,
        physical.clone(),
        observe(8000),
    )
    .unwrap();
    let stored = serde_json::to_value(&witness).unwrap();
    assert_eq!(
        stored["boot"],
        serde_json::json!({"platform": "windows_uptime", "generation": 8000})
    );
    assert_eq!(
        serde_json::from_value::<PropertyOwnerBootWitness>(stored.clone()).unwrap(),
        witness
    );
    for invalid in [
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!(8.25),
        serde_json::json!("8000"),
        serde_json::Value::Null,
    ] {
        let mut bad = stored.clone();
        bad["boot"]["generation"] = invalid;
        assert!(serde_json::from_value::<PropertyOwnerBootWitness>(bad).is_err());
    }
    let mut mixed = stored.clone();
    mixed["boot"]["linuxBootId"] = serde_json::json!(Uuid::new_v4());
    assert!(serde_json::from_value::<PropertyOwnerBootWitness>(mixed).is_err());

    for ms in [1, 8000, 8001] {
        // The host must still independently verify the old owner's OS
        // lock ended. The source/platform predicate never requires reset.
        assert!(witness.matches_prior_owner(&physical, observe(ms)));
        assert_eq!(
            witness.matches_current(execution, account, &physical, observe(ms)),
            ms >= 8000
        );
    }
    assert!(!witness.matches_current(
        RoutineExecutionOwner {
            instance_id: Uuid::new_v4(),
            ..execution
        },
        account,
        &physical,
        observe(8001)
    ));
    assert!(!witness.matches_current(
        execution,
        CallerIdentity {
            device_id: Uuid::new_v4(),
            ..account
        },
        &physical,
        observe(8001)
    ));
    let wrong_physical = RoutinePhysicalBootBinding::new(
        "p-2-1".into(),
        "p-1-2".into(),
        "p-1-3".into(),
        "p-1-4".into(),
    )
    .unwrap();
    assert!(!witness.matches_prior_owner(&wrong_physical, observe(1)));
    assert!(!witness.matches_current(execution, account, &wrong_physical, observe(8001)));
    for foreign in [
        LocalBootObservation::from_windows_uptime_read(Uuid::new_v4(), 1).unwrap(),
        LocalBootObservation::from_macos_read(execution.machine_id, Uuid::new_v4()).unwrap(),
        LocalBootObservation::from_linux_read(execution.machine_id, Uuid::new_v4()).unwrap(),
    ] {
        assert!(!witness.matches_prior_owner(&physical, foreign));
        assert!(!witness.matches_current(execution, account, &physical, foreign));
    }
    assert_eq!(serde_json::to_value(&witness).unwrap(), stored);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn property_owner_boot_core_exact_immutable_metadata_and_legacy_ordinary() {
    use crate::routines::boot_witness::PropertyOwnerBootWitness;
    use crate::routines::{model::RoutineActionType, operational::validate_admission};
    use crate::runtime::identity::CallerIdentity;

    let root = tempfile::tempdir().unwrap();
    let db = pool(&root.path().join("legacy.db")).await;
    seed_event(&db).await;
    let legacy_template = event_request("repo", "legacy", runtime());
    let legacy_fingerprint =
        super::super::parser::execution_fingerprint(&legacy_template.definition);
    sqlx::query("UPDATE routine_event_queue SET definition_fingerprint=?")
        .bind(&legacy_fingerprint)
        .execute(&db)
        .await
        .unwrap();
    let legacy = AutomaticAdmission::new(
        "repo",
        legacy_template.coordination.clone(),
        NewAdmittedRoutineRun {
            definition_fingerprint: &legacy_fingerprint,
            ..legacy_template.run().unwrap()
        },
    )
    .unwrap();
    let original_json = serde_json::to_value(&legacy.admission).unwrap();
    assert!(original_json.get("propertyOwnerBootWitness").is_none());
    assert_eq!(
        serde_json::from_value::<RoutineRunAdmission>(original_json.clone()).unwrap(),
        legacy.admission
    );
    assert!(matches!(
        admit_local_automatic(&db, &legacy, date(NEXT).unwrap())
            .await
            .unwrap(),
        AutomaticAdmitResult::Admitted(_)
    ));
    assert!(
        read_admitted_property_action(&db, "legacy", legacy.admission.runtime)
            .await
            .unwrap()
            .is_some()
    );

    let root = tempfile::tempdir().unwrap();
    let db = pool(&root.path().join("bound.db")).await;
    seed_event(&db).await;
    let template = event_request("repo", "property", runtime());
    let fingerprint = super::super::parser::execution_fingerprint(&template.definition);
    sqlx::query("UPDATE routine_event_queue SET definition_fingerprint=?")
        .bind(&fingerprint)
        .execute(&db)
        .await
        .unwrap();
    let unbound = AutomaticAdmission::new(
        "repo",
        template.coordination.clone(),
        NewAdmittedRoutineRun {
            definition_fingerprint: &fingerprint,
            ..template.run().unwrap()
        },
    )
    .unwrap();
    assert!(
        admit_marked_local_fixture(&db, &unbound, date(NEXT).unwrap(), || Ok(()))
            .await
            .is_err()
    );
    assert_eq!(run_count(&db).await, 0);
    let intent = Uuid::new_v4();
    let account = CallerIdentity {
        participant_id: template.admission.initiator.participant_id(),
        device_id: Uuid::new_v4(),
    };
    let boot = LocalBootObservation::from_linux_read(
        template.admission.runtime.machine_id,
        Uuid::new_v4(),
    )
    .unwrap();
    let witness = PropertyOwnerBootWitness::new(
        &template.admission,
        template.routine_id(),
        &template.routine_run_id,
        intent,
        account,
        physical_binding(),
        boot,
    )
    .unwrap();
    assert!(witness.matches_current(
        template.admission.runtime,
        account,
        &physical_binding(),
        boot
    ));
    assert!(!witness.matches_current(
        template.admission.runtime,
        CallerIdentity {
            device_id: Uuid::new_v4(),
            ..account
        },
        &physical_binding(),
        boot
    ));
    assert!(
        !witness.matches_current(
            template.admission.runtime,
            account,
            &physical_binding(),
            LocalBootObservation::from_linux_read(
                template.admission.runtime.machine_id,
                Uuid::new_v4()
            )
            .unwrap()
        )
    );
    assert!(!witness.matches_marker(
        Uuid::new_v4(),
        &template.admission.project_id,
        &template.admission.owner,
        template.admission.runtime,
        template.routine_id(),
        &template.routine_run_id,
        RoutineActionType::UpdateProperties,
        account,
        &physical_binding()
    ));
    assert!(!witness.matches_marker(
        intent,
        &template.admission.project_id,
        &template.admission.owner,
        template.admission.runtime,
        template.routine_id(),
        &template.routine_run_id,
        RoutineActionType::RunAgent,
        account,
        &physical_binding()
    ));
    let mut admission = template.admission.clone();
    admission.property_owner_boot_witness = Some(Box::new(witness.clone()));
    let original = serde_json::to_value(&admission).unwrap();
    assert_eq!(
        serde_json::from_value::<RoutineRunAdmission>(original.clone()).unwrap(),
        admission
    );
    let bound = AutomaticAdmission::new(
        "repo",
        template.coordination.clone(),
        NewAdmittedRoutineRun {
            definition_fingerprint: &fingerprint,
            admission: &admission,
            ..template.run().unwrap()
        },
    )
    .unwrap();
    let mut unknown = original.clone();
    unknown["propertyOwnerBootWitness"]["boot"]["platform"] = serde_json::json!("unknown");
    assert!(serde_json::from_value::<RoutineRunAdmission>(unknown).is_err());
    let mut nil = original.clone();
    nil["propertyOwnerBootWitness"]["boot"]["generation"] = serde_json::json!(Uuid::nil());
    let nil: RoutineRunAdmission = serde_json::from_value(nil).unwrap();
    assert!(
        validate_admission(&NewAdmittedRoutineRun {
            admission: &nil,
            ..bound.run().unwrap()
        })
        .is_err()
    );
    let mut wrong_action = original.clone();
    wrong_action["propertyOwnerBootWitness"]["action"] = serde_json::json!("run_agent");
    let wrong_action: RoutineRunAdmission = serde_json::from_value(wrong_action).unwrap();
    assert!(
        validate_admission(&NewAdmittedRoutineRun {
            admission: &wrong_action,
            ..bound.run().unwrap()
        })
        .is_err()
    );
    assert!(
        validate_admission(&NewAdmittedRoutineRun {
            routine_run_id: "other",
            ..bound.run().unwrap()
        })
        .is_err()
    );
    assert!(
        PropertyOwnerBootWitness::new(
            &admission,
            template.routine_id(),
            &template.routine_run_id,
            intent,
            account,
            physical_binding(),
            boot
        )
        .is_none()
    );
    let (AutomaticAdmitResult::Admitted(record), false, Some(action)) =
        admit_marked_local_fixture(&db, &bound, date(NEXT).unwrap(), || Ok(()))
            .await
            .unwrap()
    else {
        panic!("bound property admission")
    };
    assert_eq!(
        record
            .admission
            .as_ref()
            .unwrap()
            .property_owner_boot_witness
            .as_deref(),
        Some(&witness)
    );
    assert_eq!(action.record(), record.as_ref());
    assert!(record.execution_scope.is_none());
    assert!(
        read_admitted_property_action(&db, "property", bound.admission.runtime)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !permit_automatic_action(&db, "property", bound.admission.runtime)
            .await
            .unwrap()
    );
    assert_eq!(local_claim_count(&db).await, 1);
}

#[tokio::test]
async fn exact_selected_event_head_and_payload_are_compared_by_existing_automatic_writer() {
    for replace_head in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = pool(&root.path().join("automatic.db")).await;
        seed_event(&db).await;
        let original = operational::next_pending_event(&db, "tasks")
            .await
            .unwrap()
            .unwrap();
        let legacy = event_request("repo", "selected", runtime());
        let legacy_bytes = encode(&legacy).unwrap();
        assert!(!legacy_bytes.contains("selected_event"));
        assert_eq!(
            encode(&decode::<AutomaticAdmission>(&legacy_bytes).unwrap()).unwrap(),
            legacy_bytes
        );

        let request = legacy.with_selected_event(Some(&original)).unwrap();
        let decoded: AutomaticAdmission = decode(&encode(&request).unwrap()).unwrap();
        assert_eq!(decoded, request);
        assert_eq!(decoded.selected_event(), Some(&original));
        if replace_head {
            sqlx::query("INSERT INTO routine_event_queue (queue_key,event_key,owner_path,routine_id,definition_fingerprint,event_type,entry_path,payload_json,observed_at,state) VALUES ('earlier','different','tasks','other-routine','fp','collection.entry_created','tasks/one.md',?,'2000-01-01T00:00:00Z','pending')")
                .bind(&original.payload_json).execute(&db).await.unwrap();
        } else {
            sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.sourceKind','changed') WHERE queue_key='queue'")
                .execute(&db).await.unwrap();
        }
        assert_eq!(
            admit_local_automatic(&db, &decoded, date(NEXT).unwrap())
                .await
                .unwrap(),
            AutomaticAdmitResult::Stale
        );
        let attempt = RoutineClaimAttempt::new(
            decoded.repository_id().into(),
            decoded.routine_id().into(),
            decoded.run_key().into(),
            decoded.definition_fingerprint().into(),
            "fixture-installation".into(),
            decoded.run().unwrap().accepted_at.timestamp(),
        );
        assert!(matches!(
            prepare_remote_automatic(&db, &decoded, &attempt)
                .await
                .unwrap(),
            PrepareRemoteResult::Stale
        ));
        assert_eq!(run_count(&db).await, 0);
        assert_eq!(local_claim_count(&db).await, 0);
        assert!(pending_remote_claims(&db).await.unwrap().is_empty());
        assert_eq!(event_state(&db).await, ("pending".into(), None));
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn exact_selected_event_payload_survives_activation_and_refuses_changed_active_permit() {
    for change_after_admission in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let db = pool(&root.path().join("automatic.db")).await;
        seed_event(&db).await;
        let event = operational::next_pending_event(&db, "tasks")
            .await
            .unwrap()
            .unwrap();
        let execution = runtime();
        let original = event_request("repo", "selected", execution);
        let run = original.run().unwrap();
        let mut definition = run.definition.clone();
        definition.action = RoutineAction::RunAgent {
            executor: "actor".into(),
        };
        let scope = RoutineBootScope {
            project_id: run.admission.project_id.clone(),
            owner: run.admission.owner.clone(),
            runtime: execution,
            routine_id: run.routine_id.into(),
            routine_run_id: run.routine_run_id.into(),
            launch_id: "selected-launch".into(),
        };
        let mut admission = run.admission.clone();
        admission.executor = RoutineExecutionAgent::Agent {
            actor_id: "actor".into(),
            agent: Some("codex".into()),
        };
        #[cfg(target_os = "macos")]
        let boot =
            LocalBootObservation::from_macos_read(execution.machine_id, Uuid::new_v4()).unwrap();
        #[cfg(target_os = "linux")]
        let boot =
            LocalBootObservation::from_linux_read(execution.machine_id, Uuid::new_v4()).unwrap();
        admission.boot_witness =
            Some(RoutineBootWitness::new_bound(scope, boot, physical_binding()).unwrap());
        admission.execution_scope_id = Some(Uuid::new_v4());
        let request = AutomaticAdmission::new(
            "repo",
            original.coordination().clone(),
            NewAdmittedRoutineRun {
                definition: &definition,
                admission: &admission,
                launch_id: Some("selected-launch"),
                ..run
            },
        )
        .unwrap()
        .with_selected_event(Some(&event))
        .unwrap();
        let expiry = date(NEXT).unwrap();
        let (AutomaticAdmitResult::Admitted(record), false) =
            admit_marked_local_acp_fixture(&db, &request, expiry, || Ok(()))
                .await
                .unwrap()
        else {
            panic!("expected original selected event admission");
        };
        assert_eq!(
            event_state(&db).await,
            ("active".into(), Some("selected".into()))
        );
        if change_after_admission {
            sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.sourceKind','changed') WHERE queue_key='queue'")
                .execute(&db).await.unwrap();
        }
        let allowed = permit_marked_local_automatic_action(
            &db,
            ExpectedLocalAutomatic {
                request: &request,
                expires_at: expiry,
                record: &record,
            },
            async || Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(allowed, !change_after_admission);
        assert_eq!(run_count(&db).await, 1);
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
                .fetch_one(&db)
                .await
                .unwrap(),
            if change_after_admission {
                "admitted"
            } else {
                "action_permitted"
            }
        );
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn exact_selected_property_retains_local_repository_witness_and_terminal_event_readback() {
    use super::super::store_state::{
        MarkedRoutineAdmission, MarkedRoutineAdmitResult, RoutineStoreScopeGuard, RoutineStoreState,
    };
    use crate::git::access::PreparedRoutineRepository;
    use crate::index::IndexKey;
    use std::{future::Future, pin::Pin, sync::Arc};
    struct Scope;
    impl RoutineStoreScopeGuard for Scope {
        fn hold<'a>(
            &'a self,
            key: &'a IndexKey,
            space: &'a Path,
        ) -> Pin<
            Box<dyn Future<Output = Result<Box<dyn Send + Sync>, RoutineStoreError>> + Send + 'a>,
        > {
            Box::pin(async move {
                if key.project() != space {
                    return Err(invalid("wrong scope"));
                }
                Ok(Box::new(()) as Box<dyn Send + Sync>)
            })
        }
    }
    for repository_changed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().canonicalize().unwrap();
        let cli = GitCli::detect().unwrap();
        git(&cli, &path, &["init"]).await;
        std::fs::create_dir(path.join(".svode")).unwrap();
        let access = RepositoryAccessState::new();
        let access_store = path.join("access.json");
        let snapshot = access.snapshot(&cli, &path, &access_store).await.unwrap();
        let repository = PreparedRoutineRepository::observe_local(
            &access,
            &cli,
            &path,
            &access_store,
            &snapshot,
        )
        .await
        .unwrap()
        .unwrap();
        // Reopening the same repository is not the original one-use
        // witness. Property permission retains its exact issuer.
        let different_witness = PreparedRoutineRepository::observe_local(
            &access,
            &cli,
            &path,
            &access_store,
            &snapshot,
        )
        .await
        .unwrap()
        .unwrap();
        let key = IndexKey::Root(path.clone());
        let store = RoutineStoreState::protected_initial_open(Arc::new(Scope));
        let db = store.prepare_verified_initial(&key, &path).await.unwrap();
        seed_event(&db).await;
        let template = event_request(repository.repository_id(), "property", runtime());
        let fingerprint = super::super::parser::execution_fingerprint(&template.definition);
        sqlx::query("UPDATE routine_event_queue SET definition_fingerprint=?")
            .bind(&fingerprint)
            .execute(&db)
            .await
            .unwrap();
        let event = operational::next_pending_event(&db, "tasks")
            .await
            .unwrap()
            .unwrap();
        let selected = AutomaticAdmission::new(
            repository.repository_id(),
            template.coordination.clone(),
            NewAdmittedRoutineRun {
                definition_fingerprint: &fingerprint,
                ..template.run().unwrap()
            },
        )
        .unwrap()
        .with_selected_event(Some(&event))
        .unwrap();
        let intent = Uuid::new_v4();
        let admission = property_test_witness(&selected, intent);
        let bound_run = NewAdmittedRoutineRun {
            admission: &admission,
            ..selected.run().unwrap()
        };
        assert!(
            selected
                .bind_prepared_run(
                    "another-repository",
                    selected.coordination().clone(),
                    bound_run.clone()
                )
                .is_err()
        );
        let request = selected
            .bind_prepared_run(
                repository.repository_id(),
                selected.coordination().clone(),
                bound_run,
            )
            .unwrap();
        assert_eq!(request.selected_event(), Some(&event));
        assert_eq!(request.run_key(), selected.run_key());
        let verified = store
            .hold_verified_discovery_store(&key, &path)
            .await
            .unwrap();
        let (MarkedRoutineAdmitResult::LocalPropertyAdmitted(action), None) = verified
            .admit_marked_routine(
                intent,
                &MarkedRoutineAdmission::LocalAutomatic {
                    request: &request,
                    expires_at: date(NEXT).unwrap(),
                },
                &fixture_clearance(&request, &physical_binding()),
                Some(&repository),
                || Ok(()),
            )
            .await
            .unwrap()
        else {
            panic!("original exact local property handoff")
        };
        assert!(action.repository_candidate(None).is_err());
        assert!(
            action
                .repository_candidate(Some(&different_witness))
                .is_err()
        );
        assert!(
            action
                .repository_candidate(Some(&repository))
                .unwrap()
                .is_none()
        );
        assert!(action.remote_candidate().is_none());
        assert_eq!(
            event_state(&db).await,
            ("active".into(), Some("property".into()))
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
                .fetch_one(&db)
                .await
                .unwrap(),
            "admitted"
        );
        if repository_changed {
            git(
                &cli,
                &path,
                &["remote", "add", "origin", "/isolated-fixture-no-remote"],
            )
            .await;
            assert!(
                verified
                    .permit_marked_property_action(intent, *action, Some(&repository), || Ok(()))
                    .await
                    .is_err()
            );
            assert_eq!(
                sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
                    .fetch_one(&db)
                    .await
                    .unwrap(),
                "admitted"
            );
            assert_eq!(
                event_state(&db).await,
                ("active".into(), Some("property".into()))
            );
        } else {
            let permit = verified
                .permit_marked_property_action(intent, *action, Some(&repository), || Ok(()))
                .await
                .unwrap()
                .unwrap();
            assert!(
                verify_permitted_property_action(&db, &permit, request.admission.runtime)
                    .await
                    .unwrap()
            );
            // Exercise the existing core terminal transaction with an
            // isolated fixture outcome, not an actual Page mutation.
            assert_eq!(
                verified
                    .settle_marked_property_action(
                        intent,
                        permit,
                        request.admission.runtime,
                        Ok(()),
                        Some(&repository),
                        || Ok(()),
                    )
                    .await
                    .unwrap(),
                RoutineRunChangeResult::Applied
            );
            assert_eq!(
                event_state(&db).await,
                ("completed".into(), Some("property".into()))
            );
            let record = operational::read_run_by_id(&db, "property")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.terminal_status, Some(RoutineRunTerminalStatus::Done));
        }
    }
}

#[tokio::test]
async fn reconcile_attempt_preserves_permit_boundary_and_never_replays_property() {
    use crate::routines::lifecycle::Interruption;
    for permitted in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let db = pool(&path).await;
        seed_event(&db).await;
        let owner = runtime();
        let req = event_request("repo", "property", owner);
        let AutomaticAdmitResult::Admitted(record) =
            admit_local_automatic(&db, &req, date(LATER).unwrap())
                .await
                .unwrap()
        else {
            panic!()
        };
        if permitted {
            assert!(
                permit_automatic_action(&db, "property", owner)
                    .await
                    .unwrap()
            );
        }
        db.close().await;
        let db = pool(&path).await;
        let recover = || {
            reconcile_attempt(
                &db,
                &record,
                Interruption::OwnerLost,
                date(NEXT).unwrap(),
                || Ok(()),
            )
        };
        let invocation = std::cell::Cell::new(0);
        assert!(
            reconcile_attempt(
                &db,
                &record,
                Interruption::OwnerLost,
                date(NEXT).unwrap(),
                || {
                    invocation.set(invocation.get() + 1);
                    if invocation.get() > 1 {
                        return Err(invalid("lost scope"));
                    }
                    Ok(())
                }
            )
            .await
            .is_err()
        );
        assert_eq!(invocation.get(), 2);
        assert_eq!(event_state(&db).await.0, "active");
        let settled = recover().await.unwrap();
        assert_eq!(
            settled.reason_code,
            Some(if permitted {
                RoutineRunReasonCode::OwnerLost
            } else {
                RoutineRunReasonCode::DispatchFailed
            })
        );
        assert_eq!(
            settled.terminal_status,
            Some(if permitted {
                RoutineRunTerminalStatus::Interrupted
            } else {
                RoutineRunTerminalStatus::Failed
            })
        );
        assert_eq!(
            event_state(&db).await,
            ("failed".into(), Some("property".into()))
        );
        assert_eq!(recover().await.unwrap(), settled);
        assert!(
            !permit_automatic_action(&db, "property", owner)
                .await
                .unwrap()
        );
        assert_eq!(run_count(&db).await, 1);
        assert_eq!(local_claim_count(&db).await, 1);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[tokio::test]
async fn reconcile_remote_preserves_ambiguity_and_only_observes_original_claim() {
    use crate::git::access::PreparedRoutineRepository;
    let remote = Remote::new(false).await;
    let repo = PreparedRoutineRepository::observe(
        &remote.first_state,
        &remote.cli,
        &remote.first,
        &remote.first_store,
        &remote.first_access,
    )
    .await
    .unwrap()
    .unwrap();
    let path = remote.db_path("recover.db");
    let db = pool(&path).await;
    seed_schedule(&db).await;
    let request = schedule_request(repo.repository_id(), "prior", runtime());
    let attempt = remote.prepare(&db, &request, true).await;
    let permit = permit_remote_cas(&db, &attempt, request.admission.runtime)
        .await
        .unwrap()
        .unwrap();
    let observe = |ended: bool| {
        remote_recovery::reconcile_remote(
            &db,
            request.owner_path(),
            request.routine_id(),
            &remote.first,
            &repo,
            move |_| Ok(ended),
            || Ok(()),
            |_| Ok(()),
        )
    };
    assert!(observe(true).await.unwrap().is_none());
    assert_eq!(pending_remote_claims(&db).await.unwrap().len(), 1);
    assert_eq!(run_count(&db).await, 0);
    // Only the original sender can publish the delayed CAS.
    assert!(proof(remote.claim(permit, true).await).won());
    assert!(observe(false).await.unwrap().is_none());
    assert!(observe(true).await.unwrap().is_some());
    assert!(observe(true).await.unwrap().is_none());
    let row = operational::read_run_by_id(&db, "prior")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.reason_code, Some(RoutineRunReasonCode::DispatchFailed));
    assert!(
        !permit_automatic_action(&db, "prior", request.admission.runtime)
            .await
            .unwrap()
    );
    assert!(pending_remote_claims(&db).await.unwrap().is_empty());
    assert_eq!(run_count(&db).await, 1);
    assert_eq!(current_schedule(&db).await, schedule_state(CLAIM, NEXT));
}
