use super::*;
use crate::git::access::{
    RepositoryAccessSnapshot, RepositoryAccessState, RoutineClaimObservation, RoutineClaimResult,
};
use crate::git::cli::GitCli;
use crate::routines::model::{
    CollectionEvent, MissedRuns, RoutineAction, RoutineActionTarget, RoutineExecutionAgent,
    RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunInitiator, RoutineRunLaunch,
    RoutineTimeBasis,
};
use crate::routines::schedule::ScheduleOccurrence;
use crate::routines::storage;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const BEFORE: &str = "2026-12-05T08:45:00Z";
const DUE: &str = "2026-12-05T09:00:00Z";
const CLAIM: &str = "2026-12-05T09:00:01Z";
const LATER: &str = "2026-12-05T09:01:00Z";
const NEXT: &str = "2026-12-05T10:00:00Z";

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
    sqlx::query("ALTER TABLE routine_runs DROP COLUMN scope_cessation_at")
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
                assert_eq!(run.admission.as_ref(), Some(&request.admission));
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
        let mut admission = run.admission.clone();
        admission.executor = RoutineExecutionAgent::Agent {
            actor_id: "actor".into(),
            agent: Some("codex".into()),
        };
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
        let AutomaticAdmitResult::Admitted(record) =
            admit_local_automatic(&db, &request, expiry).await.unwrap()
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
        let allowed = permit_automatic_action_inner(
            &db,
            &record.routine_run_id,
            execution,
            None,
            Some(ExpectedAutomatic::Local(ExpectedLocalAutomatic {
                request: &request,
                expires_at: expiry,
                record: &record,
            })),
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
