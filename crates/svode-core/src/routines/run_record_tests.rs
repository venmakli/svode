use super::*;
use crate::routines::model::{
    CollectionEvent, RoutineActionTarget, RoutineLiveEvidence, RoutinePendingInputKind,
};
use crate::routines::storage;
use crate::runtime::identity::CallerIdentity;

const ACCEPTED: &str = "2026-12-05T12:00:00Z";
const LATER: &str = "2026-12-05T12:00:01Z";
const ENDED: &str = "2026-12-05T12:00:02Z";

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

// A previous prepared writer could persist a bound scope and a terminal
// outcome before the independent release column existed. This fixture uses
// that historical SQL shape; the new writer must not invent release proof.
async fn seed_scoped_record(
    pool: &SqlitePool,
    admission: &mut RoutineRunAdmission,
    id: &str,
    key: Option<Uuid>,
) {
    assert!(matches!(
        admit_run(pool, run(id, &definition(), admission, key))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    sqlx::query(
        "UPDATE routine_runs SET execution_scope_json = '{}',
         admission_json = json_set(admission_json, '$.bootWitness', json('{}'), '$.executionScopeId', ?)
         WHERE routine_run_id = ?",
    )
    .bind(Uuid::new_v4().to_string())
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE routine_runs SET terminal_status = 'done', terminal_reason = 'original protocol result',
         terminal_observed_at = ?, updated_at = ?, session_status = NULL WHERE routine_run_id = ?",
    )
            .bind(ENDED).bind(ENDED).bind(id).execute(pool).await.unwrap();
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
    seed_scoped_record(&db, &mut metadata(), "original", Some(key)).await;
    let before = record(&db, "original").await;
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
    let raw: (String, Option<String>, String) = sqlx::query_as(
        "SELECT execution_scope_json, scope_cessation_at, admission_json
         FROM routine_runs WHERE routine_run_id = 'original'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(raw.0, "{}");
    assert!(raw.1.is_none());
    assert!(raw.2.contains("bootWitness"));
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

fn recovery_inventory_admission(name: &str) -> RoutineRunAdmission {
    let mut admission = metadata();
    admission.owner.kind = RoutineOwnerKind::Collection;
    admission.owner.owner_path = format!("collections/{name}");
    admission
}

#[tokio::test]
async fn recovery_inventory_refuses_damaged_admission_even_when_sql_blocker_looks_closed() {
    let temp = tempfile::tempdir().unwrap();
    let db = pool(&temp.path().join("routines.db")).await;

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

#[tokio::test]
async fn old_scoped_terminal_row_does_not_block_after_schema_upgrade() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("routines.db");
    let a = pool(&path).await;
    let mut admission = metadata();
    let key = Some(Uuid::new_v4());
    seed_scoped_record(&a, &mut admission, "old", key).await;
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
    assert_eq!(
        admit_run(&a, run("retry", &definition(), &admission, key))
            .await
            .unwrap(),
        RoutineRunAdmitResult::Existing(terminal.clone())
    );
    let b = pool(&path).await;
    assert!(
        read_admission_blocker(&mut *b.acquire().await.unwrap(), ".", "routine")
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        admit_run(
            &b,
            run("next", &definition(), &admission, Some(Uuid::new_v4()))
        )
        .await
        .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    assert_eq!(record(&b, "old").await, terminal);
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT scope_cessation_at FROM routine_runs WHERE routine_run_id='old'",
    )
    .fetch_one(&b)
    .await
    .unwrap();
    assert!(stored.is_none());
}
