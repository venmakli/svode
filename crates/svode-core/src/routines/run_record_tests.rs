use super::*;
use crate::routines::boot_witness::{
    LocalBootObservation, RoutineBootScope, RoutineBootWitness, RoutinePhysicalBootBinding,
};
use crate::routines::model::{
    CollectionEvent, RoutineActionTarget, RoutineLiveEvidence, RoutinePendingInputKind,
};
use crate::routines::storage;
use crate::runtime::identity::CallerIdentity;

const ACCEPTED: &str = "2026-12-05T12:00:00Z";
const LATER: &str = "2026-12-05T12:00:01Z";
const ENDED: &str = "2026-12-05T12:00:02Z";

fn physical_binding() -> RoutinePhysicalBootBinding {
    RoutinePhysicalBootBinding::new(
        "p-1-1".into(),
        "p-1-2".into(),
        "p-1-3".into(),
        "p-1-4".into(),
    )
    .unwrap()
}

fn time(value: &str) -> DateTime<Utc> {
    value.parse().unwrap()
}

fn owner() -> RoutineOwnerDescriptor {
    RoutineOwnerDescriptor {
        kind: RoutineOwnerKind::Project,
        space_id: "root".into(),
        owner_path: ".".into(),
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
        body: "Example".into(),
    }
}

fn metadata() -> RoutineRunAdmission {
    RoutineRunAdmission {
        project_id: "project".into(),
        owner: owner(),
        executor: RoutineExecutionAgent::Agent {
            actor_id: "actor".into(),
            agent: Some("codex".into()),
        },
        trigger: RoutineExecutionTrigger::Manual,
        initiator: RoutineRunInitiator::Explicit {
            caller: CallerIdentity {
                participant_id: Uuid::new_v4(),
                device_id: Uuid::new_v4(),
            },
        },
        runtime: RoutineExecutionOwner {
            machine_id: Uuid::new_v4(),
            instance_id: Uuid::new_v4(),
        },
        manual_request: None,
        boot_witness: None,
        execution_scope_id: None,
        property_owner_boot_witness: None,
    }
}

fn run<'a>(
    id: &'a str,
    definition: &'a RoutineDefinition,
    admission: &'a RoutineRunAdmission,
    key: Option<Uuid>,
) -> NewAdmittedRoutineRun<'a> {
    NewAdmittedRoutineRun {
        routine_run_id: id,
        routine_id: "routine",
        definition_fingerprint: "fingerprint",
        definition,
        admission,
        operation_key: key,
        launch_id: Some(id),
        accepted_at: time(ACCEPTED),
    }
}

async fn pool(path: &std::path::Path) -> SqlitePool {
    storage::open_pool(path, false).await.unwrap().pool
}

async fn record(pool: &SqlitePool, id: &str) -> RoutineRunRecord {
    read_run_by_id(pool, id).await.unwrap().unwrap()
}

#[tokio::test]
async fn history_page_keeps_qualified_cursor_same_timestamp_legacy_skip_and_remote_time() {
    let temp = tempfile::tempdir().unwrap();
    let db = pool(&temp.path().join("routines.db")).await;
    let admission = metadata();
    let scope = RoutineHistorySource {
        machine_id: admission.runtime.machine_id,
        project_id: admission.project_id.clone(),
        owner: admission.owner.clone(),
        routine_id: "routine".into(),
    };
    let def = definition();
    let definition_json = serde_json::to_string(&def).unwrap();
    let legacy = |id| NewRoutineRun {
        routine_run_id: id,
        routine_id: "routine",
        owner_path: ".",
        trigger_type: "manual",
        definition_fingerprint: "old",
        definition_json: &definition_json,
        launch_id: id,
        source: "codex",
        source_session_id: None,
        agent_session_id: "same-native-id",
        created_at: ACCEPTED,
        launch: &RoutineRunLaunch::Acp,
    };
    for id in ["legacy-a", "legacy-b"] {
        create_run(&db, legacy(id)).await.unwrap();
    }
    record_terminal_outcome(
        &db,
        "legacy-a",
        RoutineRunTerminalStatus::Stopped,
        None,
        "cancelled",
        ENDED,
    )
    .await
    .unwrap();
    admit_run(&db, run("new-run", &def, &admission, Some(Uuid::new_v4())))
        .await
        .unwrap();
    let skip = RoutineSkipRecord::new(time(LATER), RoutineSkipReason::ActiveRunOverlap);
    let mut tx = db.begin().await.unwrap();
    record_skip_on(&mut tx, ".", "routine", &skip)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let page = read_history_page(&db, scope.clone(), None, 1, |_| false)
        .await
        .unwrap();
    assert!(!page.complete);
    assert_eq!(page.entries[0].routine_run_id, "new-run");
    assert_eq!(page.latest_skip, Some(skip.clone()));
    assert_eq!(page.entries[0].outcome, None);
    assert_eq!(page.entries[0].live_state, None);
    assert_eq!(page.entries[0].runtime, Some(admission.runtime));
    assert!(
        matches!(&page.latest, Some(RoutineHistoryLatest::Local { run }) if **run == page.entries[0])
    );
    let live = read_history_page(&db, scope.clone(), None, 1, |_| {
        crate::routines::lifecycle::ExecutionEvidence::Work
    })
    .await
    .unwrap();
    assert_eq!(
        live.entries[0].live_state,
        Some(RoutineRunLiveState::Running)
    );

    let page_two = read_history_page(&db, scope.clone(), page.next_cursor.as_ref(), 1, |_| false)
        .await
        .unwrap();
    assert_eq!(page_two.entries[0].routine_run_id, "legacy-b");
    assert_eq!(
        page_two.entries[0].outcome,
        Some(RoutineRunTerminalStatus::Unknown)
    );
    assert!(page_two.entries[0].runtime.is_none());
    assert!(page_two.entries[0].initiator.is_none());
    let final_page =
        read_history_page(&db, scope.clone(), page_two.next_cursor.as_ref(), 1, |_| {
            false
        })
        .await
        .unwrap();
    assert_eq!(final_page.entries[0].routine_run_id, "legacy-a");
    assert_eq!(
        final_page.entries[0].outcome,
        Some(RoutineRunTerminalStatus::Stopped)
    );
    assert!(final_page.complete && final_page.next_cursor.is_none());

    record_remote_claim(&db, ".", "routine", "remote-key", "fp", "other", ENDED)
        .await
        .unwrap();
    let remote = read_history_page(&db, scope.clone(), None, 100, |_| false)
        .await
        .unwrap();
    assert_eq!(
        remote.latest,
        Some(RoutineHistoryLatest::Remote {
            claimed_at: ENDED.into()
        })
    );
    assert_eq!(remote.entries.len(), 3);
    let mut other = scope.clone();
    other.machine_id = Uuid::new_v4();
    assert!(
        read_history_page(&db, other.clone(), None, 100, |_| false)
            .await
            .is_err()
    );
    assert!(
        read_history_page(&db, other.clone(), page.next_cursor.as_ref(), 1, |_| false)
            .await
            .is_err()
    );
    assert!(
        read_history_page(&db, scope.clone(), None, 101, |_| false)
            .await
            .is_err()
    );
    let other_db = pool(&temp.path().join("other.db")).await;
    create_run(&other_db, legacy("legacy-b")).await.unwrap();
    let other_page = read_history_page(&other_db, other, None, 1, |_| false)
        .await
        .unwrap();
    assert_eq!(
        other_page.entries[0].routine_run_id,
        page_two.entries[0].routine_run_id
    );
    assert_ne!(other_page.source, page_two.source);
    let before_close = read_history_page(&db, scope.clone(), None, 100, |_| false)
        .await
        .unwrap();
    db.close().await;
    let db = pool(&temp.path().join("routines.db")).await;
    assert_eq!(
        read_history_page(&db, scope, None, 100, |_| false)
            .await
            .unwrap(),
        before_close
    );
}

#[tokio::test]
async fn durable_key_returns_original_attempt_after_restart_and_rejects_mismatch() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let first = pool(&path).await;
    let def = definition();
    let admission = metadata();
    let key = Uuid::new_v4();
    let RoutineRunAdmitResult::Admitted(accepted) =
        admit_run(&first, run("accepted", &def, &admission, Some(key)))
            .await
            .unwrap()
    else {
        panic!("expected a record");
    };
    assert_eq!(accepted.admission.as_ref(), Some(&admission));
    assert_eq!(
        accepted.definition_json,
        serde_json::to_string(&def).unwrap()
    );
    assert_eq!(accepted.definition_fingerprint, "fingerprint");
    assert_eq!(accepted.created_at, ACCEPTED);
    assert_eq!(accepted.trigger_type, "manual");
    assert_eq!(accepted.operation_key, Some(key));
    assert_eq!(accepted.launch_id, "accepted");
    assert_eq!(accepted.agent_session_id, "codex:launch:accepted");
    assert!(accepted.source_session_id.is_none());
    assert_eq!(accepted.session_status.as_deref(), Some("running"));
    assert!(accepted.blocks_relaunch(&RoutineLiveEvidence::default()));
    assert!(!accepted.to_ref(&RoutineLiveEvidence::default()).active);
    assert_eq!(
        accepted.historical_outcome(&RoutineLiveEvidence::default()),
        None
    );
    first.close().await;

    let second = pool(&path).await;
    let mut another_instance = admission.clone();
    another_instance.runtime.instance_id = Uuid::new_v4();
    let RoutineRunInitiator::Explicit { caller } = &mut another_instance.initiator else {
        unreachable!();
    };
    caller.device_id = Uuid::new_v4();
    assert_eq!(
        admit_run(
            &second,
            run("duplicate", &def, &another_instance, Some(key))
        )
        .await
        .unwrap(),
        RoutineRunAdmitResult::Existing(accepted.clone())
    );
    assert_eq!(
        read_run_by_key(&second, &owner(), "routine", key)
            .await
            .unwrap(),
        Some(accepted.clone())
    );
    assert!(
        read_run_by_id(&second, "duplicate")
            .await
            .unwrap()
            .is_none()
    );

    let mut wrong = run("duplicate", &def, &another_instance, Some(key));
    wrong.definition_fingerprint = "changed";
    assert_eq!(
        admit_run(&second, wrong).await.unwrap(),
        RoutineRunAdmitResult::KeyMismatch
    );
    let mut another_participant = another_instance;
    let RoutineRunInitiator::Explicit { caller } = &mut another_participant.initiator else {
        unreachable!();
    };
    caller.participant_id = Uuid::new_v4();
    assert_eq!(
        admit_run(
            &second,
            run("duplicate", &def, &another_participant, Some(key))
        )
        .await
        .unwrap(),
        RoutineRunAdmitResult::KeyMismatch
    );
}

#[tokio::test]
async fn bound_manual_key_compares_original_parameters_not_today_definition() {
    use crate::routines::model::{RoutineManualProjection, RoutineManualRequest};
    for expected_fingerprint in [None, Some("source-fingerprint".to_owned())] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let left = pool(&path).await;
        let right = pool(&path).await;
        let def = definition();
        let mut admission = metadata();
        admission.manual_request = Some(RoutineManualRequest {
            confirmed_previous_run_id: None,
            projection: RoutineManualProjection::Interface,
            expected_fingerprint: expected_fingerprint.clone(),
        });
        let key = Uuid::new_v4();
        // Both native SQLite connections contest one key. The original
        // request, not a freshly selected effective fingerprint, binds it.
        let changed = RoutineDefinition {
            body: "Changed".into(),
            ..def.clone()
        };
        let different_today = NewAdmittedRoutineRun {
            definition_fingerprint: "different-execution-fingerprint",
            ..run("right", &changed, &admission, Some(key))
        };
        // An explicit source fingerprint cannot have been accepted against
        // two different definitions by the real selector. Exercise changed
        // effective selection during the first race only for omitted input.
        let contender = if expected_fingerprint.is_none() {
            different_today.clone()
        } else {
            run("right", &def, &admission, Some(key))
        };
        let (first, second) = tokio::join!(
            admit_run(&left, run("left", &def, &admission, Some(key))),
            admit_run(&right, contender)
        );
        let accepted = match (first.unwrap(), second.unwrap()) {
            (RoutineRunAdmitResult::Admitted(a), RoutineRunAdmitResult::Existing(b))
            | (RoutineRunAdmitResult::Existing(b), RoutineRunAdmitResult::Admitted(a)) => {
                assert_eq!(a, b);
                a
            }
            _ => panic!("one exact bound key admission"),
        };
        assert_eq!(
            admit_run(&right, different_today.clone()).await.unwrap(),
            RoutineRunAdmitResult::Existing(accepted.clone()),
        );
        let mut wrong_expected = admission.clone();
        wrong_expected
            .manual_request
            .as_mut()
            .unwrap()
            .expected_fingerprint = if expected_fingerprint.is_some() {
            None
        } else {
            Some("source-fingerprint".into())
        };
        let mut wrong_projection = admission.clone();
        wrong_projection.manual_request.as_mut().unwrap().projection =
            RoutineManualProjection::Agent;
        let mut unbound = admission.clone();
        unbound.manual_request = None;
        let mut wrong_instance = admission.clone();
        wrong_instance.runtime.instance_id = Uuid::new_v4();
        let mut wrong_participant = admission.clone();
        let RoutineRunInitiator::Explicit { caller } = &mut wrong_participant.initiator else {
            unreachable!();
        };
        caller.participant_id = Uuid::new_v4();
        for wrong in [
            &wrong_expected,
            &wrong_projection,
            &unbound,
            &wrong_instance,
            &wrong_participant,
        ] {
            assert_eq!(
                admit_run(&right, run("mismatch", &def, wrong, Some(key)))
                    .await
                    .unwrap(),
                RoutineRunAdmitResult::KeyMismatch,
            );
        }
        assert!(read_run_by_id(&right, "mismatch").await.unwrap().is_none());
        assert_eq!(record(&right, &accepted.routine_run_id).await, accepted);
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM routine_runs")
            .fetch_one(&right)
            .await
            .unwrap();
        assert_eq!(count, 1);

        let encoded = serde_json::to_value(&admission).unwrap();
        assert_eq!(encoded["manualRequest"]["projection"], "interface");
        assert_eq!(
            encoded["manualRequest"]["expectedFingerprint"],
            serde_json::to_value(expected_fingerprint).unwrap(),
        );
        assert_eq!(
            serde_json::from_value::<RoutineRunAdmission>(encoded).unwrap(),
            admission,
        );
    }
}

#[tokio::test]
async fn bound_manual_key_never_acquires_authority_from_legacy_or_invalid_metadata() {
    use crate::routines::model::{RoutineManualProjection, RoutineManualRequest};
    let temp = tempfile::tempdir().unwrap();
    let db = pool(&temp.path().join("routines.db")).await;
    let def = definition();
    let legacy = metadata();
    let key = Uuid::new_v4();
    let RoutineRunAdmitResult::Admitted(original) =
        admit_run(&db, run("legacy", &def, &legacy, Some(key)))
            .await
            .unwrap()
    else {
        panic!("legacy row");
    };
    let encoded = serde_json::to_value(&legacy).unwrap();
    assert!(encoded.get("manualRequest").is_none());
    assert_eq!(
        serde_json::from_value::<RoutineRunAdmission>(encoded).unwrap(),
        legacy
    );
    for incomplete in [
        serde_json::json!({"projection": "interface"}),
        serde_json::json!({"expectedFingerprint": null}),
        serde_json::json!({"projection": "other", "expectedFingerprint": null}),
    ] {
        assert!(serde_json::from_value::<RoutineManualRequest>(incomplete).is_err());
    }
    let mut bound = legacy.clone();
    bound.manual_request = Some(RoutineManualRequest {
        confirmed_previous_run_id: None,
        projection: RoutineManualProjection::Interface,
        expected_fingerprint: None,
    });
    assert_eq!(
        admit_run(&db, run("new", &def, &bound, Some(key)))
            .await
            .unwrap(),
        RoutineRunAdmitResult::KeyMismatch,
    );
    assert!(validate_admission(&run("no-key", &def, &bound, None)).is_err());
    for invalid in ["", " ", " source"] {
        bound.manual_request.as_mut().unwrap().expected_fingerprint = Some(invalid.into());
        assert!(validate_admission(&run("invalid", &def, &bound, Some(key))).is_err());
    }
    use crate::routines::model::{MissedRuns, RoutineTimeBasis};
    let schedule = RoutineDefinition {
        trigger: RoutineTrigger::Schedule {
            cron: "0 8 * * *".into(),
            time_basis: RoutineTimeBasis::Local,
            missed_runs: MissedRuns::Skip,
        },
        ..def.clone()
    };
    let mut automatic = legacy.clone();
    automatic.trigger = RoutineExecutionTrigger::Schedule {
        nominal_civil_time: "2026-12-05T12:00".into(),
        due_at: ACCEPTED.into(),
    };
    automatic.initiator = RoutineRunInitiator::Automatic {
        participant_id: legacy.initiator.participant_id(),
    };
    assert!(validate_admission(&run("automatic", &schedule, &automatic, None)).is_ok());
    automatic.manual_request = Some(RoutineManualRequest {
        confirmed_previous_run_id: None,
        projection: RoutineManualProjection::Interface,
        expected_fingerprint: None,
    });
    assert!(validate_admission(&run("automatic", &schedule, &automatic, None)).is_err());
    assert_eq!(record(&db, "legacy").await, original);
    assert!(read_run_by_id(&db, "new").await.unwrap().is_none());
}

#[tokio::test]
async fn admission_is_atomic_against_independent_connections_and_transaction_rollback() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let left = pool(&path).await;
    let right = pool(&path).await;
    let def = definition();
    let first_owner = metadata();
    let mut second_owner = first_owner.clone();
    second_owner.runtime.instance_id = Uuid::new_v4();

    // A subsequent claim/queue failure must roll back the accepted record.
    let mut transaction = left.begin_with("BEGIN IMMEDIATE").await.unwrap();
    assert!(matches!(
        admit_run_in_transaction(&mut transaction, run("rollback", &def, &first_owner, None))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    transaction.rollback().await.unwrap();
    assert!(read_run_by_id(&right, "rollback").await.unwrap().is_none());

    let (a, b) = tokio::join!(
        admit_run(&left, run("left", &def, &first_owner, Some(Uuid::new_v4()))),
        admit_run(
            &right,
            run("right", &def, &second_owner, Some(Uuid::new_v4()))
        )
    );
    match (a.unwrap(), b.unwrap()) {
        (RoutineRunAdmitResult::Admitted(first), RoutineRunAdmitResult::Unsettled(second))
        | (RoutineRunAdmitResult::Unsettled(second), RoutineRunAdmitResult::Admitted(first)) => {
            assert_eq!(first, second);
        }
        other => panic!("expected one admission, got {other:?}"),
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
            .fetch_one(&left)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn first_settlement_wins_and_link_reconciliation_does_not_change_outcome() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let left = pool(&path).await;
    let right = pool(&path).await;
    let def = definition();
    let admission = metadata();
    let writer = admission.runtime;
    let key = Uuid::new_v4();
    admit_run(&left, run("run", &def, &admission, Some(key)))
        .await
        .unwrap();

    let foreign = RoutineExecutionOwner {
        instance_id: Uuid::new_v4(),
        ..writer
    };
    let change = |state| RoutineRunChange::State(state);
    assert_eq!(
        change_admitted_run(
            &right,
            "run",
            foreign,
            time(LATER),
            change(RoutineRunLiveState::RequiresAction)
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::WrongOwner
    );
    assert_eq!(
        change_admitted_run(
            &left,
            "run",
            writer,
            time(LATER),
            RoutineRunChange::FirstPrompt
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert_eq!(
        change_admitted_run(
            &left,
            "run",
            writer,
            time(LATER),
            change(RoutineRunLiveState::RequiresAction)
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert_eq!(
        record(&left, "run").await.session_status.as_deref(),
        Some("requires_action")
    );
    assert_eq!(
        change_admitted_run(
            &right,
            "run",
            writer,
            time(ACCEPTED),
            change(RoutineRunLiveState::Running)
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    let (a, b) = tokio::join!(
        change_admitted_run(
            &left,
            "run",
            writer,
            time(ENDED),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Done,
                reason: None,
                detail: None,
                refusal: None,
            }
        ),
        change_admitted_run(
            &right,
            "run",
            writer,
            time(ENDED),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Stopped,
                reason: Some(RoutineRunReasonCode::Cancelled),
                detail: Some("explicit stop"),
                refusal: None,
            }
        )
    );
    assert!(matches!(
        (a.unwrap(), b.unwrap()),
        (
            RoutineRunChangeResult::Applied,
            RoutineRunChangeResult::Settled
        ) | (
            RoutineRunChangeResult::Settled,
            RoutineRunChangeResult::Applied
        )
    ));
    let terminal = record(&left, "run").await;
    assert_eq!(terminal.first_prompt_at.as_deref(), Some(LATER));
    assert_eq!(terminal.terminal_observed_at.as_deref(), Some(ENDED));
    assert!(!terminal.blocks_relaunch(&RoutineLiveEvidence::default()));
    assert_eq!(
        change_admitted_run(
            &right,
            "run",
            writer,
            time(ENDED),
            change(RoutineRunLiveState::Running)
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Settled,
    );
    // The existing legacy entrypoints cannot alter the new row.
    record_terminal_outcome(
        &right,
        "run",
        RoutineRunTerminalStatus::Failed,
        None,
        "late",
        LATER,
    )
    .await
    .unwrap();
    reconcile_agent_session(&right, "run", "wrong", "codex:wrong", "active", LATER)
        .await
        .unwrap();
    assert_eq!(record(&left, "run").await, terminal);

    assert_eq!(
        change_admitted_run(
            &right,
            "run",
            writer,
            time(ENDED),
            RoutineRunChange::LinkSession {
                source_session_id: "real",
                agent_session_id: "codex:real",
            }
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let linked = record(&left, "run").await;
    let mut expected = terminal;
    expected.source_session_id = Some("real".into());
    expected.agent_session_id = "codex:real".into();
    assert_eq!(linked, expected);
    assert_eq!(
        change_admitted_run(
            &right,
            "run",
            writer,
            time(ENDED),
            RoutineRunChange::LinkSession {
                source_session_id: "other",
                agent_session_id: "codex:other",
            }
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        admit_run(&left, run("duplicate", &def, &admission, Some(key)))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Existing(linked)
    );
    assert!(matches!(
        admit_run(&left, run("new", &def, &admission, Some(Uuid::new_v4())))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
}

#[tokio::test]
async fn needs_input_keeps_closed_reason_and_bounded_utf8_detail() {
    let temp = tempfile::tempdir().unwrap();
    let pool = pool(&temp.path().join("routines.db")).await;
    let admission = metadata();
    admit_run(&pool, run("run", &definition(), &admission, None))
        .await
        .unwrap();

    assert_eq!(
        change_admitted_run(
            &pool,
            "run",
            admission.runtime,
            time(LATER),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Unknown,
                reason: None,
                detail: None,
                refusal: None,
            }
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        change_admitted_run(
            &pool,
            "run",
            admission.runtime,
            time(ENDED),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::NeedsInput,
                reason: Some(RoutineRunReasonCode::WaitLimit {
                    kind: RoutinePendingInputKind::Question,
                    subject: "文".repeat(600)
                }),
                detail: Some(&"😊".repeat(600)),
                refusal: None,
            }
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let settled = record(&pool, "run").await;
    assert_eq!(
        settled.terminal_status,
        Some(RoutineRunTerminalStatus::NeedsInput)
    );
    assert!(settled.terminal_reason.unwrap().len() <= REASON_TEXT_BYTES);
    let Some(RoutineRunReasonCode::WaitLimit { kind, subject }) = settled.reason_code else {
        panic!()
    };
    assert_eq!(kind, RoutinePendingInputKind::Question);
    assert!(subject.len() <= REASON_TEXT_BYTES);
}

#[tokio::test]
async fn property_action_keeps_trigger_target_and_has_no_session_link() {
    let temp = tempfile::tempdir().unwrap();
    let pool = pool(&temp.path().join("routines.db")).await;
    let mut def = definition();
    def.trigger = RoutineTrigger::Event {
        event: CollectionEvent::FieldChanged,
        match_: None,
    };
    def.action = RoutineAction::UpdateProperties {
        target: RoutineActionTarget::TriggerItem,
        set: std::collections::BTreeMap::new(),
    };
    let mut admission = metadata();
    admission.owner = RoutineOwnerDescriptor {
        kind: RoutineOwnerKind::Collection,
        space_id: "space-one".into(),
        owner_path: "tasks".into(),
    };
    admission.executor = RoutineExecutionAgent::Runtime;
    admission.trigger = RoutineExecutionTrigger::Event {
        event: CollectionEvent::FieldChanged,
        entry_path: "tasks/one.md".into(),
    };
    admission.initiator = RoutineRunInitiator::Automatic {
        participant_id: Uuid::new_v4(),
    };

    let mut new = run("property-run", &def, &admission, None);
    new.launch_id = None;
    let RoutineRunAdmitResult::Admitted(accepted) = admit_run(&pool, new).await.unwrap() else {
        panic!()
    };
    use crate::routines::lifecycle::{ExecutionEvidence, RunState};
    assert_eq!(
        accepted.run_state(ExecutionEvidence::Work),
        RunState::Active(RoutineRunLiveState::Running)
    );
    assert_eq!(
        accepted.run_state(ExecutionEvidence::OriginalTurn(
            RoutineRunLiveState::Running
        )),
        RunState::Unverified
    );
    assert_eq!(accepted.admission.as_ref(), Some(&admission));
    assert_eq!(accepted.launch, RoutineRunLaunch::Runtime);
    assert!(accepted.source_session_id.is_none());
    assert!(accepted.agent_session_id.is_empty());
    assert!(
        runs_by_launch_identity(&pool, &["property-run".into()], &[String::new()])
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        change_admitted_run(
            &pool,
            "property-run",
            admission.runtime,
            time(LATER),
            RoutineRunChange::FirstPrompt
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        change_admitted_run(
            &pool,
            "property-run",
            admission.runtime,
            time(ENDED),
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
        record(&pool, "property-run").await.terminal_status,
        Some(RoutineRunTerminalStatus::Done)
    );
    let page = read_history_page(
        &pool,
        RoutineHistorySource {
            machine_id: admission.runtime.machine_id,
            project_id: admission.project_id.clone(),
            owner: admission.owner.clone(),
            routine_id: "routine".into(),
        },
        None,
        8,
        |_| false,
    )
    .await
    .unwrap();
    let entry = &page.entries[0];
    assert_eq!(entry.action, Some(RoutineActionType::UpdateProperties));
    assert_eq!(entry.trigger, Some(admission.trigger));
    assert_eq!(entry.executor, Some(RoutineExecutionAgent::Runtime));
    assert!(entry.session.is_none());
    assert_eq!(entry.outcome, Some(RoutineRunTerminalStatus::Done));
}

#[tokio::test]
async fn original_schema_and_readers_remain_compatible_without_activating_writers() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let original = pool(&path).await;
    for statement in [
        "DROP INDEX idx_routine_runs_operation_key",
        "DROP INDEX idx_routine_runs_unsettled",
        "ALTER TABLE routine_runs DROP COLUMN admission_json",
        "ALTER TABLE routine_runs DROP COLUMN operation_key",
        "ALTER TABLE routine_runs DROP COLUMN first_prompt_at",
        "ALTER TABLE routine_runs DROP COLUMN reason_code_json",
        "ALTER TABLE routine_runs DROP COLUMN execution_scope_json",
        "ALTER TABLE routine_runs DROP COLUMN scope_cessation_at",
    ] {
        sqlx::query(statement).execute(&original).await.unwrap();
    }
    // Exact version-1 insert shape from the previous writer (not using new API).
    let old_insert = "INSERT INTO routine_runs (routine_run_id, routine_id, owner_path, trigger_type, definition_fingerprint, definition_json, launch_id, source, agent_session_id, created_at, updated_at, launch_transport, terminal_status) VALUES (?, 'legacy', '.', 'manual', 'old', '{}', ?, 'codex', 'codex:old', ?, ?, 'acp', ?)";
    for (id, status) in [("old-pending", None), ("old-stopped", Some("stopped"))] {
        sqlx::query(old_insert)
            .bind(id)
            .bind(id)
            .bind(ACCEPTED)
            .bind(ACCEPTED)
            .bind(status)
            .execute(&original)
            .await
            .unwrap();
    }
    original.close().await;
    let (a, b) = tokio::join!(pool(&path), pool(&path));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
            .fetch_one(&a)
            .await
            .unwrap(),
        1
    );
    let pending = record(&a, "old-pending").await;
    assert!(pending.admission.is_none());
    let scope = boot_scope(&metadata(), "old-pending");
    assert_eq!(
        recover_admitted_run_after_boot(
            &a,
            &scope,
            &physical_binding(),
            LocalBootObservation::from_linux_read(scope.runtime.machine_id, Uuid::new_v4()),
            time(ENDED),
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::WrongOwner
    );
    assert_eq!(record(&a, "old-pending").await, pending);
    assert_eq!(pending.trigger_type, "manual");
    assert!(pending.terminal_status.is_none());
    assert_eq!(
        pending.historical_outcome(&RoutineLiveEvidence::default()),
        Some(RoutineRunTerminalStatus::Unknown)
    );
    assert_eq!(
        record(&b, "old-stopped")
            .await
            .historical_outcome(&RoutineLiveEvidence::default()),
        Some(RoutineRunTerminalStatus::Stopped)
    );

    let admission = metadata();
    admit_run(
        &a,
        run("new", &definition(), &admission, Some(Uuid::new_v4())),
    )
    .await
    .unwrap();
    // The exact old SELECT projection still reads its columns. Legacy
    // writer admission is gated separately, not claimed safe here.
    let legacy_read = sqlx::query(
        "SELECT routine_run_id, routine_id, owner_path, launch_id, source, source_session_id, agent_session_id, created_at, terminal_status, terminal_exit_code, terminal_reason, terminal_observed_at, session_status, launch_transport, terminal_choice, terminal_choice_detail, launch_refusal FROM routine_runs WHERE routine_run_id = 'new'"
    ).fetch_one(&b).await.unwrap();
    assert_eq!(legacy_read.get::<String, _>("launch_id"), "new");
    assert_eq!(
        legacy_read.get::<Option<String>, _>("terminal_status"),
        None
    );
    // Earlier writers can still create legacy records while no new writer is activated.
    sqlx::query(old_insert)
        .bind("old-after-upgrade")
        .bind("old-after-upgrade")
        .bind(ACCEPTED)
        .bind(ACCEPTED)
        .bind("stopped")
        .execute(&b)
        .await
        .unwrap();
    assert!(record(&a, "old-after-upgrade").await.admission.is_none());
}

#[tokio::test]
async fn damaged_new_metadata_does_not_become_a_legacy_row_or_unblock() {
    let temp = tempfile::tempdir().unwrap();
    let pool = pool(&temp.path().join("routines.db")).await;
    let admission = metadata();
    admit_run(&pool, run("run", &definition(), &admission, None))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE routine_runs SET admission_json = 'invalid json' WHERE routine_run_id = 'run'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(read_run_by_id(&pool, "run").await.is_err());
    assert!(
        admit_run(&pool, run("next", &definition(), &admission, None))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn execution_records_stay_in_existing_git_ignored_operational_database() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    crate::git::ops::ensure_svode_gitignore(root).unwrap();
    let path = storage::database_path(root);
    let pool = pool(&path).await;
    admit_run(
        &pool,
        run("run", &definition(), &metadata(), Some(Uuid::new_v4())),
    )
    .await
    .unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["check-ignore", "-q", ".svode/routines.db"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn scheduled_claim_keeps_nominal_trigger_and_pre_prompt_refusal() {
    use crate::routines::model::{MissedRuns, RoutineLaunchRefusalReason, RoutineTimeBasis};
    let temp = tempfile::tempdir().unwrap();
    let pool = pool(&temp.path().join("routines.db")).await;
    let mut def = definition();
    def.trigger = RoutineTrigger::Schedule {
        cron: "0 9 * * *".into(),
        time_basis: RoutineTimeBasis::Fixed {
            timezone: "UTC".into(),
        },
        missed_runs: MissedRuns::RunOnce,
    };
    let mut admission = metadata();
    admission.trigger =
        RoutineExecutionTrigger::from(&crate::routines::schedule::ScheduleOccurrence {
            nominal_civil_time: "2026-12-05T09:00".into(),
            due_at: time("2026-12-05T09:00:00Z"),
        });
    admission.initiator = RoutineRunInitiator::Automatic {
        participant_id: Uuid::new_v4(),
    };
    admit_run(&pool, run("scheduled", &def, &admission, None))
        .await
        .unwrap();
    let refusal = RoutineLaunchRefusal::new(
        RoutineLaunchRefusalReason::ConnectionFailed,
        None,
        Some("codex".into()),
    )
    .with_detail("provider unavailable");
    assert_eq!(
        change_admitted_run(
            &pool,
            "scheduled",
            admission.runtime,
            time(LATER),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Failed,
                reason: Some(RoutineRunReasonCode::LaunchRefused {
                    reason: refusal.reason
                }),
                detail: None,
                refusal: Some(&refusal),
            }
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let failed = record(&pool, "scheduled").await;
    assert_eq!(failed.admission.as_ref(), Some(&admission));
    assert_eq!(failed.trigger_type, "schedule");
    assert_eq!(
        failed.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert_eq!(failed.launch_refusal.as_ref(), Some(&refusal));
    assert_eq!(failed.first_prompt_at, None);
    assert_eq!(failed.agent_session_id, "codex:launch:scheduled");
}

#[tokio::test]
async fn interrupted_is_distinct_from_human_stop_and_unknown() {
    let temp = tempfile::tempdir().unwrap();
    let pool = pool(&temp.path().join("routines.db")).await;
    let admission = metadata();
    admit_run(&pool, run("run", &definition(), &admission, None))
        .await
        .unwrap();
    assert_eq!(
        change_admitted_run(
            &pool,
            "run",
            admission.runtime,
            time(LATER),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Interrupted,
                reason: Some(RoutineRunReasonCode::Cancelled),
                detail: None,
                refusal: None,
            }
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        change_admitted_run(
            &pool,
            "run",
            admission.runtime,
            time(ENDED),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Interrupted,
                reason: Some(RoutineRunReasonCode::RuntimeStopped),
                detail: None,
                refusal: None,
            }
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert_eq!(
        record(&pool, "run")
            .await
            .historical_outcome(&RoutineLiveEvidence::default()),
        Some(RoutineRunTerminalStatus::Interrupted)
    );
}

fn boot_scope(admission: &RoutineRunAdmission, run_id: &str) -> RoutineBootScope {
    RoutineBootScope {
        project_id: admission.project_id.clone(),
        owner: admission.owner.clone(),
        runtime: admission.runtime,
        routine_id: "routine".into(),
        routine_run_id: run_id.into(),
        launch_id: run_id.into(),
    }
}

#[derive(Clone, Copy)]
enum BootPlatform {
    MacOs,
    Linux,
}

impl BootPlatform {
    const ALL: [Self; 2] = [Self::MacOs, Self::Linux];

    fn observe(self, machine: Uuid, boot: Uuid) -> Option<LocalBootObservation> {
        match self {
            Self::MacOs => LocalBootObservation::from_macos_read(machine, boot),
            Self::Linux => LocalBootObservation::from_linux_read(machine, boot),
        }
    }

    fn other(self) -> Self {
        match self {
            Self::MacOs => Self::Linux,
            Self::Linux => Self::MacOs,
        }
    }

    fn json_field(self) -> &'static str {
        match self {
            Self::MacOs => "macosBootSessionId",
            Self::Linux => "linuxBootId",
        }
    }
}

#[test]
fn boot_witness_preserves_exact_macos_json_and_distinguishes_linux() {
    let admission = metadata();
    let scope = boot_scope(&admission, "accepted");
    let boot = Uuid::new_v4();
    let other_boot = Uuid::new_v4();
    for platform in BootPlatform::ALL {
        let current = platform.observe(scope.runtime.machine_id, boot).unwrap();
        let witness = RoutineBootWitness::new(scope.clone(), current).unwrap();
        let field = platform.json_field();
        // Existing macOS serialized order/field spelling is unchanged.
        let expected = format!(
            "{{\"scope\":{},\"{field}\":\"{boot}\"}}",
            serde_json::to_string(&scope).unwrap()
        );
        assert_eq!(serde_json::to_string(&witness).unwrap(), expected);
        assert_eq!(
            serde_json::from_str::<RoutineBootWitness>(&expected).unwrap(),
            witness
        );
        let bound =
            RoutineBootWitness::new_bound(scope.clone(), current, physical_binding()).unwrap();
        let stored = serde_json::to_value(&bound).unwrap();
        assert_eq!(
            stored["physicalBinding"],
            serde_json::to_value(physical_binding()).unwrap()
        );
        assert_eq!(
            serde_json::from_value::<RoutineBootWitness>(stored).unwrap(),
            bound
        );
        let mut mixed = serde_json::to_value(&witness).unwrap();
        let other_field = platform.other().json_field();
        for value in [serde_json::json!(other_boot), serde_json::Value::Null] {
            mixed[other_field] = value;
            assert!(serde_json::from_value::<RoutineBootWitness>(mixed.clone()).is_err());
        }
        let missing = serde_json::json!({ "scope": scope });
        assert!(serde_json::from_value::<RoutineBootWitness>(missing).is_err());
        let extra = serde_json::json!({ "scope": scope, field: boot, "unknown": true });
        assert!(serde_json::from_value::<RoutineBootWitness>(extra).is_err());
        let duplicate =
            expected.trim_end_matches('}').to_owned() + &format!(",\"{field}\":\"{other_boot}\"}}");
        assert!(serde_json::from_str::<RoutineBootWitness>(&duplicate).is_err());
        let positional = serde_json::json!([scope, boot]);
        assert!(serde_json::from_value::<RoutineBootWitness>(positional).is_err());
        assert!(!format!("{witness:?}").contains(&boot.to_string()));
    }
}

#[test]
fn windows_uptime_witness_has_strict_bound_format_and_live_recheck() {
    use crate::process::execution_scope::{ExecutionScopeKind, ExecutionScopeObservation};
    let admission = metadata();
    let scope = boot_scope(&admission, "accepted");
    let machine = scope.runtime.machine_id;
    let observe = |ms| LocalBootObservation::from_windows_uptime_read(machine, ms).unwrap();
    let sample = observe(8000);
    let physical = physical_binding();
    assert!(LocalBootObservation::from_windows_uptime_read(machine, 0).is_none());
    assert!(LocalBootObservation::from_windows_uptime_read(Uuid::nil(), 8000).is_none());
    assert!(RoutineBootWitness::new(scope.clone(), sample).is_none());
    assert!(
        RoutineBootWitness::new_bound(
            scope.clone(),
            LocalBootObservation::from_windows_uptime_read(Uuid::new_v4(), 8000).unwrap(),
            physical.clone(),
        )
        .is_none()
    );

    let witness = RoutineBootWitness::new_bound(scope.clone(), sample, physical.clone()).unwrap();
    let stored = serde_json::to_value(&witness).unwrap();
    assert_eq!(
        stored,
        serde_json::json!({
            "scope": scope, "windowsUptimeMs": 8000, "physicalBinding": physical,
        })
    );
    assert_eq!(
        serde_json::from_value::<RoutineBootWitness>(stored.clone()).unwrap(),
        witness
    );
    for invalid in [
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!(8.25),
        serde_json::json!("8000"),
        serde_json::Value::Null,
        serde_json::json!(Uuid::new_v4()),
    ] {
        let mut bad = stored.clone();
        bad["windowsUptimeMs"] = invalid;
        assert!(serde_json::from_value::<RoutineBootWitness>(bad).is_err());
    }
    for field in ["scope", "physicalBinding", "windowsUptimeMs"] {
        let mut missing = stored.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<RoutineBootWitness>(missing).is_err());
    }
    for field in ["linuxBootId", "macosBootSessionId", "unknown"] {
        for extra in [serde_json::json!(Uuid::new_v4()), serde_json::Value::Null] {
            let mut mixed = stored.clone();
            mixed[field] = extra;
            assert!(serde_json::from_value::<RoutineBootWitness>(mixed).is_err());
        }
    }
    let duplicate = serde_json::to_string(&witness)
        .unwrap()
        .trim_end_matches('}')
        .to_owned()
        + ",\"windowsUptimeMs\":9000}";
    assert!(serde_json::from_str::<RoutineBootWitness>(&duplicate).is_err());
    assert!(
        serde_json::from_value::<RoutineBootWitness>(serde_json::json!([scope, 8000, physical]))
            .is_err()
    );

    let current =
        |ms| RoutineBootWitness::new_bound(scope.clone(), observe(ms), physical.clone()).unwrap();
    assert!(witness.matches_reobservation_for_live_owner(&current(8000)));
    assert!(witness.matches_reobservation_for_live_owner(&current(8001)));
    assert!(!witness.matches_reobservation_for_live_owner(&current(7999)));
    // A fresh prior-owner recheck always compares to the original admitted
    // witness, never to the previous observation of the attempted recovery.
    for ms in [1, 7998, 7999] {
        assert!(witness.prior_boot_ended_by(observe(ms)));
    }
    for ms in [8000, 8001, u64::MAX] {
        assert!(!witness.prior_boot_ended_by(observe(ms)));
    }
    assert!(!witness.prior_boot_ended_by(
        LocalBootObservation::from_windows_uptime_read(Uuid::new_v4(), 1).unwrap()
    ));
    assert!(!witness.prior_boot_ended_by(
        LocalBootObservation::from_macos_read(machine, Uuid::new_v4()).unwrap()
    ));
    // The live-owner predicate neither changes the pre-effect sample nor
    // relaxes literal equality of an immutable stored receipt.
    assert_ne!(witness, current(8001));
    assert_eq!(serde_json::to_value(&witness).unwrap(), stored);
    assert!(!format!("{witness:?}").contains("WindowsUptime"));
    assert!(!format!("{sample:?}").contains("WindowsUptime"));
    let foreign_binding = RoutinePhysicalBootBinding::new(
        "p-2-1".into(),
        "p-1-2".into(),
        "p-1-3".into(),
        "p-1-4".into(),
    )
    .unwrap();
    assert!(!witness.matches_reobservation_for_live_owner(
        &RoutineBootWitness::new_bound(scope.clone(), observe(8001), foreign_binding).unwrap()
    ));
    let mut foreign_scope = scope.clone();
    foreign_scope.runtime.instance_id = Uuid::new_v4();
    assert!(!witness.matches_reobservation_for_live_owner(
        &RoutineBootWitness::new_bound(foreign_scope, observe(8001), physical.clone()).unwrap()
    ));
    let job = ExecutionScopeObservation {
        id: Uuid::new_v4(),
        kind: ExecutionScopeKind::WindowsJob,
    };
    let unix = ExecutionScopeObservation {
        id: job.id,
        kind: ExecutionScopeKind::UnixBootOnly,
    };
    assert!(witness.matches_execution_scope(&job));
    assert!(!witness.matches_execution_scope(&unix));
    for platform in BootPlatform::ALL {
        let old = RoutineBootWitness::new_bound(
            scope.clone(),
            platform.observe(machine, Uuid::new_v4()).unwrap(),
            physical.clone(),
        )
        .unwrap();
        let changed = RoutineBootWitness::new_bound(
            scope.clone(),
            platform.observe(machine, Uuid::new_v4()).unwrap(),
            physical.clone(),
        )
        .unwrap();
        assert!(old.matches_reobservation_for_live_owner(&old));
        assert!(!old.matches_reobservation_for_live_owner(&changed));
        assert!(!old.matches_reobservation_for_live_owner(&current(8001)));
        assert!(!witness.matches_reobservation_for_live_owner(&old));
        assert!(!old.matches_execution_scope(&job));
        assert!(old.matches_execution_scope(&unix));
        let mut mixed = serde_json::to_value(&old).unwrap();
        mixed["windowsUptimeMs"] = serde_json::json!(8000);
        assert!(serde_json::from_value::<RoutineBootWitness>(mixed).is_err());
    }
}

#[tokio::test]
async fn windows_uptime_reset_recovery_requires_bound_exact_scope_and_strictly_lower_sample() {
    use crate::process::execution_scope::{ExecutionScopeKind, ExecutionScopeObservation};
    for terminal in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let db = pool(&path).await;
        let mut admission = metadata();
        let scope = boot_scope(&admission, "accepted");
        let observe =
            |ms| LocalBootObservation::from_windows_uptime_read(scope.runtime.machine_id, ms);
        admission.boot_witness = RoutineBootWitness::new_bound(
            scope.clone(),
            observe(8000).unwrap(),
            physical_binding(),
        );
        // No Windows witness may be retrofitted onto a historic unscoped row.
        assert!(
            admit_run(&db, run("accepted", &definition(), &admission, None))
                .await
                .is_err()
        );
        let job = ExecutionScopeObservation {
            id: Uuid::new_v4(),
            kind: ExecutionScopeKind::WindowsJob,
        };
        admission.execution_scope_id = Some(job.id);
        let key = Some(Uuid::new_v4());
        assert!(matches!(
            admit_run(&db, run("accepted", &definition(), &admission, key))
                .await
                .unwrap(),
            RoutineRunAdmitResult::Admitted(_)
        ));
        let unbound = record(&db, "accepted").await;
        assert!(
            unbound
                .prior_boot_cessation(&scope, observe(7999))
                .is_none()
        );
        assert_eq!(
            recover_admitted_run_after_boot(
                &db,
                &scope,
                &physical_binding(),
                observe(7999),
                time(RELEASED),
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition,
        );
        assert_eq!(record(&db, "accepted").await, unbound);
        // Fixture the persisted already-bound scope; a native live proof
        // still requires the actual owned Job, not this synthetic record.
        sqlx::query(
            "UPDATE routine_runs SET execution_scope_json = ? WHERE routine_run_id = 'accepted'",
        )
        .bind(serde_json::to_string(&job).unwrap())
        .execute(&db)
        .await
        .unwrap();
        if terminal {
            sqlx::query("UPDATE routine_runs SET terminal_status = 'done', terminal_reason = 'original protocol result', terminal_observed_at = ?, updated_at = ?, session_status = NULL WHERE routine_run_id = 'accepted'")
                .bind(ENDED).bind(ENDED).execute(&db).await.unwrap();
        }
        db.close().await;
        let db = pool(&path).await;
        let original = record(&db, "accepted").await;
        assert_eq!(original.admission.as_ref(), Some(&admission));
        assert_eq!(
            original.blocks_relaunch(&RoutineLiveEvidence::default()),
            !terminal
        );

        let recover = async |scope: &RoutineBootScope,
                             physical: &RoutinePhysicalBootBinding,
                             observation| {
            if terminal {
                release_admitted_scope_after_boot(&db, scope, physical, observation, time(RELEASED))
                    .await
            } else {
                recover_admitted_run_after_boot(&db, scope, physical, observation, time(RELEASED))
                    .await
            }
        };
        for unknown in [
            None,
            observe(0),
            observe(8000),
            observe(8001),
            observe(u64::MAX),
            LocalBootObservation::from_windows_uptime_read(Uuid::new_v4(), 1),
            LocalBootObservation::from_macos_read(scope.runtime.machine_id, Uuid::new_v4()),
            LocalBootObservation::from_linux_read(scope.runtime.machine_id, Uuid::new_v4()),
        ] {
            assert_eq!(
                recover(&scope, &physical_binding(), unknown).await.unwrap(),
                RoutineRunChangeResult::InvalidTransition
            );
            assert_eq!(record(&db, "accepted").await, original);
        }
        let mut wrong_scope = scope.clone();
        wrong_scope.launch_id.push_str("-other");
        assert_eq!(
            recover(&wrong_scope, &physical_binding(), observe(7999))
                .await
                .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        for field in ["installation", "ownership", "project", "space"] {
            let mut wrong = serde_json::to_value(physical_binding()).unwrap();
            wrong[field] = serde_json::json!("p-2-a");
            let wrong = serde_json::from_value::<RoutinePhysicalBootBinding>(wrong).unwrap();
            assert_eq!(
                recover(&scope, &wrong, observe(7999)).await.unwrap(),
                RoutineRunChangeResult::InvalidTransition
            );
        }
        let wrong_job = ExecutionScopeObservation {
            kind: ExecutionScopeKind::UnixBootOnly,
            ..job.clone()
        };
        sqlx::query(
            "UPDATE routine_runs SET execution_scope_json = ? WHERE routine_run_id = 'accepted'",
        )
        .bind(serde_json::to_string(&wrong_job).unwrap())
        .execute(&db)
        .await
        .unwrap();
        assert!(read_run_by_id(&db, "accepted").await.is_err());
        assert!(
            recover(&scope, &physical_binding(), observe(7999))
                .await
                .is_err()
        );
        sqlx::query(
            "UPDATE routine_runs SET execution_scope_json = ? WHERE routine_run_id = 'accepted'",
        )
        .bind(serde_json::to_string(&job).unwrap())
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(record(&db, "accepted").await, original);

        let mut replacement = admission.clone();
        replacement.runtime.instance_id = Uuid::new_v4();
        replacement.boot_witness = RoutineBootWitness::new_bound(
            boot_scope(&replacement, "another"),
            observe(7999).unwrap(),
            physical_binding(),
        );
        replacement.execution_scope_id = Some(Uuid::new_v4());
        assert_eq!(
            admit_run(&db, run("another", &definition(), &replacement, key))
                .await
                .unwrap(),
            RoutineRunAdmitResult::Existing(original.clone())
        );
        assert_eq!(record(&db, "accepted").await, original);
        assert_eq!(
            recover(&scope, &physical_binding(), observe(7999))
                .await
                .unwrap(),
            RoutineRunChangeResult::Applied
        );
        let settled = record(&db, "accepted").await;
        assert_eq!(settled.admission.as_ref(), Some(&admission));
        assert!(!settled.blocks_relaunch(&RoutineLiveEvidence::default()));
        assert_eq!(settled.scope_cessation_at.as_deref(), Some(RELEASED));
        if terminal {
            assert_eq!(settled.terminal_status, original.terminal_status);
            assert_eq!(settled.terminal_reason, original.terminal_reason);
            assert_eq!(settled.terminal_observed_at, original.terminal_observed_at);
        } else {
            assert_eq!(
                settled.terminal_status,
                Some(RoutineRunTerminalStatus::Interrupted)
            );
            assert_eq!(settled.reason_code, Some(RoutineRunReasonCode::OwnerLost));
        }
        let again = recover(&scope, &physical_binding(), observe(1))
            .await
            .unwrap();
        assert!(matches!(
            again,
            RoutineRunChangeResult::Settled | RoutineRunChangeResult::InvalidTransition
        ));
        assert_eq!(record(&db, "accepted").await, settled);
    }
}

#[tokio::test]
async fn boot_witness_survives_reopen_and_key_replay_without_changing_admission() {
    for platform in BootPlatform::ALL {
        boot_witness_survives_reopen_and_key_replay_without_changing_admission_case(platform).await;
    }
}

async fn boot_witness_survives_reopen_and_key_replay_without_changing_admission_case(
    platform: BootPlatform,
) {
    let observe = |machine, boot| platform.observe(machine, boot).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let a = pool(&path).await;
    let mut admission = metadata();
    let scope = boot_scope(&admission, "accepted");
    let boot = Uuid::new_v4();
    let machine = scope.runtime.machine_id;
    admission.boot_witness = RoutineBootWitness::new(scope.clone(), observe(machine, boot));
    assert!(admission.boot_witness.is_some());

    let key = Some(Uuid::new_v4());
    assert!(matches!(
        admit_run(&a, run("accepted", &definition(), &admission, key))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    a.close().await;
    let b = pool(&path).await;
    let accepted = record(&b, "accepted").await;
    assert_eq!(accepted.admission.as_ref(), Some(&admission));
    assert!(accepted.terminal_status.is_none());
    assert!(accepted.blocks_relaunch(&RoutineLiveEvidence::default()));
    assert!(!format!("{accepted:?}").contains(&boot.to_string()));
    assert!(
        !serde_json::to_value(accepted.to_ref(&RoutineLiveEvidence::default()))
            .unwrap()
            .to_string()
            .contains("bootWitness")
    );

    let next_boot = Uuid::new_v4();
    assert!(accepted.prior_boot_cessation(&scope, None).is_none());
    assert!(
        accepted
            .prior_boot_cessation(&scope, Some(observe(machine, boot)))
            .is_none()
    );
    assert!(
        accepted
            .prior_boot_cessation(&scope, Some(observe(Uuid::new_v4(), next_boot)))
            .is_none()
    );
    // Neither a same nor changed UUID from another kernel is evidence of
    // cessation for this platform's persisted witness.
    for other_boot in [boot, next_boot] {
        let foreign = platform.other().observe(machine, other_boot).unwrap();
        assert!(
            accepted
                .prior_boot_cessation(&scope, Some(foreign))
                .is_none()
        );
    }
    let changed = observe(machine, next_boot);
    assert!(!format!("{changed:?}").contains(&next_boot.to_string()));
    let mut wrong_scope = scope.clone();
    wrong_scope.project_id.push_str("-other");
    assert!(
        accepted
            .prior_boot_cessation(&wrong_scope, Some(changed))
            .is_none()
    );
    wrong_scope = scope.clone();
    wrong_scope.owner.space_id.push_str("-other");
    assert!(
        accepted
            .prior_boot_cessation(&wrong_scope, Some(changed))
            .is_none()
    );
    wrong_scope = scope.clone();
    wrong_scope.runtime.instance_id = Uuid::nil();
    assert!(
        accepted
            .prior_boot_cessation(&wrong_scope, Some(changed))
            .is_none()
    );
    wrong_scope = scope.clone();
    wrong_scope.routine_run_id.push_str("-other");
    assert!(
        accepted
            .prior_boot_cessation(&wrong_scope, Some(changed))
            .is_none()
    );
    let proof = accepted
        .prior_boot_cessation(&scope, Some(changed))
        .unwrap();
    assert_eq!(proof.scope(), &scope);

    // A second runtime's request cannot attach its boot to the first admission.
    let mut replacement = admission.clone();
    replacement.runtime.instance_id = Uuid::new_v4();
    replacement.boot_witness =
        RoutineBootWitness::new(boot_scope(&replacement, "another"), changed);
    assert_eq!(
        admit_run(&b, run("another", &definition(), &replacement, key))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Existing(accepted.clone())
    );
    assert_eq!(
        change_admitted_run(
            &b,
            "accepted",
            replacement.runtime,
            time(LATER),
            RoutineRunChange::FirstPrompt
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::WrongOwner
    );
    assert_eq!(record(&b, "accepted").await, accepted);
    assert!(read_run_by_id(&b, "another").await.unwrap().is_none());
}

#[tokio::test]
async fn old_admission_without_boot_metadata_cannot_gain_witness_on_replay() {
    for platform in BootPlatform::ALL {
        old_admission_without_boot_metadata_cannot_gain_witness_on_replay_case(platform).await;
    }
}

async fn old_admission_without_boot_metadata_cannot_gain_witness_on_replay_case(
    platform: BootPlatform,
) {
    let observe = |machine, boot| platform.observe(machine, boot).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let a = pool(&temp.path().join("routines.db")).await;
    let mut admission = metadata();
    let old_json = serde_json::to_value(&admission).unwrap();
    assert!(old_json.get("bootWitness").is_none());
    assert_eq!(
        serde_json::from_value::<RoutineRunAdmission>(old_json).unwrap(),
        admission
    );
    let key = Some(Uuid::new_v4());
    admit_run(&a, run("accepted", &definition(), &admission, key))
        .await
        .unwrap();
    let original = record(&a, "accepted").await;
    let scope = boot_scope(&admission, "accepted");
    let current = observe(admission.runtime.machine_id, Uuid::new_v4());
    admission.boot_witness = RoutineBootWitness::new(scope.clone(), current);
    assert_eq!(
        admit_run(&a, run("accepted", &definition(), &admission, key))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Existing(original.clone())
    );
    assert!(
        original
            .prior_boot_cessation(&scope, Some(current))
            .is_none()
    );
    assert_eq!(
        recover_admitted_run_after_boot(
            &a,
            &scope,
            &physical_binding(),
            Some(current),
            time(ENDED)
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(record(&a, "accepted").await, original);
    assert!(
        record(&a, "accepted")
            .await
            .admission
            .unwrap()
            .boot_witness
            .is_none()
    );
}

#[tokio::test]
async fn invalid_boot_witness_is_rejected_at_admission_and_durable_readback() {
    for platform in BootPlatform::ALL {
        invalid_boot_witness_is_rejected_at_admission_and_durable_readback_case(platform).await;
    }
}

async fn invalid_boot_witness_is_rejected_at_admission_and_durable_readback_case(
    platform: BootPlatform,
) {
    let observe = |machine, boot| platform.observe(machine, boot).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let a = pool(&temp.path().join("routines.db")).await;
    let mut admission = metadata();
    let scope = boot_scope(&admission, "accepted");
    let machine = admission.runtime.machine_id;
    let boot = Uuid::new_v4();
    assert!(platform.observe(machine, Uuid::nil()).is_none());
    assert!(platform.observe(Uuid::nil(), boot).is_none());
    assert!(RoutineBootWitness::new(scope.clone(), observe(Uuid::new_v4(), boot)).is_none());

    let observation = observe(machine, boot);
    let mut bad_scope = scope.clone();
    bad_scope.runtime.instance_id = Uuid::nil();
    assert!(RoutineBootWitness::new(bad_scope, observation).is_none());

    let mut mismatches = Vec::new();
    let mut wrong = scope.clone();
    wrong.project_id.push_str("-other");
    mismatches.push(wrong);
    wrong = scope.clone();
    wrong.owner.space_id.push_str("-other");
    mismatches.push(wrong);
    wrong = scope.clone();
    wrong.runtime.instance_id = Uuid::new_v4();
    mismatches.push(wrong);
    wrong = scope.clone();
    wrong.runtime.machine_id = Uuid::new_v4();
    mismatches.push(wrong);
    wrong = scope.clone();
    wrong.routine_id.push_str("-other");
    mismatches.push(wrong);
    wrong = scope.clone();
    wrong.routine_run_id.push_str("-other");
    mismatches.push(wrong);
    wrong = scope.clone();
    wrong.launch_id.push_str("-other");
    mismatches.push(wrong);
    for wrong in mismatches {
        let from_machine = wrong.runtime.machine_id;
        admission.boot_witness = RoutineBootWitness::new(wrong, observe(from_machine, boot));
        assert!(admission.boot_witness.is_some());
        assert!(
            admit_run(&a, run("accepted", &definition(), &admission, None))
                .await
                .is_err()
        );
    }
    assert!(read_run_by_id(&a, "accepted").await.unwrap().is_none());

    admission.boot_witness = RoutineBootWitness::new(scope, observation);
    let valid = serde_json::to_value(&admission).unwrap();
    let mut malformed = valid.clone();
    malformed["bootWitness"][platform.json_field()] = serde_json::json!("not-a-uuid");
    assert!(serde_json::from_value::<RoutineRunAdmission>(malformed.clone()).is_err());
    let mut nil = valid.clone();
    nil["bootWitness"][platform.json_field()] = serde_json::json!(Uuid::nil());
    let invalid = serde_json::from_value(nil.clone()).unwrap();
    assert!(
        admit_run(&a, run("accepted", &definition(), &invalid, None))
            .await
            .is_err()
    );
    admit_run(&a, run("accepted", &definition(), &admission, None))
        .await
        .unwrap();

    let mut mixed = valid.clone();
    mixed["bootWitness"][platform.other().json_field()] = serde_json::json!(Uuid::new_v4());
    assert!(serde_json::from_value::<RoutineRunAdmission>(mixed.clone()).is_err());
    let mut missing = valid.clone();
    missing["bootWitness"]
        .as_object_mut()
        .unwrap()
        .remove(platform.json_field());
    assert!(serde_json::from_value::<RoutineRunAdmission>(missing.clone()).is_err());
    let mut transplanted = valid;
    transplanted["bootWitness"]["scope"]["launchId"] = serde_json::json!("other");
    for damaged in [nil, malformed, mixed, missing, transplanted] {
        sqlx::query("UPDATE routine_runs SET admission_json = ? WHERE routine_run_id = 'accepted'")
            .bind(damaged.to_string())
            .execute(&a)
            .await
            .unwrap();
        assert!(read_run_by_id(&a, "accepted").await.is_err());
        assert!(
            recover_admitted_run_after_boot(
                &a,
                &boot_scope(&admission, "accepted"),
                &physical_binding(),
                Some(observe(machine, Uuid::new_v4())),
                time(ENDED),
            )
            .await
            .is_err()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT admission_json FROM routine_runs WHERE routine_run_id = 'accepted'"
            )
            .fetch_one(&a)
            .await
            .unwrap(),
            damaged.to_string()
        );
        let mut legacy_compatible = admission.clone();
        legacy_compatible.boot_witness = None;
        assert!(
            admit_run(&a, run("another", &definition(), &legacy_compatible, None))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn boot_witness_never_attaches_to_runtime_only_action() {
    for platform in BootPlatform::ALL {
        boot_witness_never_attaches_to_runtime_only_action_case(platform).await;
    }
}

async fn boot_witness_never_attaches_to_runtime_only_action_case(platform: BootPlatform) {
    let observe = |machine, boot| platform.observe(machine, boot).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let a = pool(&temp.path().join("routines.db")).await;
    let mut admission = metadata();
    admission.owner = RoutineOwnerDescriptor {
        kind: RoutineOwnerKind::Collection,
        space_id: "root".into(),
        owner_path: "tasks".into(),
    };
    admission.executor = RoutineExecutionAgent::Runtime;
    admission.trigger = RoutineExecutionTrigger::Event {
        event: CollectionEvent::ItemCreated,
        entry_path: "tasks/one.md".into(),
    };
    admission.initiator = RoutineRunInitiator::Automatic {
        participant_id: Uuid::new_v4(),
    };
    let def = RoutineDefinition {
        name: Some("Properties".into()),
        trigger: RoutineTrigger::Event {
            event: CollectionEvent::ItemCreated,
            match_: None,
        },
        action: RoutineAction::UpdateProperties {
            target: RoutineActionTarget::TriggerItem,
            set: [("status".into(), serde_json::json!("done"))].into(),
        },
        ..definition()
    };
    let scope = boot_scope(&admission, "run");
    admission.boot_witness =
        RoutineBootWitness::new(scope, observe(admission.runtime.machine_id, Uuid::new_v4()));
    let mut request = run("run", &def, &admission, None);
    request.launch_id = None;
    assert!(admit_run(&a, request).await.is_err());
    admission.boot_witness = None;
    let mut request = run("run", &def, &admission, None);
    request.launch_id = None;
    assert!(matches!(
        admit_run(&a, request).await.unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
}

#[tokio::test]
async fn boot_recovery_validates_exact_admission_and_settles_once_after_reopen() {
    for platform in BootPlatform::ALL {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let a = pool(&path).await;
        let mut admission = metadata();
        let scope = boot_scope(&admission, "accepted");
        let boot = Uuid::new_v4();
        let next_boot = Uuid::new_v4();
        let machine = scope.runtime.machine_id;
        let observation = platform.observe(machine, boot);
        let changed = platform.observe(machine, next_boot);
        admission.boot_witness =
            RoutineBootWitness::new_bound(scope.clone(), observation.unwrap(), physical_binding());
        let key = Some(Uuid::new_v4());
        let def = definition();
        admit_run(&a, run("accepted", &def, &admission, key))
            .await
            .unwrap();
        assert_eq!(
            change_admitted_run(
                &a,
                "accepted",
                admission.runtime,
                time(LATER),
                RoutineRunChange::FirstPrompt,
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Applied
        );
        assert_eq!(
            change_admitted_run(
                &a,
                "accepted",
                admission.runtime,
                time(LATER),
                RoutineRunChange::LinkSession {
                    source_session_id: "real",
                    agent_session_id: "codex:real",
                },
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Applied
        );
        a.close().await;
        let b = pool(&path).await;
        let accepted = record(&b, "accepted").await;
        assert!(accepted.blocks_relaunch(&RoutineLiveEvidence::default()));
        for field in ["installation", "ownership", "project", "space"] {
            let mut physical = serde_json::to_value(physical_binding()).unwrap();
            physical[field] = serde_json::json!("p-2-a");
            let physical = serde_json::from_value::<RoutinePhysicalBootBinding>(physical).unwrap();
            assert_eq!(
                recover_admitted_run_after_boot(&b, &scope, &physical, changed, time(ENDED))
                    .await
                    .unwrap(),
                RoutineRunChangeResult::InvalidTransition
            );
        }

        for unproven in [
            None,
            observation,
            platform.observe(Uuid::new_v4(), next_boot),
            platform.other().observe(machine, next_boot),
        ] {
            assert_eq!(
                recover_admitted_run_after_boot(
                    &b,
                    &scope,
                    &physical_binding(),
                    unproven,
                    time(ENDED)
                )
                .await
                .unwrap(),
                RoutineRunChangeResult::InvalidTransition
            );
        }
        for wrong in [
            RoutineBootScope {
                project_id: "other".into(),
                ..scope.clone()
            },
            RoutineBootScope {
                owner: RoutineOwnerDescriptor {
                    space_id: "other".into(),
                    ..scope.owner.clone()
                },
                ..scope.clone()
            },
            RoutineBootScope {
                routine_id: "other".into(),
                ..scope.clone()
            },
            RoutineBootScope {
                launch_id: "other".into(),
                ..scope.clone()
            },
        ] {
            assert_eq!(
                recover_admitted_run_after_boot(
                    &b,
                    &wrong,
                    &physical_binding(),
                    changed,
                    time(ENDED)
                )
                .await
                .unwrap(),
                RoutineRunChangeResult::InvalidTransition
            );
        }
        let replacement = RoutineBootScope {
            runtime: RoutineExecutionOwner {
                instance_id: Uuid::new_v4(),
                ..scope.runtime
            },
            ..scope.clone()
        };
        assert_eq!(
            recover_admitted_run_after_boot(
                &b,
                &replacement,
                &physical_binding(),
                changed,
                time(ENDED)
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::WrongOwner
        );
        let other = RoutineBootScope {
            routine_run_id: "other".into(),
            ..scope.clone()
        };
        assert_eq!(
            recover_admitted_run_after_boot(&b, &other, &physical_binding(), changed, time(ENDED))
                .await
                .unwrap(),
            RoutineRunChangeResult::NotFound
        );
        // A reboot proof does not override ordinary monotonic write times.
        assert_eq!(
            recover_admitted_run_after_boot(
                &b,
                &scope,
                &physical_binding(),
                changed,
                time(ACCEPTED)
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        assert_eq!(record(&b, "accepted").await, accepted);
        assert_eq!(
            admit_run(&b, run("other", &def, &admission, key))
                .await
                .unwrap(),
            RoutineRunAdmitResult::Existing(accepted.clone())
        );

        assert_eq!(
            recover_admitted_run_after_boot(&b, &scope, &physical_binding(), changed, time(ENDED))
                .await
                .unwrap(),
            RoutineRunChangeResult::Applied
        );
        b.close().await;
        let c = pool(&path).await;
        let terminal = record(&c, "accepted").await;
        let expected = RoutineRunRecord {
            terminal_status: Some(RoutineRunTerminalStatus::Interrupted),
            reason_code: Some(RoutineRunReasonCode::OwnerLost),
            terminal_observed_at: Some(ENDED.into()),
            session_status: None,
            updated_at: ENDED.into(),
            ..accepted
        };
        assert_eq!(terminal, expected);
        assert!(!terminal.blocks_relaunch(&RoutineLiveEvidence::default()));
        assert_eq!(
            recover_admitted_run_after_boot(&c, &scope, &physical_binding(), changed, time(ENDED))
                .await
                .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        assert_eq!(
            change_admitted_run(
                &c,
                "accepted",
                admission.runtime,
                time(ENDED),
                RoutineRunChange::Settle {
                    status: RoutineRunTerminalStatus::Done,
                    reason: None,
                    detail: None,
                    refusal: None
                },
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Settled
        );
        assert_eq!(
            admit_run(&c, run("other", &def, &admission, key))
                .await
                .unwrap(),
            RoutineRunAdmitResult::Existing(terminal.clone())
        );
        assert_eq!(record(&c, "accepted").await, terminal);
        assert!(read_run_by_id(&c, "other").await.unwrap().is_none());
    }
}

#[tokio::test]
async fn boot_recovery_and_late_writer_can_settle_the_run_only_once() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let a = pool(&path).await;
    let b = pool(&path).await;
    let mut admission = metadata();
    let scope = boot_scope(&admission, "race");
    let observation =
        LocalBootObservation::from_linux_read(scope.runtime.machine_id, Uuid::new_v4());
    admission.boot_witness =
        RoutineBootWitness::new_bound(scope.clone(), observation.unwrap(), physical_binding());
    let changed = LocalBootObservation::from_linux_read(scope.runtime.machine_id, Uuid::new_v4());
    admit_run(&a, run("race", &definition(), &admission, None))
        .await
        .unwrap();
    let physical = physical_binding();
    let (recovery, late_writer) = tokio::join!(
        recover_admitted_run_after_boot(&a, &scope, &physical, changed, time(ENDED)),
        change_admitted_run(
            &b,
            "race",
            admission.runtime,
            time(ENDED),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Done,
                reason: None,
                detail: None,
                refusal: None,
            }
        )
    );
    let terminal = record(&b, "race").await;
    match (recovery.unwrap(), late_writer.unwrap()) {
        (RoutineRunChangeResult::Applied, RoutineRunChangeResult::Settled) => {
            assert_eq!(
                terminal.terminal_status,
                Some(RoutineRunTerminalStatus::Interrupted)
            );
            assert_eq!(terminal.reason_code, Some(RoutineRunReasonCode::OwnerLost));
        }
        (RoutineRunChangeResult::InvalidTransition, RoutineRunChangeResult::Applied) => {
            assert_eq!(
                terminal.terminal_status,
                Some(RoutineRunTerminalStatus::Done)
            );
            assert!(terminal.reason_code.is_none());
        }
        other => panic!("unexpected settlement race: {other:?}"),
    }
    assert_eq!(record(&a, "race").await, terminal);
    assert_eq!(
        recover_admitted_run_after_boot(&a, &scope, &physical_binding(), changed, time(ENDED))
            .await
            .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(record(&a, "race").await, terminal);
}

// A previous prepared writer could persist a bound scope and a terminal
// outcome before the independent release column existed. This fixture uses
// that historical SQL shape; the new writer must not invent release proof.
async fn seed_scoped_record(
    pool: &SqlitePool,
    admission: &mut RoutineRunAdmission,
    id: &str,
    key: Option<Uuid>,
    platform: BootPlatform,
    terminal: bool,
) -> (RoutineBootScope, LocalBootObservation) {
    use crate::process::execution_scope::{ExecutionScopeKind, ExecutionScopeObservation};
    let scope = boot_scope(admission, id);
    let prior = platform
        .observe(scope.runtime.machine_id, Uuid::new_v4())
        .unwrap();
    admission.boot_witness =
        RoutineBootWitness::new_bound(scope.clone(), prior, physical_binding());
    let scope_id = Uuid::new_v4();
    admission.execution_scope_id = Some(scope_id);
    let kind = match platform {
        BootPlatform::MacOs => ExecutionScopeKind::UnixBootOnly,
        BootPlatform::Linux => {
            let unit = format!("svode-execution-{}.scope", scope_id.simple());
            serde_json::from_value(serde_json::json!({
                "kind": "linux_systemd",
                "unit": unit,
                "invocation": Uuid::new_v4().simple().to_string(),
                "controlGroup": format!("/user.scope/{unit}"),
            }))
            .unwrap()
        }
    };
    let observation = ExecutionScopeObservation { id: scope_id, kind };
    assert!(observation.valid());
    assert!(matches!(
        admit_run(pool, run(id, &definition(), admission, key))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    sqlx::query("UPDATE routine_runs SET execution_scope_json = ? WHERE routine_run_id = ?")
        .bind(serde_json::to_string(&observation).unwrap())
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    if terminal {
        sqlx::query("UPDATE routine_runs SET terminal_status = 'done', terminal_reason = 'original protocol result', terminal_observed_at = ?, updated_at = ?, session_status = NULL WHERE routine_run_id = ?")
            .bind(ENDED).bind(ENDED).bind(id).execute(pool).await.unwrap();
    }
    (scope, prior)
}

const RELEASED: &str = "2026-12-05T12:00:03Z";

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn neutral_admission_read_observes_original_blocker_not_latest_history() {
    let temp = tempfile::tempdir().unwrap();
    let db = pool(&temp.path().join("routines.db")).await;
    let mut admission = metadata();
    let (scope, _) = seed_scoped_record(
        &db,
        &mut admission,
        "old-retained",
        None,
        BootPlatform::MacOs,
        true,
    )
    .await;
    let terminal = record(&db, "old-retained").await;
    assert!(
        !terminal
            .run_state(crate::routines::lifecycle::ExecutionEvidence::Unverified)
            .reserved()
    );
    // A newer non-admitted history row does not own the execution fence.
    sqlx::query("INSERT INTO routine_runs (routine_run_id, routine_id, owner_path, trigger_type, definition_fingerprint, definition_json, launch_id, source, agent_session_id, created_at, updated_at, launch_transport, terminal_status) VALUES ('new-history', 'routine', '.', 'manual', 'old', '{}', 'new-history', 'codex', 'codex:new-history', ?, ?, 'acp', 'stopped')")
        .bind(RELEASED).bind(RELEASED).execute(&db).await.unwrap();
    assert_eq!(
        latest_run_record(&db, ".", "routine")
            .await
            .unwrap()
            .unwrap()
            .routine_run_id,
        "new-history"
    );
    assert_eq!(
        read_admission_blocker(&mut *db.acquire().await.unwrap(), ".", "routine")
            .await
            .unwrap(),
        None
    );
    assert_eq!(record(&db, "old-retained").await, terminal);
    let changed = BootPlatform::MacOs.observe(scope.runtime.machine_id, Uuid::new_v4());
    assert_eq!(
        release_admitted_scope_after_boot(
            &db,
            &scope,
            &physical_binding(),
            changed,
            time(RELEASED)
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert!(
        read_admission_blocker(&mut *db.acquire().await.unwrap(), ".", "routine")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn pending_run_index_keeps_history_consent_and_keys_but_only_reserves_unfinished_runs() {
    use crate::routines::authority;

    // Exercise the database constraint directly, before the admission
    // queries switch to the new rule.
    async fn attempt(pool: &SqlitePool, id: &str, key: Uuid) -> bool {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        match insert_admitted_run(&mut tx, run(id, &definition(), &metadata(), Some(key))).await {
            Ok(RoutineRunAdmitResult::Admitted(_)) => {
                tx.commit().await.unwrap();
                true
            }
            Err(RoutineStoreError::Sqlx(sqlx::Error::Database(error)))
                if error.is_unique_violation() =>
            {
                tx.rollback().await.unwrap();
                false
            }
            other => panic!("unexpected admission: {other:?}"),
        }
    }

    let temp = tempfile::tempdir().unwrap();
    authority::set_key(temp.path(), ".", true).unwrap();
    let path = storage::database_path(temp.path());
    let db = pool(&path).await;
    let key = Uuid::new_v4();
    seed_scoped_record(
        &db,
        &mut metadata(),
        "original",
        Some(key),
        BootPlatform::MacOs,
        true,
    )
    .await;
    let before = record(&db, "original").await;
    assert!(before.scope_cessation_at.is_none());
    sqlx::query("INSERT INTO routine_event_queue VALUES ('q','event','.','routine','fp','created','entry',NULL,'{}','then','pending')")
        .execute(&db).await.unwrap();
    let queue = "SELECT json_array(queue_key,event_key,owner_path,routine_id,definition_fingerprint,event_type,entry_path,property_key,payload_json,observed_at,state) FROM routine_event_queue";
    let queued: String = sqlx::query_scalar(queue).fetch_one(&db).await.unwrap();
    storage::install_legacy_scope_index(&db).await;
    assert!(!attempt(&db, "before", Uuid::new_v4()).await);
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    storage::migrate_pending_runs(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    db.close().await;

    let db = pool(&path).await;
    assert_eq!(record(&db, "original").await, before);
    assert_eq!(
        sqlx::query_scalar::<_, String>(queue)
            .fetch_one(&db)
            .await
            .unwrap(),
        queued
    );
    assert!(authority::read_key(temp.path(), ".").unwrap());
    assert!(!attempt(&db, "duplicate-key", key).await);
    let other = pool(&path).await;
    let (a, b) = tokio::join!(
        attempt(&db, "a", Uuid::new_v4()),
        attempt(&other, "b", Uuid::new_v4())
    );
    assert_ne!(a, b);
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    storage::migrate_pending_runs(&mut tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(!attempt(&other, "still-reserved", Uuid::new_v4()).await);
    assert_eq!(
        read_run_by_key(&db, &owner(), "routine", key)
            .await
            .unwrap(),
        Some(before)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_runs")
            .fetch_one(&db)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn old_scoped_terminal_row_does_not_block_after_schema_upgrade() {
    for platform in BootPlatform::ALL {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let a = pool(&path).await;
        let mut admission = metadata();
        let key = Some(Uuid::new_v4());
        let (scope, prior) =
            seed_scoped_record(&a, &mut admission, "old", key, platform, true).await;
        // Reconstruct the actual pre-fence v1 schema/index.
        for statement in [
            "DROP INDEX idx_routine_runs_unsettled",
            "ALTER TABLE routine_runs DROP COLUMN scope_cessation_at",
            "CREATE UNIQUE INDEX idx_routine_runs_unsettled ON routine_runs(owner_path, routine_id) WHERE admission_json IS NOT NULL AND terminal_status IS NULL",
        ] {
            sqlx::query(statement).execute(&a).await.unwrap();
        }
        a.close().await;
        let a = pool(&path).await;
        let terminal = record(&a, "old").await;
        assert!(terminal.has_unreleased_execution_scope());
        assert!(!terminal.blocks_relaunch(&RoutineLiveEvidence::default()));
        assert!(!terminal.to_ref(&RoutineLiveEvidence::default()).active);
        assert_eq!(
            terminal.historical_outcome(&RoutineLiveEvidence::default()),
            Some(RoutineRunTerminalStatus::Done)
        );
        assert_eq!(
            terminal.terminal_reason.as_deref(),
            Some("original protocol result")
        );
        assert!(terminal.scope_cessation_at.is_none());
        assert_eq!(
            admit_run(&a, run("retry", &definition(), &admission, key))
                .await
                .unwrap(),
            RoutineRunAdmitResult::Existing(terminal.clone())
        );
        let mut next = admission.clone();
        next.boot_witness = None;
        next.execution_scope_id = None;
        let b = pool(&path).await;
        assert!(
            read_admission_blocker(&mut *b.acquire().await.unwrap(), ".", "routine")
                .await
                .unwrap()
                .is_none()
        );
        let changed = platform.observe(scope.runtime.machine_id, Uuid::new_v4());
        let other_machine = platform.observe(Uuid::new_v4(), Uuid::new_v4());
        let foreign_kernel = platform
            .other()
            .observe(scope.runtime.machine_id, Uuid::new_v4());
        for observation in [None, Some(prior), other_machine, foreign_kernel] {
            assert_eq!(
                release_admitted_scope_after_boot(
                    &a,
                    &scope,
                    &physical_binding(),
                    observation,
                    time(RELEASED)
                )
                .await
                .unwrap(),
                RoutineRunChangeResult::InvalidTransition
            );
        }
        let wrong_physical = RoutinePhysicalBootBinding::new(
            "p-1-9".into(),
            "p-1-2".into(),
            "p-1-3".into(),
            "p-1-4".into(),
        )
        .unwrap();
        assert_eq!(
            release_admitted_scope_after_boot(&a, &scope, &wrong_physical, changed, time(RELEASED))
                .await
                .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        let wrong_scope = RoutineBootScope {
            launch_id: "other".into(),
            ..scope.clone()
        };
        assert_eq!(
            release_admitted_scope_after_boot(
                &a,
                &wrong_scope,
                &physical_binding(),
                changed,
                time(RELEASED)
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        let foreign_owner = RoutineBootScope {
            runtime: RoutineExecutionOwner {
                instance_id: Uuid::new_v4(),
                ..scope.runtime
            },
            ..scope.clone()
        };
        assert_eq!(
            release_admitted_scope_after_boot(
                &a,
                &foreign_owner,
                &physical_binding(),
                changed,
                time(RELEASED)
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::WrongOwner
        );
        assert_eq!(
            release_admitted_scope_after_boot(
                &a,
                &scope,
                &physical_binding(),
                changed,
                time(LATER)
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        assert_eq!(
            recover_admitted_run_after_boot(
                &a,
                &scope,
                &physical_binding(),
                changed,
                time(RELEASED)
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        assert_eq!(record(&a, "old").await, terminal);
        let physical = physical_binding();
        // Settlement/release remains one writer even with independent owner
        // observations and an admission attempting to race the release.
        let (first, second) = tokio::join!(
            release_admitted_scope_after_boot(&a, &scope, &physical, changed, time(RELEASED)),
            release_admitted_scope_after_boot(&b, &scope, &physical, changed, time(RELEASED))
        );
        assert!(matches!(
            (first.unwrap(), second.unwrap()),
            (
                RoutineRunChangeResult::Applied,
                RoutineRunChangeResult::Settled
            ) | (
                RoutineRunChangeResult::Settled,
                RoutineRunChangeResult::Applied
            )
        ));
        let released = RoutineRunRecord {
            scope_cessation_at: Some(RELEASED.into()),
            ..terminal
        };
        assert_eq!(record(&b, "old").await, released);
        assert!(!released.blocks_relaunch(&RoutineLiveEvidence::default()));
        assert!(
            serde_json::to_value(&released)
                .unwrap()
                .get("scopeCessationAt")
                .is_none()
        );
        assert!(matches!(
            admit_run(&b, run("new", &definition(), &next, None))
                .await
                .unwrap(),
            RoutineRunAdmitResult::Admitted(_)
        ));
        assert_eq!(
            admit_run(&b, run("retry", &definition(), &admission, key))
                .await
                .unwrap(),
            RoutineRunAdmitResult::Existing(released.clone())
        );
        assert_eq!(
            release_admitted_scope_after_boot(&b, &scope, &physical, changed, time(RELEASED))
                .await
                .unwrap(),
            RoutineRunChangeResult::Settled
        );
        assert_eq!(record(&b, "old").await, released);
    }
}

#[tokio::test]
async fn unsettled_bound_boot_recovery_settles_and_releases_atomically_before_new_admission() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let a = pool(&path).await;
    let b = pool(&path).await;
    let mut admission = metadata();
    let (scope, prior) =
        seed_scoped_record(&a, &mut admission, "lost", None, BootPlatform::MacOs, false).await;
    let original = record(&a, "lost").await;
    let physical = physical_binding();
    assert_eq!(
        release_admitted_scope_after_boot(&a, &scope, &physical, Some(prior), time(ENDED))
            .await
            .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(
        recover_admitted_run_after_boot(&a, &scope, &physical, Some(prior), time(ENDED))
            .await
            .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    // Release alone cannot choose a terminal outcome for an unsettled
    // run, even with genuine changed-boot evidence.
    let changed = LocalBootObservation::from_macos_read(scope.runtime.machine_id, Uuid::new_v4());
    assert_eq!(
        release_admitted_scope_after_boot(&a, &scope, &physical, changed, time(ENDED))
            .await
            .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(record(&b, "lost").await, original);
    let mut next = admission.clone();
    next.boot_witness = None;
    next.execution_scope_id = None;
    let next_definition = definition();
    let (recovered, attempt) = tokio::join!(
        recover_admitted_run_after_boot(&a, &scope, &physical, changed, time(ENDED)),
        admit_run(&b, run("next", &next_definition, &next, None)),
    );
    assert_eq!(recovered.unwrap(), RoutineRunChangeResult::Applied);
    let recovered = record(&b, "lost").await;
    assert_eq!(
        recovered.terminal_status,
        Some(RoutineRunTerminalStatus::Interrupted)
    );
    assert_eq!(recovered.reason_code, Some(RoutineRunReasonCode::OwnerLost));
    assert_eq!(recovered.scope_cessation_at.as_deref(), Some(ENDED));
    assert!(!recovered.blocks_relaunch(&RoutineLiveEvidence::default()));
    match attempt.unwrap() {
        RoutineRunAdmitResult::ConfirmationRequired(id) => assert_eq!(id, "lost"),
        RoutineRunAdmitResult::Unsettled(blocker) => assert_eq!(blocker, original),
        other => panic!("unexpected admission after recovery: {other:?}"),
    }
    assert_eq!(
        admit_run(&b, run("next", &next_definition, &next, None))
            .await
            .unwrap(),
        RoutineRunAdmitResult::ConfirmationRequired("lost".into())
    );
}

#[tokio::test]
async fn invalid_release_metadata_without_bound_terminal_outcome_is_not_readable() {
    let temp = tempfile::tempdir().unwrap();
    let db = pool(&temp.path().join("routines.db")).await;
    admit_run(&db, run("legacy-unbound", &definition(), &metadata(), None))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE routine_runs SET scope_cessation_at = ? WHERE routine_run_id = 'legacy-unbound'",
    )
    .bind(RELEASED)
    .execute(&db)
    .await
    .unwrap();
    assert!(read_run_by_id(&db, "legacy-unbound").await.is_err());
    let db = pool(&temp.path().join("scoped.db")).await;
    let mut admission = metadata();
    seed_scoped_record(
        &db,
        &mut admission,
        "unsettled",
        None,
        BootPlatform::MacOs,
        false,
    )
    .await;
    sqlx::query(
        "UPDATE routine_runs SET scope_cessation_at = ? WHERE routine_run_id = 'unsettled'",
    )
    .bind(RELEASED)
    .execute(&db)
    .await
    .unwrap();
    assert!(read_run_by_id(&db, "unsettled").await.is_err());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn live_marked_protocol_outcome_checks_original_row_and_rolls_back_both_facts() {
    use crate::process::execution_scope::ExecutionScopePlan;
    use std::{cell::Cell, ffi::OsStr};

    for (outcome, status, first_prompt) in [
        (
            RoutineProtocolOutcome::Completed,
            RoutineRunTerminalStatus::Done,
            Some(ENDED),
        ),
        (
            RoutineProtocolOutcome::CancelledBeforePrompt,
            RoutineRunTerminalStatus::Stopped,
            None,
        ),
        (
            RoutineProtocolOutcome::TerminalAgentError,
            RoutineRunTerminalStatus::Failed,
            Some(ENDED),
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let db = pool(&temp.path().join("routines.db")).await;
        let mut admission = metadata();
        let scope = boot_scope(&admission, "live");
        let prior = LocalBootObservation::from_macos_read(scope.runtime.machine_id, Uuid::new_v4())
            .unwrap();
        let boot = RoutineBootWitness::new_bound(scope.clone(), prior, physical_binding()).unwrap();
        let plan = ExecutionScopePlan::new();
        admission.boot_witness = Some(boot.clone());
        admission.execution_scope_id = Some(plan.id());
        admit_run(
            &db,
            run("live", &definition(), &admission, Some(Uuid::new_v4())),
        )
        .await
        .unwrap();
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
            bind_admitted_execution_scope(&db, &scope, &boot, &witness)
                .await
                .unwrap(),
            RoutineRunChangeResult::Applied
        );
        let tree = prepared.activate().await.unwrap();
        assert_eq!(
            change_admitted_run(
                &db,
                "live",
                admission.runtime,
                time(LATER),
                RoutineRunChange::LinkSession {
                    source_session_id: "native",
                    agent_session_id: "codex:native"
                }
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Applied
        );
        let before = record(&db, "live").await;
        let checks = Cell::new(0);
        let refused = record_admitted_run_protocol_outcome_checked(
            &db,
            "live",
            admission.runtime,
            time(ENDED),
            outcome,
            "native",
            "codex:native",
            Some("confirmed"),
            &witness,
            Some(&before),
            || {
                checks.set(checks.get() + 1);
                if checks.get() == 3 {
                    Err(RoutineStoreError::General(
                        "current marked source unavailable".into(),
                    ))
                } else {
                    Ok(())
                }
            },
        )
        .await;
        assert!(refused.is_err());
        assert_eq!(checks.get(), 3);
        // The final source recheck is inside the same writer; neither
        // prompt proof nor terminal result becomes visible on refusal.
        assert_eq!(record(&db, "live").await, before);
        assert_eq!(
            record_admitted_run_protocol_outcome_checked(
                &db,
                "live",
                admission.runtime,
                time(ENDED),
                outcome,
                "native",
                "codex:native",
                Some("confirmed"),
                &witness,
                Some(&before),
                || Ok(())
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Applied
        );
        let terminal = record(&db, "live").await;
        assert_eq!(terminal.terminal_status, Some(status));
        assert_eq!(terminal.first_prompt_at.as_deref(), first_prompt);
        assert!(terminal.has_unreleased_execution_scope());
        for (original, detail, result) in [
            (
                &before,
                "confirmed",
                RoutineRunChangeResult::InvalidTransition,
            ),
            (
                &terminal,
                "different receipt",
                RoutineRunChangeResult::InvalidTransition,
            ),
            (&terminal, "confirmed", RoutineRunChangeResult::Settled),
        ] {
            assert_eq!(
                record_admitted_run_protocol_outcome_checked(
                    &db,
                    "live",
                    admission.runtime,
                    time(ENDED),
                    outcome,
                    "native",
                    "codex:native",
                    Some(detail),
                    &witness,
                    Some(original),
                    || Ok(())
                )
                .await
                .unwrap(),
                result
            );
            assert_eq!(record(&db, "live").await, terminal);
        }
        tree.kill().await;
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn live_exact_prepared_scope_keeps_final_result_without_cessation() {
    use crate::process::execution_scope::ExecutionScopePlan;
    use std::ffi::OsStr;
    for (outcome, status, reason) in [
        (
            RoutineProtocolOutcome::Completed,
            RoutineRunTerminalStatus::Done,
            None,
        ),
        (
            RoutineProtocolOutcome::Cancelled,
            RoutineRunTerminalStatus::Stopped,
            Some(RoutineRunReasonCode::Cancelled),
        ),
        (
            RoutineProtocolOutcome::CancelledBeforePrompt,
            RoutineRunTerminalStatus::Stopped,
            Some(RoutineRunReasonCode::Cancelled),
        ),
        (
            RoutineProtocolOutcome::TerminalAgentError,
            RoutineRunTerminalStatus::Failed,
            Some(RoutineRunReasonCode::AgentError),
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let db = pool(&temp.path().join("routines.db")).await;
        let mut admission = metadata();
        let scope = boot_scope(&admission, "live");
        let prior = LocalBootObservation::from_macos_read(scope.runtime.machine_id, Uuid::new_v4())
            .unwrap();
        let boot = RoutineBootWitness::new_bound(scope.clone(), prior, physical_binding()).unwrap();
        let plan = ExecutionScopePlan::new();
        admission.boot_witness = Some(boot.clone());
        admission.execution_scope_id = Some(plan.id());
        let key = Some(Uuid::new_v4());
        admit_run(&db, run("live", &definition(), &admission, key))
            .await
            .unwrap();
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
            bind_admitted_execution_scope(&db, &scope, &boot, &witness)
                .await
                .unwrap(),
            RoutineRunChangeResult::Applied
        );
        assert_eq!(
            record_admitted_run_protocol_outcome(
                &db,
                "live",
                admission.runtime,
                time(ENDED),
                outcome,
                "native",
                "codex:native",
                None,
                &witness
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        let tree = prepared.activate().await.unwrap();
        let link = RoutineRunChange::LinkSession {
            source_session_id: "native",
            agent_session_id: "codex:native",
        };
        assert_eq!(
            change_admitted_run(&db, "live", admission.runtime, time(LATER), link)
                .await
                .unwrap(),
            RoutineRunChangeResult::Applied
        );
        let pre_send = outcome == RoutineProtocolOutcome::CancelledBeforePrompt;
        assert_eq!(
            record_admitted_run_protocol_outcome(
                &db,
                "live",
                admission.runtime,
                time(ENDED),
                RoutineProtocolOutcome::Cancelled,
                "native",
                "codex:native",
                None,
                &witness
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        if !pre_send {
            assert_eq!(
                change_admitted_run(
                    &db,
                    "live",
                    admission.runtime,
                    time(LATER),
                    RoutineRunChange::FirstPrompt,
                )
                .await
                .unwrap(),
                RoutineRunChangeResult::Applied
            );
            assert_eq!(
                record_admitted_run_protocol_outcome(
                    &db,
                    "live",
                    admission.runtime,
                    time(ENDED),
                    RoutineProtocolOutcome::CancelledBeforePrompt,
                    "native",
                    "codex:native",
                    None,
                    &witness,
                )
                .await
                .unwrap(),
                RoutineRunChangeResult::InvalidTransition
            );
        }
        let other = ExecutionScopePlan::new()
            .command(
                OsStr::new("/bin/sh"),
                &["-c".into(), "read -r input".into()],
            )
            .prepare()
            .await
            .unwrap();
        let before = record(&db, "live").await;
        assert_eq!(
            record_admitted_run_protocol_outcome(
                &db,
                "live",
                admission.runtime,
                time(ENDED),
                outcome,
                "native",
                "codex:native",
                None,
                other.witness()
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        other.abort().await;
        let foreign = RoutineExecutionOwner {
            instance_id: Uuid::new_v4(),
            ..admission.runtime
        };
        assert_eq!(
            record_admitted_run_protocol_outcome(
                &db,
                "live",
                foreign,
                time(ENDED),
                outcome,
                "native",
                "codex:native",
                None,
                &witness
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::WrongOwner
        );
        assert_eq!(
            record_admitted_run_protocol_outcome(
                &db,
                "live",
                admission.runtime,
                time(ENDED),
                outcome,
                "other",
                "codex:native",
                None,
                &witness
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        assert_eq!(
            change_admitted_run(
                &db,
                "live",
                admission.runtime,
                time(ENDED),
                RoutineRunChange::Settle {
                    status,
                    reason: reason.clone(),
                    detail: None,
                    refusal: None
                }
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::InvalidTransition
        );
        assert_eq!(record(&db, "live").await, before);
        // The fixture supplies the trusted host's protocol result; it does
        // not prove real ACP terminal events (the next runtime slice owns
        // that integration). The actual process-generation witness is real.
        assert_eq!(
            record_admitted_run_protocol_outcome(
                &db,
                "live",
                admission.runtime,
                time(ENDED),
                outcome,
                "native",
                "codex:native",
                Some("confirmed"),
                &witness
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Applied
        );
        let terminal = record(&db, "live").await;
        assert_eq!(terminal.terminal_status, Some(status));
        assert_eq!(terminal.reason_code, reason);
        assert_eq!(terminal.first_prompt_at.is_none(), pre_send);
        assert!(terminal.has_unreleased_execution_scope());
        assert_eq!(terminal.terminal_reason.as_deref(), Some("confirmed"));
        assert_eq!(
            record_admitted_run_protocol_outcome(
                &db,
                "live",
                admission.runtime,
                time(RELEASED),
                RoutineProtocolOutcome::Completed,
                "native",
                "codex:native",
                Some("late"),
                &witness
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Settled
        );
        assert_eq!(record(&db, "live").await, terminal);
        tree.kill().await;
        let proof = witness
            .confirmed_cessation()
            .expect("the original native process group has ended");
        let mut next = admission.clone();
        next.boot_witness = None;
        next.execution_scope_id = None;
        assert!(!terminal.blocks_relaunch(&RoutineLiveEvidence::default()));
        assert!(
            read_admission_blocker(&mut *db.acquire().await.unwrap(), ".", "routine")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            release_admitted_scope_after_process_cessation(
                &db,
                "live",
                admission.runtime,
                time(RELEASED),
                &witness,
                &proof,
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Applied
        );
        assert_eq!(
            record(&db, "live").await,
            RoutineRunRecord {
                scope_cessation_at: Some(RELEASED.into()),
                ..terminal
            }
        );
    }
}

fn recovery_inventory_admission(name: &str) -> RoutineRunAdmission {
    let mut admission = metadata();
    admission.owner.kind = RoutineOwnerKind::Collection;
    admission.owner.owner_path = format!("collections/{name}");
    admission
}

#[tokio::test]
async fn recovery_inventory_keeps_every_admitted_blocker_but_not_released_or_legacy_history() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let db = pool(&path).await;
    let def = definition();
    let mut unbound = recovery_inventory_admission("unbound");
    let intent = boot_scope(&unbound, "z-unbound");
    let observed = BootPlatform::Linux
        .observe(intent.runtime.machine_id, Uuid::new_v4())
        .unwrap();
    unbound.boot_witness = RoutineBootWitness::new_bound(intent, observed, physical_binding());
    unbound.execution_scope_id = Some(Uuid::new_v4());
    assert!(matches!(
        admit_run(&db, run("z-unbound", &def, &unbound, None))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    // Ordinary admitted ACP and Runtime actions without a process-scope
    // observation are still unresolved admitted work.
    let ordinary = recovery_inventory_admission("ordinary");
    assert!(matches!(
        admit_run(&db, run("y-ordinary", &def, &ordinary, None))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    let mut property = recovery_inventory_admission("property");
    property.executor = RoutineExecutionAgent::Runtime;
    property.trigger = RoutineExecutionTrigger::Event {
        event: CollectionEvent::FieldChanged,
        entry_path: "collections/property/item.md".into(),
    };
    property.initiator = RoutineRunInitiator::Automatic {
        participant_id: Uuid::new_v4(),
    };
    let mut property_def = definition();
    property_def.trigger = RoutineTrigger::Event {
        event: CollectionEvent::FieldChanged,
        match_: None,
    };
    property_def.action = RoutineAction::UpdateProperties {
        target: RoutineActionTarget::TriggerItem,
        set: std::collections::BTreeMap::new(),
    };
    let mut property_run = run("x-property", &property_def, &property, None);
    property_run.launch_id = None;
    assert!(matches!(
        admit_run(&db, property_run).await.unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    let mut normal = recovery_inventory_admission("normal");
    seed_scoped_record(
        &db,
        &mut normal,
        "a-terminal-fenced",
        None,
        BootPlatform::Linux,
        true,
    )
    .await;
    let mut crash = recovery_inventory_admission("crash");
    seed_scoped_record(
        &db,
        &mut crash,
        "m-crash-bound",
        None,
        BootPlatform::MacOs,
        false,
    )
    .await;
    let mut released = recovery_inventory_admission("released");
    let (scope, _) = seed_scoped_record(
        &db,
        &mut released,
        "b-released",
        None,
        BootPlatform::Linux,
        true,
    )
    .await;
    let changed = BootPlatform::Linux.observe(scope.runtime.machine_id, Uuid::new_v4());
    assert_eq!(
        release_admitted_scope_after_boot(
            &db,
            &scope,
            &physical_binding(),
            changed,
            time(RELEASED),
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );

    let settled = recovery_inventory_admission("settled");
    assert!(matches!(
        admit_run(&db, run("c-settled-unscoped", &def, &settled, None))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    assert_eq!(
        change_admitted_run(
            &db,
            "c-settled-unscoped",
            settled.runtime,
            time(ENDED),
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

    // Historic pre-admission rows remain readable and do not acquire new
    // execution protection. Span the keyset page boundary as well.
    let mut tx = db.begin().await.unwrap();
    for index in 0..130 {
        let id = format!("h-legacy-{index:03}");
        sqlx::query("INSERT INTO routine_runs (routine_run_id, routine_id, owner_path, trigger_type, definition_fingerprint, definition_json, launch_id, source, agent_session_id, created_at, updated_at, launch_transport, terminal_status) VALUES (?, 'legacy', '.', 'manual', 'old', '{}', ?, 'codex', 'codex:old', ?, ?, 'acp', 'stopped')")
            .bind(&id).bind(&id).bind(ACCEPTED).bind(ACCEPTED)
            .execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    let expected = vec![
        record(&db, "m-crash-bound").await,
        record(&db, "x-property").await,
        record(&db, "y-ordinary").await,
        record(&db, "z-unbound").await,
    ];
    let closed = record(&db, "b-released").await;
    db.close().await;
    let reopened = pool(&path).await;
    assert_eq!(read_recovery_blockers(&reopened).await.unwrap(), expected);
    assert_eq!(record(&reopened, "b-released").await, closed);
    for prior in expected {
        assert_eq!(record(&reopened, &prior.routine_run_id).await, prior);
    }
}

#[tokio::test]
async fn recovery_inventory_refuses_damaged_admission_even_when_sql_blocker_looks_closed() {
    let temp = tempfile::tempdir().unwrap();
    let db = pool(&temp.path().join("routines.db")).await;
    let mut admitted = recovery_inventory_admission("closed");
    let (scope, _) = seed_scoped_record(
        &db,
        &mut admitted,
        "closed",
        None,
        BootPlatform::Linux,
        true,
    )
    .await;
    let changed = BootPlatform::Linux.observe(scope.runtime.machine_id, Uuid::new_v4());
    assert_eq!(
        release_admitted_scope_after_boot(
            &db,
            &scope,
            &physical_binding(),
            changed,
            time(RELEASED),
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied
    );
    assert!(read_recovery_blockers(&db).await.unwrap().is_empty());
    let exact = serde_json::to_string(&admitted).unwrap();
    for malformed in [Some("{}"), Some("null"), None] {
        sqlx::query("UPDATE routine_runs SET admission_json = ? WHERE routine_run_id = 'closed'")
            .bind(malformed)
            .execute(&db)
            .await
            .unwrap();
        assert!(read_recovery_blockers(&db).await.is_err());
        sqlx::query("UPDATE routine_runs SET admission_json = ? WHERE routine_run_id = 'closed'")
            .bind(&exact)
            .execute(&db)
            .await
            .unwrap();
    }
    sqlx::query(
        "UPDATE routine_runs SET scope_cessation_at = 'invalid' WHERE routine_run_id = 'closed'",
    )
    .execute(&db)
    .await
    .unwrap();
    assert!(read_recovery_blockers(&db).await.is_err());
    sqlx::query("UPDATE routine_runs SET scope_cessation_at=? WHERE routine_run_id='closed'")
        .bind(RELEASED)
        .execute(&db)
        .await
        .unwrap();

    // The ordinary history decoder intentionally does not reconstruct the
    // accepted definition or fully validate an unscoped admission. A
    // malformed closed-looking admitted row must nevertheless refuse this
    // startup inventory rather than being silently omitted.
    let ordinary = recovery_inventory_admission("ordinary");
    assert!(matches!(
        admit_run(&db, run("ordinary-closed", &definition(), &ordinary, None))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    assert_eq!(
        change_admitted_run(
            &db,
            "ordinary-closed",
            ordinary.runtime,
            time(ENDED),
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
    let exact = record(&db, "ordinary-closed").await;
    assert!(read_recovery_blockers(&db).await.unwrap().is_empty());
    let mut bad_identity = ordinary.clone();
    bad_identity.runtime.instance_id = Uuid::nil();
    let mut bad_owner = ordinary.clone();
    bad_owner.owner.kind = RoutineOwnerKind::Space;
    let mut bad_project = ordinary.clone();
    bad_project.project_id.clear();
    for damaged in [bad_identity, bad_owner, bad_project] {
        sqlx::query(
            "UPDATE routine_runs SET admission_json=? WHERE routine_run_id='ordinary-closed'",
        )
        .bind(serde_json::to_string(&damaged).unwrap())
        .execute(&db)
        .await
        .unwrap();
        assert!(read_recovery_blockers(&db).await.is_err());
    }
    sqlx::query("UPDATE routine_runs SET admission_json=? WHERE routine_run_id='ordinary-closed'")
        .bind(serde_json::to_string(&ordinary).unwrap())
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE routine_runs SET definition_json='{}' WHERE routine_run_id='ordinary-closed'",
    )
    .execute(&db)
    .await
    .unwrap();
    assert!(read_recovery_blockers(&db).await.is_err());
    sqlx::query("UPDATE routine_runs SET definition_json=? WHERE routine_run_id='ordinary-closed'")
        .bind(&exact.definition_json)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE routine_runs SET terminal_observed_at='invalid' WHERE routine_run_id='ordinary-closed'")
        .execute(&db).await.unwrap();
    assert!(read_recovery_blockers(&db).await.is_err());
    sqlx::query(
        "UPDATE routine_runs SET terminal_observed_at=? WHERE routine_run_id='ordinary-closed'",
    )
    .bind(&exact.terminal_observed_at)
    .execute(&db)
    .await
    .unwrap();
    assert!(read_recovery_blockers(&db).await.unwrap().is_empty());

    // SQLite's historic non-STRICT text primary key allows NULL and blob
    // keys. They must neither be skipped nor prevent keyset progress.
    for id in ["NULL", "x'ff'"] {
        sqlx::query(&format!("INSERT INTO routine_runs (routine_run_id, routine_id, owner_path, trigger_type, definition_fingerprint, definition_json, launch_id, source, agent_session_id, created_at, updated_at, launch_transport, terminal_status) VALUES ({id}, 'legacy', '.', 'manual', 'old', '{{}}', 'legacy-bad-key', 'codex', 'codex:old', ?, ?, 'acp', 'stopped')"))
            .bind(ACCEPTED).bind(ACCEPTED).execute(&db).await.unwrap();
        assert!(read_recovery_blockers(&db).await.is_err());
        sqlx::query("DELETE FROM routine_runs WHERE launch_id='legacy-bad-key'")
            .execute(&db)
            .await
            .unwrap();
    }
    assert!(read_recovery_blockers(&db).await.unwrap().is_empty());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "clearance_pending_tests.rs"]
mod clearance_pending_tests;

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn scoped_no_send_fixture() -> (
    tempfile::TempDir,
    SqlitePool,
    RoutineRunAdmission,
    crate::process::execution_scope::ExecutionScopeWitness,
    crate::process::ProcessTree,
) {
    use crate::process::execution_scope::ExecutionScopePlan;
    use std::ffi::OsStr;
    let temp = tempfile::tempdir().unwrap();
    let db = pool(&temp.path().join("no-send.db")).await;
    let mut admission = metadata();
    let scope = boot_scope(&admission, "no-send");
    #[cfg(target_os = "macos")]
    let prior =
        LocalBootObservation::from_macos_read(scope.runtime.machine_id, Uuid::new_v4()).unwrap();
    #[cfg(target_os = "linux")]
    let prior =
        LocalBootObservation::from_linux_read(scope.runtime.machine_id, Uuid::new_v4()).unwrap();
    let boot = RoutineBootWitness::new_bound(scope.clone(), prior, physical_binding()).unwrap();
    let plan = ExecutionScopePlan::new();
    admission.boot_witness = Some(boot.clone());
    admission.execution_scope_id = Some(plan.id());
    assert!(matches!(
        admit_run(
            &db,
            run("no-send", &definition(), &admission, Some(Uuid::new_v4()))
        )
        .await
        .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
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
        bind_admitted_execution_scope(&db, &scope, &boot, &witness)
            .await
            .unwrap(),
        RoutineRunChangeResult::Applied
    );
    let before = record(&db, "no-send").await;
    let settlement = RoutineScopedNoSendSettlement::new(
        before.clone(),
        time(ENDED),
        RoutineScopedNoSendReason::DispatchFailed,
        "definite refusal",
        "native",
        "codex:native",
    )
    .unwrap();
    assert_eq!(
        record_admitted_scoped_no_send_checked(
            &db,
            admission.runtime,
            &witness,
            &settlement,
            || Ok(())
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(record(&db, "no-send").await, before);
    let tree = prepared.activate().await.unwrap();
    (temp, db, admission, witness, tree)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
#[tokio::test]
async fn live_scoped_no_send_exact_atomic_link_readback_and_fence() {
    use RoutineRunChangeResult::*;
    for (reason, status, code) in [
        (
            RoutineScopedNoSendReason::DispatchFailed,
            RoutineRunTerminalStatus::Failed,
            RoutineRunReasonCode::DispatchFailed,
        ),
        (
            RoutineScopedNoSendReason::Cancelled,
            RoutineRunTerminalStatus::Stopped,
            RoutineRunReasonCode::Cancelled,
        ),
    ] {
        let (_temp, db, admission, witness, _tree) = scoped_no_send_fixture().await;
        let before = record(&db, "no-send").await;
        assert!(before.source_session_id.is_none());
        let settlement = RoutineScopedNoSendSettlement::new(
            before.clone(),
            time(ENDED),
            reason,
            "  no send  ",
            "native",
            "codex:native",
        )
        .unwrap();
        assert_eq!(
            change_admitted_run(
                &db,
                "no-send",
                admission.runtime,
                time(ENDED),
                RoutineRunChange::Settle {
                    status,
                    reason: Some(code.clone()),
                    detail: None,
                    refusal: None
                }
            )
            .await
            .unwrap(),
            InvalidTransition,
        );
        let foreign = RoutineExecutionOwner {
            instance_id: Uuid::new_v4(),
            ..admission.runtime
        };
        assert_eq!(
            record_admitted_scoped_no_send_checked(&db, foreign, &witness, &settlement, || Ok(()))
                .await
                .unwrap(),
            WrongOwner
        );
        assert_eq!(record(&db, "no-send").await, before);
        assert_eq!(
            record_admitted_scoped_no_send_checked(
                &db,
                admission.runtime,
                &witness,
                &settlement,
                || Ok(())
            )
            .await
            .unwrap(),
            Applied
        );
        let terminal = record(&db, "no-send").await;
        assert!(settlement.matches_readback(&terminal));
        assert_eq!(terminal.terminal_status, Some(status));
        assert_eq!(terminal.reason_code, Some(code));
        assert_eq!(terminal.source_session_id.as_deref(), Some("native"));
        assert_eq!(terminal.agent_session_id, "codex:native");
        assert!(terminal.first_prompt_at.is_none());
        assert!(terminal.has_unreleased_execution_scope());
        assert_eq!(
            record_admitted_scoped_no_send_checked(
                &db,
                admission.runtime,
                &witness,
                &settlement,
                || Ok(())
            )
            .await
            .unwrap(),
            Settled
        );
        let conflict = RoutineScopedNoSendSettlement::new(
            before,
            time(ENDED),
            reason,
            "different refusal",
            "native",
            "codex:native",
        )
        .unwrap();
        assert_eq!(
            record_admitted_scoped_no_send_checked(
                &db,
                admission.runtime,
                &witness,
                &conflict,
                || Ok(())
            )
            .await
            .unwrap(),
            InvalidTransition
        );
        assert_eq!(record(&db, "no-send").await, terminal);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
#[tokio::test]
async fn live_scoped_no_send_rolls_back_link_on_failed_exact_recheck_or_terminal_write() {
    use RoutineRunChangeResult::*;
    let (_temp, db, admission, witness, _tree) = scoped_no_send_fixture().await;
    let before = record(&db, "no-send").await;
    let settlement = RoutineScopedNoSendSettlement::new(
        before.clone(),
        time(ENDED),
        RoutineScopedNoSendReason::DispatchFailed,
        "refused",
        "native",
        "codex:native",
    )
    .unwrap();
    let checks = std::cell::Cell::new(0);
    assert!(
        record_admitted_scoped_no_send_checked(
            &db,
            admission.runtime,
            &witness,
            &settlement,
            || {
                checks.set(checks.get() + 1);
                if checks.get() == 3 {
                    Err(RoutineStoreError::General(
                        "changed source after writer waits".into(),
                    ))
                } else {
                    Ok(())
                }
            },
        )
        .await
        .is_err()
    );
    assert_eq!(record(&db, "no-send").await, before);
    sqlx::query("CREATE TRIGGER refusal_failure BEFORE UPDATE OF terminal_status ON routine_runs WHEN NEW.terminal_status IS NOT NULL BEGIN SELECT RAISE(ABORT, 'fixture terminal failure'); END").execute(&db).await.unwrap();
    assert!(
        record_admitted_scoped_no_send_checked(
            &db,
            admission.runtime,
            &witness,
            &settlement,
            || Ok(()),
        )
        .await
        .is_err()
    );
    assert_eq!(record(&db, "no-send").await, before);
    sqlx::query("DROP TRIGGER refusal_failure")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE routine_runs SET source_session_id='other', agent_session_id='codex:other' WHERE routine_run_id='no-send'").execute(&db).await.unwrap();
    let changed = record(&db, "no-send").await;
    assert_eq!(
        record_admitted_scoped_no_send_checked(
            &db,
            admission.runtime,
            &witness,
            &settlement,
            || Ok(())
        )
        .await
        .unwrap(),
        InvalidTransition
    );
    assert_eq!(record(&db, "no-send").await, changed);
    sqlx::query("UPDATE routine_runs SET source_session_id=NULL, agent_session_id=? WHERE routine_run_id='no-send'").bind(&before.agent_session_id).execute(&db).await.unwrap();
    assert_eq!(record(&db, "no-send").await, before);
    assert_eq!(
        record_admitted_scoped_no_send_checked(
            &db,
            admission.runtime,
            &witness,
            &settlement,
            || Ok(())
        )
        .await
        .unwrap(),
        Applied
    );
    assert!(settlement.matches_readback(&record(&db, "no-send").await));
}

#[tokio::test]
async fn run_state_reserves_until_commit_but_only_live_execution_is_active() {
    use crate::routines::lifecycle::{ExecutionEvidence as Evidence, Interruption, RunState};
    use RoutineRunLiveState::{RequiresAction, Running};
    use RoutineRunTerminalStatus::*;

    let temp = tempfile::tempdir().unwrap();
    let db = pool(&temp.path().join("routines.db")).await;
    let RoutineRunAdmitResult::Admitted(mut row) = admit_run(
        &db,
        run("agent", &definition(), &metadata(), Some(Uuid::new_v4())),
    )
    .await
    .unwrap() else {
        panic!()
    };
    let projection = |record: &RoutineRunRecord, evidence| {
        record.to_ref(&RoutineLiveEvidence::from_attempts([(
            record.routine_run_id.clone(),
            evidence,
        )]))
    };
    let before_binding = projection(&row, Evidence::Work);
    assert!(before_binding.active && before_binding.source_session_id.is_none());
    let starting = row.run_state(Evidence::Work);
    assert_eq!(starting, RunState::Starting);
    assert!(starting.active() && starting.reserved());
    assert_eq!(
        row.run_state(Evidence::OriginalTurn(Running)),
        RunState::Unverified
    );
    row.source_session_id = Some("session".into());
    row.first_prompt_at = Some(LATER.into());
    assert_eq!(row.run_state(Evidence::Work), RunState::Unverified);
    for live in [Running, RequiresAction] {
        let state = row.run_state(Evidence::OriginalTurn(live));
        assert_eq!(state, RunState::Active(live));
        assert!(state.active() && state.reserved());
        let target = projection(&row, Evidence::OriginalTurn(live));
        assert!(target.active && !target.awaiting_outcome);
        assert_eq!(target.source_session_id.as_deref(), Some("session"));
    }
    for (evidence, expected) in [
        (Evidence::Unverified, RunState::Unverified),
        (Evidence::Finalizing, RunState::Finalizing),
        (
            Evidence::OwnerLost,
            RunState::Interrupt(Interruption::OwnerLost),
        ),
        (
            Evidence::RuntimeStopped,
            RunState::Interrupt(Interruption::RuntimeStopped),
        ),
    ] {
        let state = row.run_state(evidence);
        assert_eq!(state, expected);
        assert!(!state.active() && state.reserved());
        assert!(projection(&row, evidence).awaiting_outcome);
    }

    // Neither a late reply nor a manual continuation in the same chat
    // supersedes the first result. A new key may proceed after failure.
    row.session_status = None;
    row.terminal_observed_at = Some(ENDED.into());
    for (outcome, reason_code, confirm_manual) in [
        (Done, None, false),
        (Failed, Some(RoutineRunReasonCode::AgentError), false),
        (Stopped, Some(RoutineRunReasonCode::Cancelled), false),
        (
            NeedsInput,
            Some(RoutineRunReasonCode::WaitLimit {
                kind: RoutinePendingInputKind::Question,
                subject: "question".into(),
            }),
            false,
        ),
        (Interrupted, Some(Interruption::OwnerLost.reason()), true),
        (
            Interrupted,
            Some(RoutineRunReasonCode::ConnectionLost),
            true,
        ),
        (
            Interrupted,
            Some(Interruption::RuntimeStopped.reason()),
            false,
        ),
    ] {
        row.terminal_status = Some(outcome);
        row.reason_code = reason_code;
        row.terminal_reason = Some("detail".into());
        let target = projection(&row, Evidence::OriginalTurn(Running));
        assert!(!target.active && !target.awaiting_outcome);
        assert_eq!(
            target.failure,
            (outcome == Failed).then_some(crate::routines::model::RoutineRunFailure::Agent)
        );
        assert!(!serde_json::to_string(&target).unwrap().contains("detail"));
        let state = row.run_state(Evidence::OriginalTurn(Running));
        assert_eq!(
            state,
            RunState::Finished {
                outcome,
                confirm_manual
            }
        );
        assert!(!state.active() && !state.reserved());
        assert_eq!(row.run_state(Evidence::OwnerLost), state);
    }

    row.admission = None;
    for (terminal, session, outcome) in [
        (None, "failed", Failed),
        (None, "done", Done),
        (None, "stopped", Stopped),
        (Some(Unknown), "done", Unknown),
        (None, "running", Unknown),
    ] {
        row.terminal_status = terminal;
        row.session_status = Some(session.into());
        assert_eq!(
            row.run_state(Evidence::Work),
            RunState::Finished {
                outcome,
                confirm_manual: false
            }
        );
    }
}

#[tokio::test]
async fn reconcile_attempt_returns_original_key_before_and_after_prompt_or_restart() {
    use crate::routines::{automatic_admission::reconcile_attempt, lifecycle::Interruption};
    for submitted in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let db = pool(&path).await;
        let admission = metadata();
        let key = Uuid::new_v4();
        let definition = definition();
        let request = || run("run", &definition, &admission, Some(key));
        let RoutineRunAdmitResult::Admitted(original) = admit_run(&db, request()).await.unwrap()
        else {
            panic!()
        };
        if submitted {
            assert_eq!(
                change_admitted_run(
                    &db,
                    "run",
                    admission.runtime,
                    time(LATER),
                    RoutineRunChange::FirstPrompt
                )
                .await
                .unwrap(),
                RoutineRunChangeResult::Applied
            );
            assert!(
                reconcile_attempt(&db, &original, Interruption::OwnerLost, time(ENDED), || Ok(
                    ()
                ))
                .await
                .is_err()
            );
        }
        let pending = record(&db, "run").await;
        assert_eq!(
            read_run_by_key(&db, &owner(), "routine", key)
                .await
                .unwrap()
                .unwrap(),
            pending
        );
        db.close().await;
        let db = pool(&path).await;
        let settled =
            reconcile_attempt(&db, &pending, Interruption::OwnerLost, time(ENDED), || {
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(settled.reason_code, Some(RoutineRunReasonCode::OwnerLost));
        assert_eq!(
            settled.terminal_status,
            Some(RoutineRunTerminalStatus::Interrupted)
        );
        assert_eq!(settled.first_prompt_at.is_some(), submitted);
        assert_eq!(
            reconcile_attempt(
                &db,
                &pending,
                Interruption::RuntimeStopped,
                time(ENDED),
                || Ok(())
            )
            .await
            .unwrap(),
            settled
        );
        assert_eq!(
            read_run_by_key(&db, &owner(), "routine", key)
                .await
                .unwrap()
                .unwrap(),
            settled
        );
        assert!(matches!(
            admit_run(&db, request()).await.unwrap(),
            RoutineRunAdmitResult::Existing(_)
        ));
        assert!(matches!(
            admit_run(
                &db,
                run("next", &definition, &admission, Some(Uuid::new_v4()))
            )
            .await
            .unwrap(),
            RoutineRunAdmitResult::ConfirmationRequired(_)
        ));
    }
}

#[tokio::test]
async fn manual_confirmation_tracks_local_attempt_across_remote_claim_key_replay_and_race() {
    use crate::routines::model::{RoutineManualProjection, RoutineManualRequest};
    use RoutineRunAdmitResult::*;
    for reason in [
        RoutineRunReasonCode::OwnerLost,
        RoutineRunReasonCode::ConnectionLost,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("routines.db");
        let a = pool(&path).await;
        let b = pool(&path).await;
        let def = definition();
        let mut metadata = metadata();
        metadata.manual_request = Some(RoutineManualRequest {
            projection: RoutineManualProjection::Interface,
            expected_fingerprint: Some("fp".into()),
            confirmed_previous_run_id: None,
        });
        let old_key = Uuid::new_v4();
        assert!(matches!(
            admit_run(&a, run("z-old", &def, &metadata, Some(old_key)))
                .await
                .unwrap(),
            Admitted(_)
        ));
        assert_eq!(
            change_admitted_run(
                &a,
                "z-old",
                metadata.runtime,
                time(LATER),
                RoutineRunChange::Settle {
                    status: RoutineRunTerminalStatus::Interrupted,
                    reason: Some(reason),
                    detail: None,
                    refusal: None
                }
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Applied
        );
        record_remote_claim(
            &a,
            ".",
            "routine",
            "another-machine",
            "fingerprint",
            "other",
            ENDED,
        )
        .await
        .unwrap();
        let history = read_history_page(
            &a,
            RoutineHistorySource {
                project_id: metadata.project_id.clone(),
                machine_id: metadata.runtime.machine_id,
                owner: owner(),
                routine_id: "routine".into(),
            },
            None,
            10,
            |_| false,
        )
        .await
        .unwrap();
        assert!(matches!(
            history.latest,
            Some(RoutineHistoryLatest::Remote { .. })
        ));
        assert_eq!(
            admit_run(&a, run("a", &def, &metadata, Some(Uuid::new_v4())))
                .await
                .unwrap(),
            ConfirmationRequired("z-old".into())
        );
        let mut confirmed = metadata.clone();
        confirmed
            .manual_request
            .as_mut()
            .unwrap()
            .confirmed_previous_run_id = Some("z-old".into());
        let mut tool = confirmed.clone();
        tool.manual_request.as_mut().unwrap().projection = RoutineManualProjection::Agent;
        assert_eq!(
            admit_run(&b, run("tool", &def, &tool, Some(Uuid::new_v4())))
                .await
                .unwrap(),
            StaleConfirmation
        );
        let (one, two) = tokio::join!(
            admit_run(&a, run("a", &def, &confirmed, Some(Uuid::new_v4()))),
            admit_run(&b, run("b", &def, &confirmed, Some(Uuid::new_v4())))
        );
        let current = match (one.unwrap(), two.unwrap()) {
            (Admitted(run), Unsettled(other)) | (Unsettled(other), Admitted(run)) => {
                assert_eq!(run, other);
                run
            }
            _ => panic!("only one client may confirm"),
        };
        assert_eq!(
            change_admitted_run(
                &a,
                &current.routine_run_id,
                metadata.runtime,
                time(ENDED),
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
        assert!(matches!(
            admit_run(&a, run("replay", &def, &confirmed, current.operation_key))
                .await
                .unwrap(),
            Existing(_)
        ));
        assert_eq!(
            admit_run(&a, run("stale", &def, &confirmed, Some(Uuid::new_v4())))
                .await
                .unwrap(),
            StaleConfirmation
        );
        assert!(matches!(
            admit_run(&a, run("new", &def, &metadata, Some(Uuid::new_v4())))
                .await
                .unwrap(),
            Admitted(_)
        ));
    }
}
