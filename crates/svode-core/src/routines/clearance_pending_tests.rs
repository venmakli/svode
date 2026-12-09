use super::*;
use crate::{
    git::access::RoutineClaimAttempt,
    index::IndexKey,
    routines::{
        automatic_admission::{
            AutomaticAdmission, AutomaticCoordination, PrepareRemoteResult,
            prepare_remote_automatic,
        },
        boot_witness::PropertyOwnerBootWitness,
        model::{MissedRuns, RoutineTimeBasis},
        operational::clearance_pending::{
            MarkedAdmissionClearance, OtherRetainedRoutineWork, OtherRoutineClearanceEvidence,
            OtherRoutineMarker, RoutineClearanceBlocker, RoutineClearanceSource,
            read_clearance_admission_blocker,
        },
        store_state::{DatabaseIncarnation, RoutineStoreScopeGuard, RoutineStoreState},
    },
};
use std::{future::Future, path::Path, pin::Pin, sync::Arc};

struct IsolatedScope;
impl RoutineStoreScopeGuard for IsolatedScope {
    fn hold<'a>(
        &'a self,
        key: &'a IndexKey,
        dir: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn Send + Sync>, RoutineStoreError>> + Send + 'a>>
    {
        Box::pin(async move {
            if key.project() != dir {
                return Err(RoutineStoreError::General("fixture source".into()));
            }
            Ok(Box::new(()) as Box<dyn Send + Sync>)
        })
    }
}

struct Fixture {
    root: tempfile::TempDir,
    key: IndexKey,
    store: RoutineStoreState,
    db: SqlitePool,
    database: DatabaseIncarnation,
    physical: RoutinePhysicalBootBinding,
}

impl Fixture {
    async fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(root.path().join(".svode")).unwrap();
        let key = IndexKey::Root(root.path().to_owned());
        let store = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
        let db = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        let database = store
            .observe_verified_incarnation(&key, root.path())
            .await
            .unwrap();
        Self {
            root,
            key,
            store,
            db,
            database,
            physical: physical_binding(),
        }
    }

    fn source<'a>(&'a self, admission: &'a RoutineRunAdmission) -> RoutineClearanceSource<'a> {
        RoutineClearanceSource {
            project_id: &admission.project_id,
            owner: &admission.owner,
            routine_id: "routine",
            runtime: admission.runtime,
            physical: &self.physical,
        }
    }

    fn agent_marker<'a>(
        &'a self,
        scope: &'a RoutineBootScope,
        scope_id: Uuid,
    ) -> OtherRoutineMarker<'a> {
        OtherRoutineMarker {
            intent_id: Uuid::new_v4(),
            database: self.database,
            identity: DiscoveryRunIdentity {
                project_id: &scope.project_id,
                owner: &scope.owner,
                routine_id: &scope.routine_id,
                run_id: &scope.routine_run_id,
                runtime: scope.runtime,
                action: RoutineActionType::RunAgent,
                execution_scope_id: Some(scope_id),
                physical: &self.physical,
                property_owner_boot_witness: None,
            },
        }
    }

    async fn read(
        &self,
        source: &RoutineClearanceSource<'_>,
        markers: &[OtherRoutineMarker<'_>],
        retained_work: &[OtherRetainedRoutineWork<'_>],
    ) -> Result<Option<RoutineClearanceBlocker>, RoutineStoreError> {
        self.read_with_host_unknown(source, markers, retained_work, false)
            .await
    }

    async fn read_with_host_unknown(
        &self,
        source: &RoutineClearanceSource<'_>,
        markers: &[OtherRoutineMarker<'_>],
        retained_work: &[OtherRetainedRoutineWork<'_>],
        retained_unknown: bool,
    ) -> Result<Option<RoutineClearanceBlocker>, RoutineStoreError> {
        let verified = self
            .store
            .hold_verified_discovery_store(&self.key, self.root.path())
            .await?;
        verified
            .clearance_admission_blocker(&MarkedAdmissionClearance {
                source: *source,
                other: OtherRoutineClearanceEvidence {
                    markers,
                    retained_work,
                },
                retained_unknown,
            })
            .await
    }

    async fn released(
        &self,
        admission: &mut RoutineRunAdmission,
        id: &str,
    ) -> (RoutineBootScope, Uuid, RoutineRunRecord) {
        // Core persisted evidence fixture, using the existing controlled
        // boot-recovery writer. This does not observe native cessation.
        let (scope, _) =
            seed_scoped_record(&self.db, admission, id, None, BootPlatform::MacOs, true).await;
        let changed = BootPlatform::MacOs.observe(scope.runtime.machine_id, Uuid::new_v4());
        assert_eq!(
            release_admitted_scope_after_boot(
                &self.db,
                &scope,
                &self.physical,
                changed,
                time(RELEASED)
            )
            .await
            .unwrap(),
            RoutineRunChangeResult::Applied
        );
        (
            scope,
            admission.execution_scope_id.unwrap(),
            record(&self.db, id).await,
        )
    }
}

#[tokio::test]
async fn exact_older_released_row_still_fenced_by_marker_or_retained_work_without_marker() {
    let f = Fixture::new().await;
    let mut admission = metadata();
    let (scope, scope_id, old) = f.released(&mut admission, "original").await;
    // A newer history entry is not the original marker's row.
    sqlx::query("INSERT INTO routine_runs (routine_run_id, routine_id, owner_path, trigger_type, definition_fingerprint, definition_json, launch_id, source, agent_session_id, created_at, updated_at, launch_transport, terminal_status) VALUES ('new-history', 'routine', '.', 'manual', 'old', '{}', 'new-history', 'codex', 'codex:new-history', ?, ?, 'acp', 'stopped')")
        .bind(RELEASED).bind(RELEASED).execute(&f.db).await.unwrap();
    let newer = latest_run_record(&f.db, ".", "routine")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(newer.routine_run_id, "new-history");
    let source = f.source(&admission);
    let marker = f.agent_marker(&scope, scope_id);
    let work = OtherRetainedRoutineWork::Agent {
        scope: &scope,
        scope_id,
    };

    assert_eq!(f.read(&source, &[], &[]).await.unwrap(), None);
    assert_eq!(
        f.read(&source, std::slice::from_ref(&marker), &[])
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::ClearancePending(Box::new(
            old.clone()
        )))
    );
    assert_eq!(
        f.read(
            &source,
            std::slice::from_ref(&marker),
            std::slice::from_ref(&work)
        )
        .await
        .unwrap(),
        Some(RoutineClearanceBlocker::ClearancePending(Box::new(
            old.clone()
        )))
    );
    // A failed final handoff may have removed the marker. The same
    // original retained Work alone must still block admission.
    assert_eq!(
        f.read(&source, &[], &[work]).await.unwrap(),
        Some(RoutineClearanceBlocker::ClearancePending(Box::new(
            old.clone()
        )))
    );
    // A legacy history row with the requested run ID is not a
    // matching admitted marker and is not an absent pre-row contender.
    let legacy = boot_scope(&admission, "new-history");
    assert_eq!(
        f.read(&source, &[f.agent_marker(&legacy, scope_id)], &[])
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    let unrelated = RoutineClearanceSource {
        routine_id: "unrelated",
        ..f.source(&admission)
    };
    assert_eq!(f.read(&unrelated, &[], &[]).await.unwrap(), None);
    assert_eq!(record(&f.db, "original").await, old);
    assert_eq!(record(&f.db, "new-history").await, newer);
}

#[tokio::test]
async fn distinct_pre_row_markers_contend_without_proof_of_clearance_or_blanket_latch() {
    let f = Fixture::new().await;
    let admission = metadata();
    let source = f.source(&admission);
    let scope = boot_scope(&admission, "sibling-a");
    let scope_id = Uuid::new_v4();
    let another = boot_scope(&admission, "sibling-b");
    let markers = [
        f.agent_marker(&scope, scope_id),
        f.agent_marker(&another, Uuid::new_v4()),
    ];
    let work = OtherRetainedRoutineWork::Agent {
        scope: &scope,
        scope_id,
    };
    assert_eq!(f.read(&source, &markers, &[]).await.unwrap(), None);
    assert_eq!(
        f.read(&source, &markers, std::slice::from_ref(&work))
            .await
            .unwrap(),
        None
    );
    // An exact other Work whose row AND marker are absent is ambiguous
    // (not evidence that its former durable intent was cleared).
    assert_eq!(
        f.read(&source, &[], std::slice::from_ref(&work))
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    let wrong = OtherRetainedRoutineWork::Agent {
        scope: &scope,
        scope_id: Uuid::new_v4(),
    };
    assert_eq!(
        f.read(&source, &markers, &[wrong]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM routine_runs")
            .fetch_one(&f.db)
            .await
            .unwrap(),
        0
    );
    // A missing admitted journal row is not the absent pre-row case.
    sqlx::query("INSERT INTO routine_automatic_admissions (run_key, owner_path, routine_id, routine_run_id, phase) VALUES ('orphan', '.', 'routine', 'orphan-run', 'action_permitted')")
        .execute(&f.db).await.unwrap();
    assert_eq!(
        f.read(&source, &markers, std::slice::from_ref(&work))
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
}

#[tokio::test]
async fn wrong_physical_store_scope_or_immutable_row_are_never_absent_evidence() {
    let f = Fixture::new().await;
    let other_store = Fixture::new().await;
    let mut admission = metadata();
    let (scope, scope_id, old) = f.released(&mut admission, "original").await;
    let source = f.source(&admission);
    let wrong_physical = RoutinePhysicalBootBinding::new(
        "p-1-1".into(),
        "p-1-2".into(),
        "p-1-3".into(),
        "p-1-9".into(),
    )
    .unwrap();
    let mut wrong = f.agent_marker(&scope, scope_id);
    wrong.database = other_store.database;
    assert_eq!(
        f.read(&source, &[wrong], &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    let mut wrong = f.agent_marker(&scope, scope_id);
    wrong.identity.physical = &wrong_physical;
    assert_eq!(
        f.read(&source, &[wrong], &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    let mut wrong = f.agent_marker(&scope, scope_id);
    wrong.identity.routine_id = "another-routine";
    assert_eq!(
        f.read(&source, &[wrong], &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    let mut wrong = f.agent_marker(&scope, scope_id);
    wrong.identity.runtime.instance_id = Uuid::new_v4();
    assert_eq!(
        f.read(&source, &[wrong], &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    let wrong = f.agent_marker(&scope, Uuid::new_v4());
    assert_eq!(
        f.read(&source, &[wrong], &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    let mut different_launch = scope.clone();
    different_launch.launch_id = "foreign-launch".into();
    let mismatched_work = OtherRetainedRoutineWork::Agent {
        scope: &different_launch,
        scope_id,
    };
    assert_eq!(
        f.read(&source, &[], &[mismatched_work]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    // A distinct absent candidate with a colliding launch can never be
    // treated as a known exact pre-row contender.
    let mut collision = boot_scope(&admission, "absent-candidate");
    collision.launch_id = scope.launch_id.clone();
    let collision_marker = f.agent_marker(&collision, scope_id);
    let collision_work = OtherRetainedRoutineWork::Agent {
        scope: &collision,
        scope_id,
    };
    assert_eq!(
        f.read(&source, &[collision_marker], &[collision_work])
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    // A row's physical boot witness is an independent equality check.
    let wrong_source = RoutineClearanceSource {
        physical: &wrong_physical,
        ..f.source(&admission)
    };
    let mut marker = f.agent_marker(&scope, scope_id);
    marker.identity.physical = &wrong_physical;
    assert_eq!(
        f.read(&wrong_source, &[marker], &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    // Corrupt exact closed-looking metadata is not a PreRow result.
    // The ordinary blocker query alone would not read this record.
    let original_json = sqlx::query_scalar::<_, String>(
        "SELECT admission_json FROM routine_runs WHERE routine_run_id='original'",
    )
    .fetch_one(&f.db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE routine_runs SET admission_json='not-json' WHERE routine_run_id='original'",
    )
    .execute(&f.db)
    .await
    .unwrap();
    assert!(
        f.read(&source, &[f.agent_marker(&scope, scope_id)], &[])
            .await
            .is_err()
    );
    sqlx::query("UPDATE routine_runs SET admission_json=? WHERE routine_run_id='original'")
        .bind(original_json)
        .execute(&f.db)
        .await
        .unwrap();
    assert_eq!(record(&f.db, "original").await, old);
}

#[tokio::test]
async fn neutral_host_unknown_keeps_existing_sql_priority_without_false_clearance() {
    let f = Fixture::new().await;
    let mut admission = metadata();
    let (old, scope_id, _) = f.released(&mut admission, "old").await;
    let source = f.source(&admission);
    let markers = [f.agent_marker(&old, scope_id)];
    // The host can observe mismatch not represented by the selected
    // Work/marker vectors. That is neither empty evidence nor clearance.
    assert_eq!(
        f.read_with_host_unknown(&source, &[], &[], true)
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    assert_eq!(
        f.read_with_host_unknown(&source, &markers, &[], true)
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    seed_scoped_record(
        &f.db,
        &mut admission,
        "active",
        None,
        BootPlatform::MacOs,
        false,
    )
    .await;
    let active = record(&f.db, "active").await;
    let source = f.source(&admission);
    // A known ordinary blocker must retain its precise reason; the
    // neutral read never upgrades it to actual live Work by itself.
    assert_eq!(
        f.read_with_host_unknown(&source, &markers, &[], true)
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::Existing(
            RoutineAdmissionBlocker::Nonterminal(Box::new(active))
        ))
    );
}

#[tokio::test]
async fn active_and_unreleased_typed_blockers_keep_precedence_inside_same_writer_snapshot() {
    let f = Fixture::new().await;
    let mut admission = metadata();
    let (old_scope, old_id, _) = f.released(&mut admission, "old").await;
    let (active, _) = seed_scoped_record(
        &f.db,
        &mut admission,
        "current",
        None,
        BootPlatform::MacOs,
        false,
    )
    .await;
    let active_row = record(&f.db, "current").await;
    let source = f.source(&admission);
    let markers = [f.agent_marker(&old_scope, old_id)];
    assert_eq!(
        f.read(&source, &markers, &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Existing(
            RoutineAdmissionBlocker::Nonterminal(Box::new(active_row.clone()))
        ))
    );
    // Same persisted bound-terminal fixture as seed_scoped_record.
    // A generic run change intentionally cannot settle a bound scope
    // without its actual scoped terminal protocol receipt.
    sqlx::query("UPDATE routine_runs SET terminal_status='done', terminal_reason='original protocol result', terminal_observed_at=?, updated_at=?, session_status=NULL WHERE routine_run_id='current'")
        .bind(ENDED).bind(ENDED).execute(&f.db).await.unwrap();
    let terminal = record(&f.db, "current").await;
    assert_eq!(
        f.read(&source, &markers, &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Existing(
            RoutineAdmissionBlocker::RetainedExecutionFence(Box::new(terminal.clone()))
        ))
    );
    let current_marker = f.agent_marker(&active, admission.execution_scope_id.unwrap());
    let mut transaction = f.db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    // Stage a persisted release *fixture* in the writer's snapshot,
    // then roll it back. The classifier neither writes nor commits.
    sqlx::query("UPDATE routine_runs SET scope_cessation_at=? WHERE routine_run_id='current'")
        .bind(RELEASED)
        .execute(&mut *transaction)
        .await
        .unwrap();
    let released = run_by_id(&mut transaction, "current")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        read_clearance_admission_blocker(
            &mut transaction,
            &source,
            f.database,
            &OtherRoutineClearanceEvidence {
                markers: &[current_marker],
                retained_work: &[]
            },
        )
        .await
        .unwrap(),
        Some(RoutineClearanceBlocker::ClearancePending(Box::new(
            released
        )))
    );
    transaction.rollback().await.unwrap();
    assert_eq!(record(&f.db, "current").await, terminal);
}

#[tokio::test]
async fn pending_automatic_intent_keeps_original_typed_precedence() {
    let f = Fixture::new().await;
    let mut admission = metadata();
    let (old_scope, old_id, old) = f.released(&mut admission, "old").await;
    let mut automatic = admission.clone();
    let mut definition = definition();
    definition.trigger = RoutineTrigger::Schedule {
        cron: "0 * * * *".into(),
        time_basis: RoutineTimeBasis::Fixed {
            timezone: "UTC".into(),
        },
        missed_runs: MissedRuns::RunOnce,
    };
    automatic.trigger = RoutineExecutionTrigger::Schedule {
        nominal_civil_time: "2026-12-05T12:00".into(),
        due_at: ACCEPTED.into(),
    };
    automatic.initiator = RoutineRunInitiator::Automatic {
        participant_id: Uuid::new_v4(),
    };
    let scope = boot_scope(&automatic, "pending");
    automatic.execution_scope_id = Some(Uuid::new_v4());
    automatic.boot_witness = RoutineBootWitness::new_bound(
        scope.clone(),
        BootPlatform::MacOs
            .observe(scope.runtime.machine_id, Uuid::new_v4())
            .unwrap(),
        f.physical.clone(),
    );
    let before = RoutineScheduleState {
        definition_fingerprint: "fingerprint".into(),
        checkpoint_at: "2026-12-05T11:00:00Z".into(),
        next_run_at: ACCEPTED.into(),
    };
    let next = RoutineScheduleState {
        definition_fingerprint: "fingerprint".into(),
        checkpoint_at: LATER.into(),
        next_run_at: "2026-12-05T13:00:00Z".into(),
    };
    write_schedule_state(
        &f.db,
        ".",
        "routine",
        "fingerprint",
        &before.checkpoint_at,
        &before.next_run_at,
    )
    .await
    .unwrap();
    let request = AutomaticAdmission::new(
        "repo",
        AutomaticCoordination::Schedule {
            expected: before.clone(),
            next,
            discarded: None,
        },
        NewAdmittedRoutineRun {
            accepted_at: time(LATER),
            ..run("pending", &definition, &automatic, None)
        },
    )
    .unwrap();
    let attempt = RoutineClaimAttempt::new(
        request.repository_id().into(),
        request.routine_id().into(),
        request.run_key().into(),
        request.definition_fingerprint().into(),
        "fixture-owner".into(),
        time(LATER).timestamp(),
    );
    assert!(matches!(
        prepare_remote_automatic(&f.db, &request, &attempt)
            .await
            .unwrap(),
        PrepareRemoteResult::Prepared
    ));
    let source = f.source(&admission);
    let markers = [
        f.agent_marker(&old_scope, old_id),
        f.agent_marker(&scope, automatic.execution_scope_id.unwrap()),
    ];
    assert_eq!(
        f.read(&source, &markers, &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Existing(
            RoutineAdmissionBlocker::PendingAutomaticIntent
        ))
    );
    assert_eq!(
        f.read_with_host_unknown(&source, &markers, &[], true)
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::Existing(
            RoutineAdmissionBlocker::PendingAutomaticIntent
        ))
    );
    assert_eq!(record(&f.db, "old").await, old);
    assert!(read_run_by_id(&f.db, "pending").await.unwrap().is_none());
    assert_eq!(
        schedule_state(&f.db, ".", "routine").await.unwrap(),
        Some(before)
    );
}

#[tokio::test]
async fn property_marker_and_exact_retained_admission_fence_same_routine_across_action_change() {
    let f = Fixture::new().await;
    let mut property = metadata();
    property.owner = RoutineOwnerDescriptor {
        kind: RoutineOwnerKind::Collection,
        space_id: "root".into(),
        owner_path: "tasks".into(),
    };
    property.executor = RoutineExecutionAgent::Runtime;
    property.trigger = RoutineExecutionTrigger::Event {
        event: CollectionEvent::ItemCreated,
        entry_path: "tasks/one.md".into(),
    };
    let account = CallerIdentity {
        participant_id: Uuid::new_v4(),
        device_id: Uuid::new_v4(),
    };
    property.initiator = RoutineRunInitiator::Automatic {
        participant_id: account.participant_id,
    };
    let intent_id = Uuid::new_v4();
    property.property_owner_boot_witness = PropertyOwnerBootWitness::new(
        &property,
        "routine",
        "property",
        intent_id,
        account,
        f.physical.clone(),
        BootPlatform::MacOs
            .observe(property.runtime.machine_id, Uuid::new_v4())
            .unwrap(),
    )
    .map(Box::new);
    let property_marker = || OtherRoutineMarker {
        intent_id,
        database: f.database,
        identity: DiscoveryRunIdentity {
            project_id: &property.project_id,
            owner: &property.owner,
            routine_id: "routine",
            run_id: "property",
            runtime: property.runtime,
            action: RoutineActionType::UpdateProperties,
            execution_scope_id: None,
            physical: &f.physical,
            property_owner_boot_witness: property.property_owner_boot_witness.as_deref(),
        },
    };
    let source = f.source(&property);
    assert_eq!(
        f.read(&source, &[property_marker()], &[]).await.unwrap(),
        None
    );
    let mut wrong_marker = property_marker();
    wrong_marker.identity.run_id = "foreign-absent";
    assert_eq!(
        f.read(&source, &[wrong_marker], &[]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    let property_definition = RoutineDefinition {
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
    assert!(matches!(
        admit_run(
            &f.db,
            NewAdmittedRoutineRun {
                launch_id: None,
                ..run("property", &property_definition, &property, None)
            }
        )
        .await
        .unwrap(),
        RoutineRunAdmitResult::Admitted(_)
    ));
    // Core terminal history fixture, not a property dispatch or
    // affirmative clearance/settlement proof from this classifier.
    sqlx::query("UPDATE routine_runs SET terminal_status='done',terminal_reason='original property result',terminal_observed_at=?,updated_at=?,session_status=NULL WHERE routine_run_id='property'")
        .bind(ENDED).bind(ENDED).execute(&f.db).await.unwrap();
    let original = record(&f.db, "property").await;
    let marker = property_marker();
    let retained = OtherRetainedRoutineWork::Property {
        intent_id,
        routine_id: "routine",
        run_id: "property",
        admission: &property,
    };
    // Candidate definition can now be ACP; source identity is not
    // dependent on its action or the old definition fingerprint.
    assert_eq!(
        f.read(&source, std::slice::from_ref(&marker), &[])
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::ClearancePending(Box::new(
            original.clone()
        )))
    );
    assert_eq!(
        f.read(&source, &[], std::slice::from_ref(&retained))
            .await
            .unwrap(),
        Some(RoutineClearanceBlocker::ClearancePending(Box::new(
            original.clone()
        )))
    );
    let mut changed = property.clone();
    changed.initiator = RoutineRunInitiator::Automatic {
        participant_id: Uuid::new_v4(),
    };
    let wrong = OtherRetainedRoutineWork::Property {
        intent_id,
        routine_id: "routine",
        run_id: "property",
        admission: &changed,
    };
    assert_eq!(
        f.read(&source, &[marker], &[wrong]).await.unwrap(),
        Some(RoutineClearanceBlocker::Unknown)
    );
    assert_eq!(record(&f.db, "property").await, original);
}
