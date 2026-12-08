use super::*;
use svode_runtime::{
    project_runtime::PreparedCurrentAutomaticPropertyDispatch as PropertyDispatch,
    routine_execution::property_action::{
        AdmittedPreparedPropertyExecution, PROPERTY_ACTION_WORK_OPERATION,
    },
};

const ORIGINAL_ITEM: &str = "---\ntitle: Item\nreviewed: false\n---\n";

impl AutomaticRoutineFixture {
    async fn property_dispatch(
        &self,
    ) -> Result<PropertyDispatch<'_>, CurrentAutomaticDispatchError> {
        self.f
            .placement
            .prepare_current_automatic_property_dispatch(
                &self.f.host.local_project_address("unopened".into()),
                &self.owner.descriptor,
                self.request(),
            )
            .await
    }

    async fn assert_no_property_effect(&self) {
        assert_eq!(
            fs::read_to_string(self.f.project.join("tasks/item.md")).unwrap(),
            ORIGINAL_ITEM
        );
        assert!(!self.program.with_extension("started").exists());
        assert!(!self.program.with_extension("prompted").exists());
    }

    async fn assert_property_winner(
        &self,
        handoff: &AdmittedPreparedPropertyExecution<'_>,
        neutral: &PreparedCurrentAutomaticIntent,
        remote: bool,
    ) {
        let record = handoff.record();
        assert_eq!(record.routine_id, self.routine_id);
        assert_eq!(record.definition_fingerprint, self.fingerprint);
        assert_eq!(record.operation_key, None);
        assert_ne!(
            record.routine_run_id,
            neutral.admission_intent().run().unwrap().routine_run_id
        );
        assert_eq!(handoff.definition(), &self.definition);
        let metadata = record.admission.as_ref().unwrap();
        assert_eq!(metadata.owner, self.owner.descriptor);
        assert_eq!(metadata.executor, RoutineExecutionAgent::Runtime);
        assert_eq!(
            metadata.runtime.instance_id,
            self.f.host.identity().instance_id
        );
        assert_eq!(
            metadata.initiator,
            RoutineRunInitiator::Automatic {
                participant_id: self.f.host.identity().owner().participant_id,
            }
        );
        assert_eq!(
            metadata.trigger,
            neutral.admission_intent().run().unwrap().admission.trigger
        );
        assert!(metadata.property_owner_boot_witness.is_some());
        assert!(metadata.boot_witness.is_none());
        assert!(metadata.execution_scope_id.is_none());
        assert!(record.execution_scope.is_none());
        assert!(record.first_prompt_at.is_none());
        assert!(record.terminal_status.is_none());
        assert_eq!(
            read_run_by_id(&self.pool, &record.routine_run_id)
                .await
                .unwrap()
                .as_ref(),
            Some(record)
        );
        assert_eq!(self.run_count().await, 1);
        assert_eq!(
            sqlx::query_as::<_, (String, String, Option<String>)>(
                "SELECT phase,run_key,routine_run_id FROM routine_automatic_admissions"
            )
            .fetch_one(&self.pool)
            .await
            .unwrap(),
            (
                "admitted".into(),
                neutral.admission_intent().run_key().into(),
                Some(record.routine_run_id.clone())
            )
        );
        // The existing actual Page owner's permit is deliberately not
        // committed until this original handoff is consumed in .4.4a.3.
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&self.pool)
                .await
                .unwrap(),
            if remote { 0 } else { 1 }
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_remote_claims")
                .fetch_one(&self.pool)
                .await
                .unwrap(),
            if remote { 1 } else { 0 }
        );
        if !remote {
            let (leased, seconds) = sqlx::query_as::<_, (String, i64)>(
                "SELECT leased_at,strftime('%s',expires_at)-strftime('%s',leased_at) FROM routine_automatic_leases",
            ).fetch_one(&self.pool).await.unwrap();
            assert_eq!(leased, record.created_at);
            assert_eq!(seconds, 300);
        }
        assert!(pending_remote_claims(&self.pool).await.unwrap().is_empty());
        let event = neutral.event().unwrap();
        let mut expected: serde_json::Value = serde_json::from_str(&event.payload_json).unwrap();
        expected["executionRunId"] = json!(record.routine_run_id);
        assert_eq!(serde_json::to_value(handoff.event()).unwrap(), expected);
        assert_eq!(
            self.event_state().await,
            ("active".into(), Some(record.routine_run_id.clone()))
        );
        let inventory = self.f.lifecycle.status();
        assert_eq!(inventory.work.len(), 1);
        assert_eq!(inventory.work[0].id, handoff.work_id());
        assert_eq!(
            inventory.work[0].work,
            Work::Operation {
                operation: PROPERTY_ACTION_WORK_OPERATION.into(),
                address: RequestAddress::Space {
                    project: self.f.host.local_project_address("unopened".into()),
                    space_id: None,
                },
            }
        );
        let markers = self
            .f
            .listener
            .owner()
            .routine_discovery_inventory(&self.f.host)
            .unwrap();
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].routine_run_id(), record.routine_run_id);
        assert!(markers[0].database_incarnation() == neutral.ready().database_incarnation());
        assert_eq!(
            markers[0].property_owner_boot_witness(),
            metadata.property_owner_boot_witness.as_deref()
        );
        // The actual original Work must still be actionable; simply
        // dropping its lease and retaining a blocked fence is not a handoff.
        handoff
            .verify_current_handoff_for_test(
                &self.f.host,
                self.f.listener.owner(),
                self.f.placement.projects(),
            )
            .await
            .unwrap();
        self.assert_no_property_effect().await;
    }

    async fn assert_property_no_admission(&self) {
        assert_eq!(self.run_count().await, 0);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&self.pool)
                .await
                .unwrap(),
            0
        );
        self.assert_no_property_effect().await;
    }

    fn marker_count(&self) -> usize {
        self.f
            .listener
            .owner()
            .routine_discovery_inventory(&self.f.host)
            .unwrap()
            .len()
    }
}

#[tokio::test]
async fn actual_prepared_server_property_local_event_holds_original_operation_without_permit_or_effect()
 {
    let x = AutomaticRoutineFixture::new_property().await;
    let neutral = x.neutral().await;
    let PropertyDispatch::Admitted(handoff) = x.property_dispatch().await.unwrap() else {
        panic!("actual original property admission");
    };
    x.assert_property_winner(&handoff, &neutral, false).await;
    let before = x.f.lifecycle.status();
    assert!(matches!(
        x.property_dispatch().await.unwrap(),
        PropertyDispatch::NotReady(_)
    ));
    assert_eq!(x.f.lifecycle.status(), before);
    // Current consent is retained for the next actual permit but is
    // neither a mutation authorization nor a terminal outcome.
    authority::set_key(&x.f.project, &x.owner.identity(), false).unwrap();
    assert!(
        handoff
            .verify_current_handoff_for_test(
                &x.f.host,
                x.f.listener.owner(),
                x.f.placement.projects(),
            )
            .await
            .is_err()
    );
    assert_eq!(x.f.lifecycle.status(), before);
    drop(handoff);
    assert_eq!(x.f.lifecycle.status().work.len(), 1);
    assert_eq!(x.marker_count(), 1);
    assert_eq!(x.run_count().await, 1);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        "admitted"
    );
    x.assert_no_property_effect().await;
}

#[tokio::test]
async fn actual_prepared_server_property_remote_winner_loss_and_no_local_fallback() {
    let winner = AutomaticRoutineFixture::new_property().await;
    let loser = AutomaticRoutineFixture::new_property().await;
    let bare = disposable_remote(&winner).await;
    winner
        .attach_remote(&bare, "HEAD:refs/heads/fixture-one")
        .await;
    loser
        .attach_remote(&bare, "HEAD:refs/heads/fixture-two")
        .await;
    let neutral = winner.neutral().await;
    let rival = loser.neutral().await;
    assert_eq!(
        neutral.admission_intent().run_key(),
        rival.admission_intent().run_key()
    );
    assert!(remote_refs(&winner, &bare).await.is_empty());
    let PropertyDispatch::Admitted(handoff) = winner.property_dispatch().await.unwrap() else {
        panic!("actual marked remote property winner");
    };
    winner
        .assert_property_winner(&handoff, &neutral, true)
        .await;
    let refs = remote_refs(&winner, &bare).await;
    assert_eq!(refs.lines().count(), 1);
    assert!(matches!(
        loser.property_dispatch().await.unwrap(),
        PropertyDispatch::RemoteRefused {
            refusal: PreparedRemoteRefusal::ResolvedLoss,
            never_started_cleared: true,
        }
    ));
    loser.assert_property_no_admission().await;
    assert_eq!(loser.event_state().await, ("completed".into(), None));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
            .fetch_one(&loser.pool)
            .await
            .unwrap(),
        "lost"
    );
    assert_eq!(loser.marker_count(), 0);
    assert!(!loser.f.lifecycle.has_pending_work());
    assert!(matches!(
        loser.property_dispatch().await.unwrap(),
        PropertyDispatch::NotReady(_)
    ));
    assert!(matches!(
        winner.property_dispatch().await.unwrap(),
        PropertyDispatch::NotReady(_)
    ));
    assert_eq!(remote_refs(&winner, &bare).await, refs);
    drop(handoff);
    assert_eq!(winner.f.lifecycle.status().work.len(), 1);
    assert_eq!(winner.marker_count(), 1);
    winner.assert_no_property_effect().await;
}

#[tokio::test]
async fn actual_prepared_server_property_remote_unknown_and_pre_cas_failure_never_retry() {
    for before_cas in [false, true] {
        let x = AutomaticRoutineFixture::new_property().await;
        let bare = disposable_remote(&x).await;
        x.attach_remote(&bare, "HEAD:refs/heads/fixture").await;
        if before_cas {
            sqlx::query("CREATE TRIGGER refuse_cas BEFORE UPDATE OF phase ON routine_automatic_admissions WHEN NEW.phase='intent' BEGIN SELECT RAISE(ABORT,'fixture lost permit'); END")
                .execute(&x.pool).await.unwrap();
        } else {
            svode_testkit::write_executable(
                &bare.join("hooks/pre-receive"),
                r#"#!/bin/sh
while read old new ref; do
  case "$ref" in refs/svode/routines/*) printf '%s\n' "$ref" >> "$0.attempts"; exit 1;; esac
done
"#,
            )
            .unwrap();
        }
        let result = x.property_dispatch().await;
        if before_cas {
            assert!(matches!(
                result,
                Err(CurrentAutomaticDispatchError::PropertyAdmission(_))
            ));
        } else {
            assert!(matches!(
                result,
                Ok(PropertyDispatch::RemoteRefused {
                    refusal: PreparedRemoteRefusal::Unresolved(_),
                    never_started_cleared: false,
                }) | Err(CurrentAutomaticDispatchError::PropertyAdmission(_))
            ));
        }
        let pending = pending_remote_claims(&x.pool).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].may_have_submitted, !before_cas);
        assert_eq!(x.marker_count(), 1);
        assert_eq!(x.f.lifecycle.status().work.len(), 1);
        x.assert_property_no_admission().await;
        x.assert_original_coordination().await;
        assert!(remote_refs(&x, &bare).await.is_empty());
        if before_cas {
            sqlx::query("DROP TRIGGER refuse_cas")
                .execute(&x.pool)
                .await
                .unwrap();
        }
        assert!(matches!(
            x.property_dispatch().await.unwrap(),
            PropertyDispatch::NotReady(CurrentRoutineDispatch::Fenced(
                CurrentRoutineFence::PendingAutomaticIntent
            ))
        ));
        if !before_cas {
            assert_eq!(
                fs::read_to_string(bare.join("hooks/pre-receive.attempts"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }
        assert_eq!(x.f.lifecycle.status().work.len(), 1);
        assert_eq!(x.marker_count(), 1);
        assert!(remote_refs(&x, &bare).await.is_empty());
        x.assert_no_property_effect().await;
    }
}

#[tokio::test]
async fn actual_prepared_server_property_changed_event_after_marker_is_definite_stale_no_effect() {
    let x = AutomaticRoutineFixture::new_property().await;
    let mut writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let interruption = async {
        x.await_marker().await;
        sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.sourceKind','changed')")
            .execute(&mut *writer).await.unwrap();
        writer.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(x.property_dispatch(), interruption);
    assert!(matches!(
        result.unwrap(),
        PropertyDispatch::LocalRefused {
            refusal: CurrentLocalAutomaticRefusal::Ordinary(AutomaticAdmitResult::Stale),
            never_started_cleared: true,
        }
    ));
    x.assert_property_no_admission().await;
    assert_eq!(x.event_state().await, ("pending".into(), None));
    assert!(!x.f.lifecycle.has_pending_work());
    assert_eq!(x.marker_count(), 0);
}

#[tokio::test]
async fn actual_prepared_server_property_pre_row_consent_loss_refuses_original_and_changed_key() {
    let x = AutomaticRoutineFixture::new_property().await;
    authority::set_key(&x.f.project, &x.owner.identity(), false).unwrap();
    assert!(matches!(
        x.property_dispatch().await.unwrap(),
        PropertyDispatch::NotReady(_)
    ));
    assert!(!x.f.lifecycle.has_pending_work());
    authority::set_key(&x.f.project, &x.owner.identity(), true).unwrap();
    let writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let interruption = async {
        x.await_marker().await;
        authority::set_key(&x.f.project, &x.owner.identity(), false).unwrap();
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(x.property_dispatch(), interruption);
    assert!(matches!(
        result,
        Err(CurrentAutomaticDispatchError::PropertyAdmission(_))
    ));
    let retained = x.f.lifecycle.status();
    assert_eq!(retained.work.len(), 1);
    assert_eq!(x.marker_count(), 1);
    x.assert_original_coordination().await;
    x.assert_property_no_admission().await;
    authority::set_key(&x.f.project, &x.owner.identity(), true).unwrap();
    assert!(matches!(
        x.property_dispatch().await,
        Err(CurrentAutomaticDispatchError::Work(
            RuntimeError::OperationOutcomeUnknown
        ))
    ));
    // Same durable automatic run key, but the selected full payload is
    // now a conflicting operation identity, never a second Work.
    sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.sourceKind','changed')")
        .execute(&x.pool).await.unwrap();
    assert!(matches!(
        x.property_dispatch().await,
        Err(CurrentAutomaticDispatchError::Work(
            RuntimeError::OperationKeyMismatch
        ))
    ));
    assert_eq!(x.f.lifecycle.status(), retained);
    assert_eq!(x.marker_count(), 1);
    x.assert_property_no_admission().await;
}

#[tokio::test]
async fn actual_prepared_server_property_changed_source_repository_and_access_generation_refuse() {
    for changed in ["source", "repository", "generation"] {
        let x = AutomaticRoutineFixture::new_property().await;
        let bare = disposable_remote(&x).await;
        let writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let interruption = async {
            x.await_marker().await;
            let cli = x.f.placement.git_runtime().require_cli().unwrap();
            match changed {
                "source" => {
                    fs::remove_file(&x.f.alias).unwrap();
                    std::os::unix::fs::symlink(&x.f.replacement, &x.f.alias).unwrap();
                }
                "repository" => {
                    assert_eq!(
                        cli.exec_redacted(
                            &x.f.project,
                            &["remote", "add", "origin", bare.to_str().unwrap()]
                        )
                        .await
                        .unwrap()
                        .exit_code,
                        0
                    );
                }
                "generation" => {
                    x.f.placement
                        .actor_access()
                        .invalidate(&cli, &x.f.project)
                        .await
                        .unwrap();
                    let replacement =
                        x.f.placement
                            .actor_access()
                            .snapshot(&cli, &x.f.project, &x.f.config.join(ACCESS_STORE_FILE))
                            .await
                            .unwrap();
                    assert_eq!(replacement.status, RepositoryAccessStatus::Local);
                }
                _ => unreachable!(),
            }
            writer.rollback().await.unwrap();
        };
        let (result, ()) = tokio::join!(x.property_dispatch(), interruption);
        assert!(
            matches!(
                result,
                Err(CurrentAutomaticDispatchError::PropertyAdmission(_))
            ),
            "{changed}"
        );
        x.assert_original_coordination().await;
        x.assert_property_no_admission().await;
        assert_eq!(x.marker_count(), 1);
        assert_eq!(x.f.lifecycle.status().work.len(), 1);
        assert!(pending_remote_claims(&x.pool).await.unwrap().is_empty());
        assert!(remote_refs(&x, &bare).await.is_empty());
        assert!(!x.f.placement.projects().owns_project(&x.f.replacement));
        assert!(!database_path(&x.f.replacement).exists());
    }
}

#[tokio::test]
async fn actual_prepared_server_property_replaced_database_after_marker_retains_original_fence() {
    let x = AutomaticRoutineFixture::new_property().await;
    let database = database_path(&x.f.project);
    let original = database.with_extension("original-fixture");
    let writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let interruption = async {
        x.await_marker().await;
        fs::rename(&database, &original).unwrap();
        fs::write(&database, b"replacement fixture").unwrap();
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(x.property_dispatch(), interruption);
    assert!(matches!(
        result,
        Err(CurrentAutomaticDispatchError::PropertyAdmission(_))
    ));
    assert_eq!(fs::read(&database).unwrap(), b"replacement fixture");
    fs::remove_file(&database).unwrap();
    fs::rename(&original, &database).unwrap();
    x.assert_property_no_admission().await;
    x.assert_original_coordination().await;
    assert_eq!(x.marker_count(), 1);
    assert_eq!(x.f.lifecycle.status().work.len(), 1);
}

#[tokio::test]
async fn actual_prepared_server_property_rejects_schedule_agent_and_wrong_event_without_work() {
    for event in [false, true] {
        let x = AutomaticRoutineFixture::new(event).await;
        assert!(matches!(
            x.property_dispatch().await.unwrap(),
            PropertyDispatch::NotReady(CurrentRoutineDispatch::Blocked {
                code: RoutineDispatchBlockedCode::UnsupportedAction,
                ..
            })
        ));
        assert_eq!(x.run_count().await, 0);
        assert!(!x.f.lifecycle.has_pending_work());
        assert_eq!(x.marker_count(), 0);
        assert!(!x.program.with_extension("started").exists());
    }
    let x = AutomaticRoutineFixture::new_property().await;
    assert!(matches!(
        x.f.placement
            .prepare_current_automatic_property_dispatch(
                &x.f.host.local_project_address("unopened".into()),
                &x.owner.descriptor,
                Request::Event {
                    queue_key: "invented"
                },
            )
            .await
            .unwrap(),
        PropertyDispatch::NotReady(_)
    ));
    assert!(matches!(
        x.dispatch().await.unwrap(),
        Dispatch::NotReady(CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::UnsupportedAction,
            ..
        })
    ));
    x.assert_property_no_admission().await;
    x.assert_original_coordination().await;
    assert!(!x.f.lifecycle.has_pending_work());
    assert_eq!(x.marker_count(), 0);
}

#[tokio::test]
async fn actual_prepared_server_property_local_repository_witness_survives_handoff_and_refuses_change()
 {
    let x = AutomaticRoutineFixture::new_property().await;
    let neutral = x.neutral().await;
    let PropertyDispatch::Admitted(handoff) = x.property_dispatch().await.unwrap() else {
        panic!("actual local property handoff");
    };
    x.assert_property_winner(&handoff, &neutral, false).await;
    let before = x.f.lifecycle.status();
    let bare = disposable_remote(&x).await;
    let cli = x.f.placement.git_runtime().require_cli().unwrap();
    assert_eq!(
        cli.exec_redacted(
            &x.f.project,
            &["remote", "add", "origin", bare.to_str().unwrap()]
        )
        .await
        .unwrap()
        .exit_code,
        0
    );
    // No access publication was made by this external Git edit; the
    // original physical Local witness must still refuse it at next use.
    assert!(
        handoff
            .verify_current_handoff_for_test(
                &x.f.host,
                x.f.listener.owner(),
                x.f.placement.projects(),
            )
            .await
            .is_err()
    );
    assert_eq!(x.f.lifecycle.status(), before);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        "admitted"
    );
    assert!(remote_refs(&x, &bare).await.is_empty());
    assert_eq!(x.marker_count(), 1);
    x.assert_no_property_effect().await;
    drop(handoff);
    assert_eq!(x.f.lifecycle.status().work.len(), 1);
}
