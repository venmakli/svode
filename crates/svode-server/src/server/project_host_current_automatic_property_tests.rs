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

// Actual elected placement consumes the exact opaque handoff; fixtures below
// exercise the real Git, Page, index, journal, discovery and Work owners.
impl AutomaticRoutineFixture {
    async fn property_git(&self, args: &[&str]) -> String {
        let cli = self.f.placement.git_runtime().require_cli().unwrap();
        let result = cli.exec_redacted(&self.f.project, args).await.unwrap();
        assert_eq!(result.exit_code, 0, "{args:?}: {}", result.stderr);
        result.stdout.trim().to_owned()
    }

    async fn prepare_property_versioning(&self) -> String {
        self.property_git(&["add", "-A"]).await;
        self.property_git(&["commit", "-m", "Fixture baseline"])
            .await;
        // Never put the fixture's operational DB/local policy into Git.
        assert!(
            self.property_git(&[
                "ls-files",
                ".svode/routines.db",
                ".svode/index.db",
                ".svode/local.json"
            ])
            .await
            .is_empty()
        );
        svode_core::git::policy::write_user_policy(
            &self.f.project,
            &svode_core::git::policy::GitUserPolicy {
                auto_commit_content: true,
                ..Default::default()
            },
        )
        .unwrap();
        self.property_git(&["rev-parse", "HEAD"]).await
    }

    async fn actual_property_handoff(&self) -> Box<AdmittedPreparedPropertyExecution<'_>> {
        let PropertyDispatch::Admitted(handoff) = self.property_dispatch().await.unwrap() else {
            panic!("original marked property admission");
        };
        handoff
    }

    async fn assert_actual_property_terminal(
        &self,
        id: &str,
        status: svode_core::routines::model::RoutineRunTerminalStatus,
        cleared: bool,
    ) {
        let row = read_run_by_id(&self.pool, id).await.unwrap().unwrap();
        assert_eq!(row.terminal_status, Some(status));
        assert!(row.terminal_observed_at.is_some());
        assert!(row.execution_scope.is_none());
        assert!(row.first_prompt_at.is_none());
        assert!(row.agent_session_id.is_empty());
        assert!(row.source_session_id.is_none());
        assert!(
            row.admission
                .as_ref()
                .unwrap()
                .property_owner_boot_witness
                .is_some()
        );
        assert_eq!(self.marker_count(), usize::from(!cleared));
        assert_eq!(self.f.lifecycle.status().work.len(), usize::from(!cleared));
        assert_eq!(self.run_count().await, 1);
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
                .fetch_one(&self.pool)
                .await
                .unwrap(),
            "action_permitted"
        );
        assert!(!self.program.with_extension("started").exists());
        assert!(!self.program.with_extension("prompted").exists());
    }

    async fn await_property_git_close(&self, original: &str, changed: bool) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let head = self.property_git(&["rev-parse", "HEAD"]).await;
                if !svode_core::git::versions::turns::holds(&self.f.project)
                    && ((head != original) == changed)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if changed {
            assert_eq!(self.property_git(&["rev-parse", "HEAD^"]).await, original);
            assert_eq!(
                self.property_git(&["show", "--pretty=format:", "--name-only", "HEAD"])
                    .await,
                "tasks/item.md"
            );
            assert_eq!(
                self.property_git(&["log", "-1", "--format=%an <%ae>"])
                    .await,
                "Fixture <fixture@example.test>"
            );
        }
    }

    async fn assert_actual_property_readback(&self) {
        let page = svode_core::page::store::read(self.f.project.to_str().unwrap(), "tasks/item.md")
            .unwrap();
        assert_eq!(
            page.meta
                .extra
                .get("reviewed")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
        let mut tx = self.pool.begin().await.unwrap();
        let indexed = svode_core::routines::observation::read_snapshot(&mut tx, "tasks/item.md")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(indexed.fields.get("reviewed"), Some(&json!(true)));
        tx.commit().await.unwrap();
        // FieldChanged -> update same field. The actual managed origin
        // must suppress its own recursion, not just rely on trigger type.
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_event_queue")
                .fetch_one(&self.pool)
                .await
                .unwrap(),
            1
        );
    }

    async fn assert_retained_property_uncertainty(&self, id: &str, work: u64, phase: &str) {
        let row = read_run_by_id(&self.pool, id).await.unwrap().unwrap();
        assert!(row.terminal_status.is_none());
        assert!(row.first_prompt_at.is_none());
        assert!(row.execution_scope.is_none());
        assert_eq!(self.event_state().await, ("active".into(), Some(id.into())));
        assert_eq!(self.marker_count(), 1);
        let status = self.f.lifecycle.status();
        assert_eq!(status.work.len(), 1);
        assert_eq!(status.work[0].id, work);
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
                .fetch_one(&self.pool)
                .await
                .unwrap(),
            phase
        );
        assert!(matches!(
            self.property_dispatch().await,
            Ok(PropertyDispatch::NotReady(_)) | Err(_)
        ));
        assert_eq!(self.run_count().await, 1);
        assert_eq!(self.marker_count(), 1);
        assert_eq!(self.f.lifecycle.status(), status);
    }
}

#[tokio::test]
async fn actual_property_effect_local_readback_recursion_git_and_exact_signal() {
    use svode_core::routines::model::RoutineRunTerminalStatus::Done;
    use svode_core::{
        git::version_context::AuthorSource,
        runtime::identity::{ParticipantProfile, ProfileSnapshot},
    };
    use svode_runtime::signals::SignalScope;

    let x = AutomaticRoutineFixture::new_property_field_change().await;
    let head = x.prepare_property_versioning().await;
    let handoff = x.actual_property_handoff().await;
    let id = handoff.record().routine_run_id.clone();
    let payload = svode_core::routines::model::RoutineInvalidationPayload::from_owner(&x.owner);
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let placement = &x.f.placement;
    let (sub, _) = placement
        .signals()
        .connect(placement.executor(), "property-effect", {
            let received = received.clone();
            move |signal| {
                if let Signal::Routine { payload, .. } = signal {
                    received.lock().unwrap().push(payload.clone());
                }
            }
        });
    placement
        .signals()
        .subscriber("property-effect", sub)
        .unwrap()
        .set_signal_interest(
            SignalScope::Space {
                project: payload.project_path.clone(),
                space: payload.space_path.clone(),
            },
            true,
        )
        .unwrap();
    let caller = placement
        .git_runtime()
        .version_work(AuthorSource::Participant(ProfileSnapshot {
            participant_id: placement.identity().identity().owner().participant_id,
            profile: Some(ParticipantProfile {
                name: "Remote caller".into(),
                email: "remote@example.test".into(),
            }),
            revision: placement.identity().identity().owner().device_id,
        }));
    // Automatic local owner's version may not borrow a remote request's
    // ambient version context, even if it belongs to the same participant.
    assert_eq!(
        caller
            .scope(placement.execute_current_property_dispatch(handoff))
            .await
            .unwrap(),
        Done
    );
    x.assert_actual_property_terminal(&id, Done, true).await;
    assert_eq!(
        x.event_state().await,
        ("completed".into(), Some(id.clone()))
    );
    x.assert_actual_property_readback().await;
    assert_eq!(received.lock().unwrap().as_slice(), &[payload]);
    x.await_property_git_close(&head, true).await;
    let committed = x.property_git(&["rev-parse", "HEAD"]).await;
    assert!(matches!(
        x.property_dispatch().await,
        Ok(PropertyDispatch::NotReady(_)) | Err(_)
    ));
    let (history_client, history_server) = current_routine_r2(
        &x.f.config,
        &x.f.listener,
        &x.f.host,
        &x.f.placement,
        &x.f.lifecycle,
    )
    .await;
    let history: svode_core::routines::model::RoutineHistoryPage = serde_json::from_value(
        history_client
            .call(
                RequestAddress::Space {
                    project: x.f.host.local_project_address("unopened".into()),
                    space_id: None,
                },
                svode_runtime::routine_execution::Operation::ReadHistory.name(),
                object(json!({
                    "spaceId": "root", "ownerKind": "collection_directory",
                    "ownerPath": "tasks", "routineId": x.routine_id, "limit": 10,
                })),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let entry = &history.entries[0];
    assert_eq!(entry.routine_run_id, id);
    assert_eq!(
        entry.action,
        Some(svode_core::routines::model::RoutineActionType::UpdateProperties)
    );
    assert_eq!(entry.outcome, Some(Done));
    assert!(entry.session.is_none());
    assert!(matches!(&entry.trigger,
        Some(RoutineExecutionTrigger::Event { entry_path, .. }) if entry_path == "tasks/item.md"
    ));
    drop(history_client);
    history_server.await.unwrap();
    assert_eq!(x.run_count().await, 1);
    assert_eq!(x.property_git(&["rev-parse", "HEAD"]).await, committed);
}

#[tokio::test]
async fn actual_property_effect_remote_winner_uses_original_claim_no_second_cas() {
    use svode_core::routines::model::RoutineRunTerminalStatus::Done;
    let x = AutomaticRoutineFixture::new_property_field_change().await;
    let bare = disposable_remote(&x).await;
    x.attach_remote(&bare, "HEAD:refs/heads/property").await;
    let head = x.prepare_property_versioning().await;
    let handoff = x.actual_property_handoff().await;
    let id = handoff.record().routine_run_id.clone();
    let refs = remote_refs(&x, &bare).await;
    assert!(!refs.is_empty());
    assert_eq!(
        x.f.placement
            .execute_current_property_dispatch(handoff)
            .await
            .unwrap(),
        Done
    );
    x.assert_actual_property_terminal(&id, Done, true).await;
    assert_eq!(x.event_state().await, ("completed".into(), Some(id)));
    x.assert_actual_property_readback().await;
    x.await_property_git_close(&head, true).await;
    assert_eq!(remote_refs(&x, &bare).await, refs);
    assert!(matches!(
        x.property_dispatch().await,
        Ok(PropertyDispatch::NotReady(_)) | Err(_)
    ));
    assert_eq!(remote_refs(&x, &bare).await, refs);
    assert_eq!(x.run_count().await, 1);
}

#[tokio::test]
async fn actual_property_effect_refuses_changed_handoff_before_git_or_page() {
    for change in ["consent", "access", "event", "collection", "actor"] {
        let x = AutomaticRoutineFixture::new_property_field_change().await;
        let head = x.prepare_property_versioning().await;
        let handoff = x.actual_property_handoff().await;
        let id = handoff.record().routine_run_id.clone();
        let work = handoff.work_id();
        match change {
            "consent" => {
                authority::set_key(&x.f.project, &x.owner.identity(), false).unwrap();
            }
            "access" => {
                let remote = disposable_remote(&x).await;
                x.property_git(&["remote", "add", "origin", remote.to_str().unwrap()])
                    .await;
            }
            "event" => {
                sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.newItem.title','Changed event')").execute(&x.pool).await.unwrap();
            }
            "collection" => {
                let tasks = x.f.project.join("tasks");
                let moved = x.f.project.join("old-tasks");
                fs::rename(&tasks, &moved).unwrap();
                fs::create_dir_all(tasks.join(".routines")).unwrap();
                for path in ["schema.yaml", "item.md", ".routines/review.md"] {
                    fs::copy(moved.join(path), tasks.join(path)).unwrap();
                }
            }
            "actor" => {
                sqlx::query("UPDATE routine_runs SET admission_json=json_set(admission_json,'$.initiator.participantId',?)").bind(x.f.host.identity().machine.id.to_string()).execute(&x.pool).await.unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            x.f.placement
                .execute_current_property_dispatch(handoff)
                .await
                .is_err(),
            "{change}"
        );
        x.assert_no_property_effect().await;
        assert!(
            !svode_core::git::versions::turns::holds(&x.f.project),
            "{change}"
        );
        assert_eq!(
            x.property_git(&["rev-parse", "HEAD"]).await,
            head,
            "{change}"
        );
        x.assert_retained_property_uncertainty(&id, work, "admitted")
            .await;
    }
}

#[tokio::test]
async fn actual_property_effect_known_git_refusal_settles_without_second_turn() {
    use svode_core::routines::model::RoutineRunTerminalStatus::Failed;
    use svode_core::{
        git::version_context::AuthorSource,
        runtime::identity::{ParticipantProfile, ProfileSnapshot},
    };
    let x = AutomaticRoutineFixture::new_property_field_change().await;
    let head = x.prepare_property_versioning().await;
    let handoff = x.actual_property_handoff().await;
    let id = handoff.record().routine_run_id.clone();
    let git = x.f.placement.git_service();
    let caller =
        x.f.placement
            .git_runtime()
            .version_work(AuthorSource::Participant(ProfileSnapshot {
                participant_id: x.f.host.identity().owner().participant_id,
                profile: Some(ParticipantProfile {
                    name: "Held author".into(),
                    email: "held@example.test".into(),
                }),
                revision: x.f.host.identity().owner().device_id,
            }));
    let (other, held) = caller.scope(git.routine_began(&x.f.project)).await.unwrap();
    assert_eq!(
        x.f.placement
            .execute_current_property_dispatch(handoff)
            .await
            .unwrap(),
        Failed
    );
    x.assert_actual_property_terminal(&id, Failed, true).await;
    assert_eq!(x.event_state().await, ("failed".into(), Some(id)));
    x.assert_no_property_effect().await;
    assert!(svode_core::git::versions::turns::work_for_turn(&other).is_some());
    drop((held, caller));
    git.end_turn_later_holding(other, None);
    x.await_property_git_close(&head, false).await;
}

#[tokio::test]
async fn actual_property_effect_unknown_settlement_retains_fence_but_ends_ordinary_git() {
    let x = AutomaticRoutineFixture::new_property_field_change().await;
    let head = x.prepare_property_versioning().await;
    let handoff = x.actual_property_handoff().await;
    let id = handoff.record().routine_run_id.clone();
    let work = handoff.work_id();
    sqlx::query("CREATE TRIGGER refuse_property_terminal BEFORE UPDATE OF terminal_status ON routine_runs WHEN NEW.terminal_status IS NOT NULL BEGIN SELECT RAISE(ABORT,'fixture terminal unavailable'); END").execute(&x.pool).await.unwrap();
    assert!(
        x.f.placement
            .execute_current_property_dispatch(handoff)
            .await
            .is_err()
    );
    x.assert_actual_property_readback().await;
    x.await_property_git_close(&head, true).await;
    x.assert_retained_property_uncertainty(&id, work, "action_permitted")
        .await;
}

#[tokio::test]
async fn actual_property_effect_rechecks_after_real_page_publication_wait() {
    use std::{
        fs::OpenOptions,
        future::{Future, poll_fn},
        sync::mpsc,
        task::Poll,
    };
    for change in ["consent", "event"] {
        let x = AutomaticRoutineFixture::new_property_field_change().await;
        let head = x.prepare_property_versioning().await;
        let handoff = x.actual_property_handoff().await;
        let id = handoff.record().routine_run_id.clone();
        let work = handoff.work_id();
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let placement = x.f.placement.clone();
        let watcher = std::thread::spawn(move || {
            placement
                .write_nonces()
                .with_source_publication(|| {
                    held_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(20)).unwrap();
                    Ok(())
                })
                .unwrap();
        });
        held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let execute = x.f.placement.execute_current_property_dispatch(handoff);
        tokio::pin!(execute);
        // Actual Page source lock is held *after* its original authorization.
        // Drive the real accepting future while the existing nonce guard is
        // held; a change occurs beyond the pre-authorization recheck.
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                poll_fn(|cx| {
                    assert!(execute.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                let locked = OpenOptions::new()
                    .write(true)
                    .open(
                        x.f.project
                            .join(svode_core::git::write_guard::WRITE_LOCK_FILE),
                    )
                    .ok()
                    .is_some_and(|file| {
                        matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
                    });
                if svode_core::git::versions::turns::holds(&x.f.project) && locked {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
                .fetch_one(&x.pool)
                .await
                .unwrap(),
            "action_permitted"
        );
        if change == "consent" {
            authority::set_key(&x.f.project, &x.owner.identity(), false).unwrap();
        } else {
            sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.newItem.title','Changed while waiting')").execute(&x.pool).await.unwrap();
        }
        release_tx.send(()).unwrap();
        watcher.join().unwrap();
        assert!(execute.await.is_err(), "{change}");
        x.assert_no_property_effect().await;
        x.await_property_git_close(&head, false).await;
        x.assert_retained_property_uncertainty(&id, work, "action_permitted")
            .await;
    }
}

#[tokio::test]
async fn prepared_scheduler_consumes_current_property_event_once() {
    let x = AutomaticRoutineFixture::new_property().await;
    let access = ProjectAccess::new(x.f.placement.clone(), x.f.listener.owner().clone());
    scheduler_home_hold(&x.home, false).await;
    x.f.placement.tick_current_automation(&access).await;
    x.assert_no_property_effect().await;
    x.assert_original_coordination().await;
    assert_eq!(x.run_count().await, 0);

    scheduler_home_hold(&x.home, true).await;
    x.f.placement.tick_current_automation(&access).await;
    assert_eq!(x.run_count().await, 1);
    assert!(
        fs::read_to_string(x.f.project.join("tasks/item.md"))
            .unwrap()
            .contains("reviewed: true")
    );
    let row = svode_core::routines::operational::latest_run_record(&x.pool, "tasks", &x.routine_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.terminal_status,
        Some(svode_core::routines::model::RoutineRunTerminalStatus::Done)
    );
    assert_eq!(x.event_state().await.0, "completed");
    scheduler_home_hold(&x.home, false).await;
    x.f.placement.tick_current_automation(&access).await;
    scheduler_home_hold(&x.home, true).await;
    x.f.placement.tick_current_automation(&access).await;
    assert_eq!(x.run_count().await, 1);
    assert!(!x.program.with_extension("started").exists());
}
