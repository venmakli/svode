use super::*;
use sqlx::SqlitePool;
use svode_core::{
    git::access::{ACCESS_STORE_FILE, RepositoryAccessStatus},
    routines::{
        authority,
        automatic_admission::{AutomaticAdmitResult, pending_remote_claims},
        model::{
            CollectionEvent, CollectionEventOrigin, MissedRuns, ResolvedRoutineOwner,
            RoutineExecutionAgent, RoutineExecutionTrigger, RoutineRunInitiator, RoutineSkipReason,
            RoutineTimeBasis,
        },
        observation::{CollectionEventPayload, IndexedItemSnapshot, queue_collection_events},
        operational::{
            QueuedRoutineEvent, RoutineScheduleState, latest_confirmed_skip, next_pending_event,
            read_run_by_id, replace_catalog_snapshot, schedule_state, write_schedule_state,
        },
    },
};
use svode_runtime::{
    project_runtime::{
        CurrentAutomaticDispatchError, CurrentAutomaticRoutineRequest as Request,
        CurrentLocalAutomaticRefusal, PreparedCurrentAutomaticAcpDispatch as Dispatch,
        PreparedCurrentAutomaticDispatch as Intent, PreparedCurrentAutomaticIntent,
        PreparedCurrentRoutineExecution,
    },
    routine_execution::boot_witness::PreparedRemoteRefusal,
};

struct AutomaticRoutineFixture {
    home: ChannelClient,
    _home_task: tokio::task::JoinHandle<()>,
    f: RecoveryClaimFixture,
    program: PathBuf,
    definition: RoutineDefinition,
    owner: ResolvedRoutineOwner,
    routine_id: String,
    fingerprint: String,
    pool: SqlitePool,
    input: AutomaticInput,
}

enum AutomaticInput {
    Schedule(RoutineScheduleState),
    Event(QueuedRoutineEvent),
}

impl AutomaticRoutineFixture {
    async fn new(event: bool) -> Self {
        Self::new_action(event, false, false).await
    }

    async fn new_property() -> Self {
        Self::new_action(true, true, false).await
    }

    async fn new_property_field_change() -> Self {
        Self::new_action(true, true, true).await
    }

    async fn new_action(event: bool, property: bool, field_change: bool) -> Self {
        let f = RecoveryClaimFixture::new_with_anchor(true).await;
        let (home, home_task) = super::super::local_active_context::connect_interface(&f).await;
        home.call(
            RequestAddress::Host,
            svode_runtime::lifecycle::local_automation::SET_LOCAL_AUTOMATION_HOLD,
            object(json!({"enabled": true})),
        )
        .await
        .unwrap();
        let (mut definition, program, _) = seed_current_fixture(&f).await;
        definition.enabled = Some(true);
        let (kind, owner_path) = if event {
            let tasks = f.project.join("tasks");
            fs::create_dir_all(tasks.join(".routines")).unwrap();
            fs::write(
                tasks.join("schema.yaml"),
                "columns:\n  - { name: reviewed, type: boolean }\nviews: []\n",
            )
            .unwrap();
            fs::write(
                tasks.join("item.md"),
                "---\ntitle: Item\nreviewed: false\n---\n",
            )
            .unwrap();
            definition.trigger = if field_change {
                RoutineTrigger::Event {
                    event: CollectionEvent::FieldChanged,
                    match_: Some(svode_core::routines::model::EventMatch {
                        field: "reviewed".into(),
                        from: None,
                        to: None,
                    }),
                }
            } else {
                RoutineTrigger::Event {
                    event: CollectionEvent::ItemCreated,
                    match_: None,
                }
            };
            (RoutineOwnerInputKind::CollectionDirectory, "tasks")
        } else {
            definition.trigger = RoutineTrigger::Schedule {
                cron: "0 0 * * *".into(),
                time_basis: RoutineTimeBasis::Fixed {
                    timezone: "UTC".into(),
                },
                missed_runs: MissedRuns::RunOnce,
            };
            (RoutineOwnerInputKind::RegisteredSpace, ".")
        };
        if property {
            assert!(event);
            definition.action = RoutineAction::UpdateProperties {
                target: svode_core::routines::model::RoutineActionTarget::TriggerItem,
                set: [("reviewed".into(), json!(true))].into(),
            };
            definition.body.clear();
        }
        fs::write(
            f.project.join(owner_path).join(".routines/review.md"),
            parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
        )
        .unwrap();
        open_clean_current_fixture(&f).await;
        let owner =
            service::resolve_owner(&f.project, &f.project, "root", owner_path, kind).unwrap();
        let catalog = service::discover_owner(&owner).await.unwrap();
        let routine_id = catalog.routines[0].routine_id.clone().unwrap();
        let fingerprint = catalog.routines[0].execution_fingerprint.clone();
        assert!(catalog.routines[0].diagnostics.is_empty());
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&owner.index_key, &f.project)
            .await
            .unwrap();
        authority::set_key(&f.project, &owner.identity(), true).unwrap();
        let input = if event {
            replace_catalog_snapshot(&pool, &catalog).await.unwrap();
            let observed = IndexedItemSnapshot {
                repository_path: f.project.to_string_lossy().into_owned(),
                collection_path: "tasks".into(),
                item_path: "tasks/item.md".into(),
                title: "Item".into(),
                fields: [("reviewed".into(), json!(false))].into(),
                created: "2026-12-08T08:00:00Z".into(),
                updated: "2026-12-08T08:00:00Z".into(),
            };
            let mut tx = pool.begin().await.unwrap();
            let prior = field_change.then(|| {
                let mut prior = observed.clone();
                prior.fields.insert("reviewed".into(), json!(true));
                prior
            });
            if field_change {
                svode_core::routines::observation::write_snapshot(
                    &mut tx,
                    &observed.item_path,
                    Some(&observed),
                )
                .await
                .unwrap();
            }
            assert_eq!(
                queue_collection_events(
                    &mut tx,
                    &f.project,
                    prior.as_ref(),
                    Some(&observed),
                    true,
                    &CollectionEventOrigin::watcher(),
                )
                .await
                .unwrap(),
                1
            );
            tx.commit().await.unwrap();
            AutomaticInput::Event(
                next_pending_event(&pool, owner_path)
                    .await
                    .unwrap()
                    .unwrap(),
            )
        } else {
            let expected = RoutineScheduleState {
                definition_fingerprint: fingerprint.clone(),
                checkpoint_at: "2025-01-01T23:59:00Z".into(),
                next_run_at: "2025-01-02T00:00:00Z".into(),
            };
            write_schedule_state(
                &pool,
                owner_path,
                &routine_id,
                &fingerprint,
                &expected.checkpoint_at,
                &expected.next_run_at,
            )
            .await
            .unwrap();
            AutomaticInput::Schedule(expected)
        };
        Self {
            home,
            _home_task: home_task,
            f,
            program,
            definition,
            owner,
            routine_id,
            fingerprint,
            pool,
            input,
        }
    }

    fn request(&self) -> Request<'_> {
        match &self.input {
            AutomaticInput::Schedule(_) => Request::Scheduled {
                routine_id: &self.routine_id,
            },
            AutomaticInput::Event(event) => Request::Event {
                queue_key: &event.queue_key,
            },
        }
    }

    async fn dispatch(&self) -> Result<Dispatch<'_>, CurrentAutomaticDispatchError> {
        self.f
            .placement
            .prepare_current_automatic_acp_dispatch(
                &self.f.host.local_project_address("unopened".into()),
                &self.owner.descriptor,
                self.request(),
            )
            .await
    }

    async fn neutral(&self) -> Box<PreparedCurrentAutomaticIntent> {
        let Intent::Intent(intent) =
            automatic_intent(&self.f, &self.owner.descriptor, self.request())
                .await
                .unwrap()
        else {
            panic!("actual current neutral intent");
        };
        intent
    }

    async fn attach_remote(&self, bare: &Path, branch: &str) {
        let cli = self.f.placement.git_runtime().require_cli().unwrap();
        let routine = self.owner.owner_root.join(".routines/review.md");
        for args in [
            vec!["remote", "add", "origin", bare.to_str().unwrap()],
            vec!["add", routine.to_str().unwrap()],
            vec!["commit", "-m", "Fixture routine"],
            vec!["push", "origin", branch],
        ] {
            let result = cli.exec_redacted(&self.f.project, &args).await.unwrap();
            assert_eq!(result.exit_code, 0, "{args:?}: {}", result.stderr);
        }
        let snapshot = self
            .f
            .placement
            .actor_access()
            .record_writable_evidence(
                &cli,
                &self.f.project,
                &self.f.config.join(ACCESS_STORE_FILE),
            )
            .await
            .unwrap();
        assert_eq!(snapshot.status, RepositoryAccessStatus::Writable);
    }

    async fn assert_winner(
        &self,
        handoff: &PreparedCurrentRoutineExecution<'_>,
        neutral: &PreparedCurrentAutomaticIntent,
        remote: bool,
    ) {
        let admitted = handoff.record();
        assert_eq!(admitted.operation_key, None);
        assert_eq!(admitted.routine_id, self.routine_id);
        assert_eq!(admitted.definition_fingerprint, self.fingerprint);
        // The observation is not authority: the actual dispatch generated
        // its own original ids, while preserving the exact nominal key.
        assert_ne!(
            admitted.routine_run_id,
            neutral.admission_intent().run().unwrap().routine_run_id
        );
        assert_eq!(handoff.definition(), &self.definition);
        assert_eq!(handoff.owner().descriptor, self.owner.descriptor);
        assert_eq!(handoff.owner().owner_root, self.owner.owner_root);
        assert_eq!(handoff.owner().space_path, self.owner.space_path);
        assert_eq!(handoff.repository(), self.f.project);
        assert_eq!(handoff.access_snapshot(), &neutral.ready().access);
        assert!(handoff.prompt().contains(&self.definition.body));
        let metadata = admitted.admission.as_ref().unwrap();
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
        assert!(
            matches!(&metadata.executor, RoutineExecutionAgent::Agent { actor_id, agent: Some(agent) }
            if actor_id == &format!("agent:{CURRENT_ACTOR_ID}") && agent == &handoff.session().agent)
        );
        assert!(metadata.boot_witness.is_some());
        assert!(metadata.execution_scope_id.is_some());
        assert_eq!(handoff.session().session_id, "current-fixture-session");
        assert_current_scoped_origin(&self.f, &handoff.session());

        let row = read_run_by_id(&self.pool, &admitted.routine_run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.admission, admitted.admission);
        assert!(row.execution_scope.is_some());
        assert!(row.first_prompt_at.is_none());
        assert!(row.terminal_status.is_none());
        assert!(row.scope_cessation_at.is_none());
        assert_eq!(self.run_count().await, 1);
        assert_eq!(
            sqlx::query_as::<_, (String, String, Option<String>)>(
                "SELECT phase, run_key, routine_run_id FROM routine_automatic_admissions"
            )
            .fetch_one(&self.pool)
            .await
            .unwrap(),
            (
                "action_permitted".into(),
                neutral.admission_intent().run_key().into(),
                Some(row.routine_run_id.clone())
            )
        );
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
            let (leased_at, seconds) = sqlx::query_as::<_, (String, i64)>(
                "SELECT leased_at, strftime('%s',expires_at)-strftime('%s',leased_at) FROM routine_automatic_leases",
            ).fetch_one(&self.pool).await.unwrap();
            assert_eq!(leased_at, row.created_at);
            assert_eq!(seconds, 300);
        }
        assert!(pending_remote_claims(&self.pool).await.unwrap().is_empty());
        if let AutomaticInput::Schedule(ref before) = self.input {
            let next = schedule_state(&self.pool, ".", &self.routine_id)
                .await
                .unwrap()
                .unwrap();
            assert_ne!(&next, before);
            assert!(matches!(
                metadata.trigger,
                RoutineExecutionTrigger::Schedule { .. }
            ));
            assert!(!handoff.prompt().contains("<svode-event-context>"));
        } else if let AutomaticInput::Event(ref event) = self.input {
            let payload: CollectionEventPayload =
                serde_json::from_str(&event.payload_json).unwrap();
            let original = serde_json::to_string(&payload).unwrap();
            assert!(handoff.prompt().contains(&format!(
                "<svode-event-context>{original}</svode-event-context>"
            )));
            assert_eq!(
                self.event_state().await,
                ("active".into(), Some(row.routine_run_id.clone()))
            );
            assert_eq!(
                fs::read_to_string(self.f.project.join("tasks/item.md")).unwrap(),
                "---\ntitle: Item\nreviewed: false\n---\n"
            );
        }
        let work = self.f.lifecycle.status();
        assert_eq!(work.work.len(), 1);
        assert_eq!(work.work[0].id, handoff.work_id());
        assert!(
            matches!(&work.work[0].work, Work::AgentTurn { agent, session: None, cwd }
            if agent == &handoff.session().agent && cwd == &self.f.project)
        );
        let marks = self
            .f
            .listener
            .owner()
            .routine_discovery_inventory(&self.f.host)
            .unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].routine_run_id(), row.routine_run_id);
        assert!(marks[0].database_incarnation() == neutral.ready().database_incarnation());
        assert_eq!(
            fs::read_to_string(self.program.with_extension("started")).unwrap(),
            "entered\n"
        );
        assert!(!self.program.with_extension("prompted").exists());
    }

    async fn run_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM routine_runs")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn event_state(&self) -> (String, Option<String>) {
        sqlx::query_as(
            "SELECT state, json_extract(payload_json,'$.executionRunId') FROM routine_event_queue",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn assert_no_start(&self) {
        assert_eq!(self.run_count().await, 0);
        assert!(!self.program.with_extension("started").exists());
        assert!(!self.program.with_extension("prompted").exists());
    }

    async fn assert_original_coordination(&self) {
        match &self.input {
            AutomaticInput::Schedule(expected) => assert_eq!(
                schedule_state(&self.pool, ".", &self.routine_id)
                    .await
                    .unwrap()
                    .as_ref(),
                Some(expected)
            ),
            AutomaticInput::Event(event) => {
                assert_eq!(self.event_state().await, ("pending".into(), None));
                assert_eq!(
                    next_pending_event(&self.pool, "tasks")
                        .await
                        .unwrap()
                        .as_ref(),
                    Some(event)
                );
            }
        }
    }

    async fn await_marker(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if fs::read_dir(self.f.config.join(".rt"))
                    .unwrap()
                    .any(|entry| {
                        entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with("routine-discovery-v1-")
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(self.f.lifecycle.status().work.len(), 1);
    }
}

async fn disposable_remote(f: &AutomaticRoutineFixture) -> PathBuf {
    let cli = f.f.placement.git_runtime().require_cli().unwrap();
    let bare = f.f.config.join("automatic-remote.git");
    fs::create_dir(&bare).unwrap();
    assert_eq!(
        cli.exec_redacted(&bare, &["init", "--bare"])
            .await
            .unwrap()
            .exit_code,
        0
    );
    bare
}

async fn remote_refs(f: &AutomaticRoutineFixture, bare: &Path) -> String {
    let cli = f.f.placement.git_runtime().require_cli().unwrap();
    let result = cli
        .exec_redacted(bare, &["for-each-ref", "refs/svode/routines/"])
        .await
        .unwrap();
    assert_eq!(result.exit_code, 0);
    result.stdout
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_automatic_acp_local_due_and_event_one_original_start() {
    for event in [false, true] {
        let x = AutomaticRoutineFixture::new(event).await;
        let neutral = x.neutral().await;
        assert_eq!(neutral.ready().access.status, RepositoryAccessStatus::Local);
        let Dispatch::ScopePrepared(handoff) = x.dispatch().await.unwrap() else {
            panic!("actual marked automatic local start");
        };
        x.assert_winner(&handoff, &neutral, false).await;
        let work = x.f.lifecycle.status();
        assert!(matches!(x.dispatch().await.unwrap(), Dispatch::NotReady(_)));
        assert_eq!(x.f.lifecycle.status(), work);
        drop(handoff);
        assert!(matches!(x.dispatch().await.unwrap(), Dispatch::NotReady(_)));
        assert_eq!(x.f.lifecycle.status().work.len(), 1);
        assert_eq!(x.run_count().await, 1);
        assert_eq!(
            fs::read_to_string(x.program.with_extension("started")).unwrap(),
            "entered\n"
        );
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_automatic_acp_remote_due_and_event_winner_and_loss() {
    for event in [false, true] {
        let winner = AutomaticRoutineFixture::new(event).await;
        let loser = AutomaticRoutineFixture::new(event).await;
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
            neutral.ready().access.status,
            RepositoryAccessStatus::Writable
        );
        assert_eq!(
            neutral.admission_intent().run_key(),
            rival.admission_intent().run_key()
        );
        assert!(remote_refs(&winner, &bare).await.is_empty());
        let Dispatch::ScopePrepared(handoff) = winner.dispatch().await.unwrap() else {
            panic!("one actual remote winner");
        };
        winner.assert_winner(&handoff, &neutral, true).await;
        let refs = remote_refs(&winner, &bare).await;
        assert_eq!(refs.lines().count(), 1);
        assert!(matches!(
            loser.dispatch().await.unwrap(),
            Dispatch::RemoteRefused {
                refusal: PreparedRemoteRefusal::ResolvedLoss,
                never_started_cleared: true,
            }
        ));
        loser.assert_no_start().await;
        assert!(!loser.f.lifecycle.has_pending_work());
        assert!(
            loser
                .f
                .listener
                .owner()
                .routine_discovery_inventory(&loser.f.host)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
                .fetch_one(&loser.pool)
                .await
                .unwrap(),
            "lost"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&loser.pool)
                .await
                .unwrap(),
            0
        );
        if event {
            assert_eq!(loser.event_state().await, ("completed".into(), None));
        } else if let AutomaticInput::Schedule(ref expected) = loser.input {
            assert_ne!(
                schedule_state(&loser.pool, ".", &loser.routine_id)
                    .await
                    .unwrap()
                    .as_ref(),
                Some(expected)
            );
        }
        assert!(matches!(
            loser.dispatch().await.unwrap(),
            Dispatch::NotReady(_)
        ));
        assert!(matches!(
            winner.dispatch().await.unwrap(),
            Dispatch::NotReady(_)
        ));
        assert_eq!(remote_refs(&winner, &bare).await, refs);
        drop(handoff);
        assert_eq!(winner.f.lifecycle.status().work.len(), 1);
        assert_eq!(winner.run_count().await, 1);
    }
}

#[tokio::test]
async fn actual_prepared_server_automatic_acp_remote_unknown_retains_without_fallback() {
    for event in [false, true] {
        let x = AutomaticRoutineFixture::new(event).await;
        let bare = disposable_remote(&x).await;
        x.attach_remote(&bare, "HEAD:refs/heads/fixture").await;
        let hook = bare.join("hooks/pre-receive");
        svode_testkit::write_executable(
            &hook,
            r#"#!/bin/sh
while read old new ref; do
  case "$ref" in refs/svode/routines/*) printf '%s\n' "$ref" >> "$0.attempts"; exit 1;; esac
done
"#,
        )
        .unwrap();
        let neutral = x.neutral().await;
        let result = x.dispatch().await;
        assert!(matches!(
            result,
            Ok(Dispatch::RemoteRefused {
                refusal: PreparedRemoteRefusal::Unresolved(_),
                never_started_cleared: false,
            }) | Err(CurrentAutomaticDispatchError::Admission(_))
        ));
        x.assert_no_start().await;
        x.assert_original_coordination().await;
        assert_eq!(x.f.lifecycle.status().work.len(), 1);
        let markers =
            x.f.listener
                .owner()
                .routine_discovery_inventory(&x.f.host)
                .unwrap();
        assert_eq!(markers.len(), 1);
        let pending = pending_remote_claims(&x.pool).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].may_have_submitted);
        assert_eq!(
            pending[0].candidate.run_key(),
            neutral.admission_intent().run_key()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
                .fetch_one(&x.pool)
                .await
                .unwrap(),
            0
        );
        assert!(remote_refs(&x, &bare).await.is_empty());
        let attempts = fs::read_to_string(hook.with_extension("attempts")).unwrap();
        assert_eq!(attempts.lines().count(), 1);
        assert!(matches!(
            x.dispatch().await.unwrap(),
            Dispatch::NotReady(CurrentRoutineDispatch::Fenced(
                CurrentRoutineFence::PendingAutomaticIntent
            ))
        ));
        assert_eq!(
            fs::read_to_string(hook.with_extension("attempts")).unwrap(),
            attempts
        );
        assert_eq!(x.f.lifecycle.status().work.len(), 1);
        assert!(
            x.f.listener
                .owner()
                .routine_discovery_inventory(&x.f.host)
                .unwrap()
                == markers
        );
    }
}

#[tokio::test]
async fn actual_prepared_server_automatic_acp_pre_row_consent_loss_blocks_same_key_replay() {
    let x = AutomaticRoutineFixture::new(false).await;
    authority::set_key(&x.f.project, &x.owner.identity(), false).unwrap();
    assert!(matches!(x.dispatch().await.unwrap(), Dispatch::NotReady(_)));
    assert!(!x.f.lifecycle.has_pending_work());
    authority::set_key(&x.f.project, &x.owner.identity(), true).unwrap();
    let writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let interruption = async {
        x.await_marker().await;
        authority::set_key(&x.f.project, &x.owner.identity(), false).unwrap();
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(x.dispatch(), interruption);
    assert!(matches!(
        result,
        Err(CurrentAutomaticDispatchError::Admission(_))
    ));
    x.assert_no_start().await;
    x.assert_original_coordination().await;
    let markers =
        x.f.listener
            .owner()
            .routine_discovery_inventory(&x.f.host)
            .unwrap();
    assert_eq!(markers.len(), 1);
    let retained = x.f.lifecycle.status();
    assert_eq!(retained.work.len(), 1);
    authority::set_key(&x.f.project, &x.owner.identity(), true).unwrap();
    assert!(matches!(
        x.dispatch().await,
        Err(CurrentAutomaticDispatchError::Work(
            RuntimeError::OperationOutcomeUnknown
        ))
    ));
    let mut changed = x.definition.clone();
    changed
        .body
        .push_str(" with a different execution fingerprint");
    fs::write(
        x.owner.owner_root.join(".routines/review.md"),
        parser::serialize_definition(&changed, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    let fresh = service::discover_owner(&x.owner)
        .await
        .unwrap()
        .routines
        .remove(0);
    let AutomaticInput::Schedule(expected) = &x.input else {
        unreachable!()
    };
    write_schedule_state(
        &x.pool,
        ".",
        &x.routine_id,
        &fresh.execution_fingerprint,
        &expected.checkpoint_at,
        &expected.next_run_at,
    )
    .await
    .unwrap();
    assert!(matches!(
        x.dispatch().await,
        Err(CurrentAutomaticDispatchError::Work(
            RuntimeError::OperationKeyMismatch
        ))
    ));
    assert_eq!(x.f.lifecycle.status(), retained);
    assert!(
        x.f.listener
            .owner()
            .routine_discovery_inventory(&x.f.host)
            .unwrap()
            == markers
    );
    x.assert_no_start().await;
}

#[tokio::test]
async fn actual_prepared_server_automatic_acp_event_payload_changed_after_selection_no_effect() {
    let x = AutomaticRoutineFixture::new(true).await;
    let mut writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let interruption = async {
        x.await_marker().await;
        sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.sourceKind','changed')")
            .execute(&mut *writer).await.unwrap();
        writer.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(x.dispatch(), interruption);
    assert!(matches!(
        result.unwrap(),
        Dispatch::LocalRefused {
            refusal: CurrentLocalAutomaticRefusal::Ordinary(AutomaticAdmitResult::Stale),
            never_started_cleared: true,
        }
    ));
    x.assert_no_start().await;
    assert_eq!(x.event_state().await, ("pending".into(), None));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        0
    );
    assert!(!x.f.lifecycle.has_pending_work());
    assert!(
        x.f.listener
            .owner()
            .routine_discovery_inventory(&x.f.host)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn actual_prepared_server_automatic_acp_source_changed_after_marker_retains_unknown() {
    let x = AutomaticRoutineFixture::new(false).await;
    let writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let interruption = async {
        x.await_marker().await;
        fs::remove_file(&x.f.alias).unwrap();
        std::os::unix::fs::symlink(&x.f.replacement, &x.f.alias).unwrap();
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(x.dispatch(), interruption);
    assert!(matches!(
        result,
        Err(CurrentAutomaticDispatchError::Admission(_))
    ));
    x.assert_no_start().await;
    x.assert_original_coordination().await;
    assert_eq!(x.f.lifecycle.status().work.len(), 1);
    assert_eq!(
        x.f.listener
            .owner()
            .routine_discovery_inventory(&x.f.host)
            .unwrap()
            .len(),
        1
    );
    assert!(!x.f.placement.projects().owns_project(&x.f.replacement));
    assert!(!database_path(&x.f.replacement).exists());
}

#[tokio::test]
async fn actual_prepared_server_automatic_acp_local_repository_changes_during_actual_writer_wait() {
    let x = AutomaticRoutineFixture::new(false).await;
    let bare = disposable_remote(&x).await;
    let writer = x.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let interruption = async {
        x.await_marker().await;
        // Actual external Git config edit, not a cached publication event.
        // The accepting owner must re-observe Local after the writer wait.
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
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(x.dispatch(), interruption);
    assert!(matches!(
        result,
        Err(CurrentAutomaticDispatchError::Admission(_))
    ));
    x.assert_no_start().await;
    x.assert_original_coordination().await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        0
    );
    assert!(pending_remote_claims(&x.pool).await.unwrap().is_empty());
    assert!(remote_refs(&x, &bare).await.is_empty());
    assert_eq!(x.f.lifecycle.status().work.len(), 1);
    assert_eq!(
        x.f.listener
            .owner()
            .routine_discovery_inventory(&x.f.host)
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(
        x.dispatch().await.unwrap(),
        Dispatch::NotReady(CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::RepositoryAccessDenied,
            ..
        })
    ));
}

#[tokio::test]
async fn actual_prepared_server_automatic_acp_remote_pre_cas_permit_failure_retains_prepared() {
    let x = AutomaticRoutineFixture::new(false).await;
    let bare = disposable_remote(&x).await;
    x.attach_remote(&bare, "HEAD:refs/heads/fixture").await;
    // Failure after the actual durable candidate, before committing the
    // one-use external CAS permit. It is not equivalent to resolved loss.
    sqlx::query("CREATE TRIGGER refuse_cas BEFORE UPDATE OF phase ON routine_automatic_admissions WHEN NEW.phase='intent' BEGIN SELECT RAISE(ABORT,'fixture lost permit'); END")
        .execute(&x.pool).await.unwrap();
    assert!(matches!(
        x.dispatch().await,
        Err(CurrentAutomaticDispatchError::Admission(_))
    ));
    x.assert_no_start().await;
    x.assert_original_coordination().await;
    let pending = pending_remote_claims(&x.pool).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert!(!pending[0].may_have_submitted);
    assert!(remote_refs(&x, &bare).await.is_empty());
    assert_eq!(x.f.lifecycle.status().work.len(), 1);
    let marks =
        x.f.listener
            .owner()
            .routine_discovery_inventory(&x.f.host)
            .unwrap();
    assert_eq!(marks.len(), 1);
    sqlx::query("DROP TRIGGER refuse_cas")
        .execute(&x.pool)
        .await
        .unwrap();
    assert!(matches!(
        x.dispatch().await.unwrap(),
        Dispatch::NotReady(CurrentRoutineDispatch::Fenced(
            CurrentRoutineFence::PendingAutomaticIntent
        ))
    ));
    assert!(remote_refs(&x, &bare).await.is_empty());
    assert!(
        x.f.listener
            .owner()
            .routine_discovery_inventory(&x.f.host)
            .unwrap()
            == marks
    );
    assert_eq!(x.f.lifecycle.status().work.len(), 1);
}

#[path = "project_host_current_automatic_property_tests.rs"]
mod property;

#[tokio::test]
#[ignore = "requires native Unix compiler, same-account peer evidence and native Routine scope"]
async fn actual_prepared_server_current_custody_automatic_live_peer() {
    use svode_core::{git::versions::turns, routines::operational::RoutineRunChangeResult};
    use svode_runtime::project_runtime::CurrentRoutinePromptResult;
    let x = AutomaticRoutineFixture::new(false).await;
    let (mut listener, reply, end, trace) = current_native_custody_fixture(&x.f, false).await;
    let Dispatch::ScopePrepared(handoff) = x.dispatch().await.unwrap() else {
        panic!("actual automatic scope");
    };
    let record = handoff.record().clone();
    let early = accept_current_fixture_peer(&mut listener).await;
    let mut producer = None;
    let CurrentRoutinePromptResult::Accepted(mut accepted) = handoff
        .accept_prompt(|p| {
            producer = Some(p);
            Ok(())
        })
        .await
    else {
        panic!("actual prompt");
    };
    let producer = producer.unwrap();
    let late = accept_current_fixture_peer(&mut listener).await;
    assert!(
        !early
            .matches_current_owned_routine_peer(
                &producer,
                &x.f.lifecycle,
                x.f.listener.owner(),
                x.f.placement.projects()
            )
            .await
    );
    let matches = || {
        late.matches_current_owned_routine_peer(
            &producer,
            &x.f.lifecycle,
            x.f.listener.owner(),
            x.f.placement.projects(),
        )
    };
    assert!(matches().await);
    // Convenience observer must also release the validation lock while
    // waiting for this exact automatic provider response.
    let key = accepted.git_key().to_owned();
    let mut observe = Box::pin(accepted.observe_terminal());
    tokio::select! {
        _ = &mut observe => panic!("actual provider reply still gated"),
        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(5), matches())
            .await
            .unwrap()
    );
    fs::write(reply, "done").unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), observe)
            .await
            .unwrap()
            .unwrap(),
        Some(RoutineRunChangeResult::Applied)
    );
    assert!(!matches().await);
    assert!(
        read_run_by_id(&x.pool, &record.routine_run_id)
            .await
            .unwrap()
            .unwrap()
            .has_unreleased_execution_scope()
    );
    assert_eq!(
        fs::read_to_string(trace)
            .unwrap()
            .lines()
            .filter(|line| *line == "session/prompt")
            .count(),
        1
    );
    tokio::time::timeout(Duration::from_secs(15), async {
        while turns::work_for_turn(&key).is_some() || turns::holds(&x.f.project) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(x.dispatch().await.unwrap(), Dispatch::NotReady(_)));
    drop(accepted);
    fs::write(end, "end").unwrap();
    x.f.placement.agents().shutdown().await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_prompt_automatic_local_remote_due_and_event() {
    use svode_core::{
        git::versions::turns,
        routines::{model::RoutineRunTerminalStatus, operational::RoutineRunChangeResult},
    };
    use svode_runtime::project_runtime::CurrentRoutinePromptResult;

    for remote in [false, true] {
        for event in [false, true] {
            let x = AutomaticRoutineFixture::new(event).await;
            let bare = if remote {
                let bare = disposable_remote(&x).await;
                x.attach_remote(&bare, "HEAD:refs/heads/fixture").await;
                Some(bare)
            } else {
                None
            };
            let neutral = x.neutral().await;
            let Dispatch::ScopePrepared(handoff) = x.dispatch().await.unwrap() else {
                panic!("one actual original automatic scope");
            };
            x.assert_winner(&handoff, &neutral, remote).await;
            let prompt = handoff.prompt().to_owned();
            let record = handoff.record().clone();
            let work_id = handoff.work_id();
            let mut callbacks = 0;
            let result = handoff
                .accept_prompt(|producer| {
                    callbacks += 1;
                    assert_eq!(producer.scope().routine_run_id, record.routine_run_id);
                    assert_eq!(producer.work_id(), work_id);
                    Ok(())
                })
                .await;
            let CurrentRoutinePromptResult::Accepted(mut accepted) = result else {
                match result {
                    CurrentRoutinePromptResult::Refused(refused) => {
                        panic!("actual automatic prompt refused: {}", refused.detail)
                    }
                    _ => unreachable!(),
                }
            };
            assert_eq!(callbacks, 1);
            assert!(turns::work_for_turn(accepted.git_key()).is_some());
            // This is the original frozen event context, not a second
            // pending head or a new prompt with a synthetic run id.
            await_current_fixture_prompt(&x.program, &prompt).await;
            let bound = read_run_by_id(&x.pool, &record.routine_run_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(bound.admission, record.admission);
            assert_eq!(
                bound.source_session_id.as_deref(),
                Some("current-fixture-session")
            );
            assert!(bound.first_prompt_at.is_none());
            assert!(bound.terminal_status.is_none());
            assert!(bound.scope_cessation_at.is_none());
            assert_eq!(x.run_count().await, 1);
            if event {
                assert_eq!(
                    x.event_state().await,
                    ("active".into(), Some(record.routine_run_id.clone()))
                );
            }
            if let Some(bare) = &bare {
                assert_eq!(remote_refs(&x, bare).await.lines().count(), 1);
            }
            assert!(matches!(x.dispatch().await.unwrap(), Dispatch::NotReady(_)));
            assert_eq!(x.f.lifecycle.status().work[0].id, work_id);
            assert_eq!(
                accepted.observe_terminal().await.unwrap(),
                Some(RoutineRunChangeResult::Applied)
            );
            let terminal = read_run_by_id(&x.pool, &record.routine_run_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                terminal.terminal_status,
                Some(RoutineRunTerminalStatus::Done)
            );
            assert!(terminal.has_unreleased_execution_scope());
            assert!(terminal.first_prompt_at.is_some());
            if event {
                assert_eq!(
                    x.event_state().await,
                    ("completed".into(), Some(record.routine_run_id.clone()))
                );
            }
            tokio::time::timeout(Duration::from_secs(15), async {
                while turns::work_for_turn(accepted.git_key()).is_some() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            assert!(matches!(x.dispatch().await.unwrap(), Dispatch::NotReady(_)));
            assert_eq!(x.f.lifecycle.status().work[0].id, work_id);
            assert!(accepted.observe_terminal().await.is_err());
        }
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_prompt_automatic_changed_active_coordination_or_consent() {
    use svode_runtime::project_runtime::CurrentRoutinePromptResult;

    for changed in ["event", "nominal", "consent", "winner", "permit"] {
        let x = AutomaticRoutineFixture::new(changed == "event").await;
        if changed == "winner" {
            let bare = disposable_remote(&x).await;
            x.attach_remote(&bare, "HEAD:refs/heads/fixture").await;
        }
        let Dispatch::ScopePrepared(handoff) = x.dispatch().await.unwrap() else {
            panic!("one actual original automatic scope");
        };
        let id = handoff.record().routine_run_id.clone();
        match changed {
            "event" => {
                sqlx::query("UPDATE routine_event_queue SET payload_json=json_set(payload_json,'$.executionRunId','foreign')")
                    .execute(&x.pool).await.unwrap();
            }
            "nominal" => {
                let AutomaticInput::Schedule(expected) = &x.input else {
                    unreachable!()
                };
                write_schedule_state(
                    &x.pool,
                    ".",
                    &x.routine_id,
                    &x.fingerprint,
                    &expected.checkpoint_at,
                    &expected.next_run_at,
                )
                .await
                .unwrap();
            }
            "consent" => {
                authority::set_key(&x.f.project, &x.owner.identity(), false).unwrap();
            }
            "winner" => {
                sqlx::query("UPDATE routine_remote_claims SET claimed_by='foreign'")
                    .execute(&x.pool)
                    .await
                    .unwrap();
            }
            "permit" => {
                sqlx::query("UPDATE routine_automatic_admissions SET phase='admitted'")
                    .execute(&x.pool)
                    .await
                    .unwrap();
            }
            _ => unreachable!(),
        }
        let CurrentRoutinePromptResult::Refused(refusal) = handoff
            .accept_prompt(|_| panic!("changed original automatic input cannot reach acceptance"))
            .await
        else {
            panic!("changed {changed} must refuse");
        };
        assert_eq!(refusal.record().routine_run_id, id);
        assert!(!x.program.with_extension("prompted").exists(), "{changed}");
        let bound = read_run_by_id(&x.pool, &id).await.unwrap().unwrap();
        assert!(bound.first_prompt_at.is_none());
        assert!(bound.scope_cessation_at.is_none());
        assert_eq!(x.run_count().await, 1);
        assert_eq!(
            x.f.listener
                .owner()
                .routine_discovery_inventory(&x.f.host)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(x.f.lifecycle.status().work.len(), 1);
    }
}

#[tokio::test]
#[ignore = "requires native Unix compiler, same-account peer evidence and native Routine scope"]
async fn actual_prepared_server_current_task_automatic_detached_join_handle() {
    use svode_core::git::versions::turns;
    let x = AutomaticRoutineFixture::new(false).await;
    let (mut listener, reply, _end, trace) = current_native_custody_fixture(&x.f, false).await;
    let Dispatch::ScopePrepared(handoff) = x.dispatch().await.unwrap() else {
        panic!("actual original automatic scope");
    };
    let record = handoff.record().clone();
    let early = accept_current_fixture_peer(&mut listener).await;
    let CurrentRoutineTaskStart::Accepted {
        publication,
        git_key,
        completion,
    } =
        x.f.placement
            .start_current_routine_task(handoff)
            .await
            .unwrap()
    else {
        panic!("actual automatic prompt");
    };
    drop(completion);
    let late = accept_current_fixture_peer(&mut listener).await;
    // The actual response is still gated: allow the executor to enter
    // its waiter before requiring a live native peer check under timeout.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let matches = || {
        late.matches_current_owned_routine_peer(
            &publication,
            &x.f.lifecycle,
            x.f.listener.owner(),
            x.f.placement.projects(),
        )
    };
    assert!(
        !early
            .matches_current_owned_routine_peer(
                &publication,
                &x.f.lifecycle,
                x.f.listener.owner(),
                x.f.placement.projects(),
            )
            .await
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(5), matches())
            .await
            .unwrap()
    );
    assert!(turns::work_for_turn(&git_key).is_some());
    fs::write(reply, "done").unwrap();
    let row = await_current_task_close(&x.f, &x.pool, &record, &publication, &git_key).await;
    assert!(!matches().await);
    assert_current_task_scope_released(&x.f, &row);
    assert_eq!(
        fs::read_to_string(trace)
            .unwrap()
            .lines()
            .filter(|line| *line == "session/prompt")
            .count(),
        1
    );
    assert!(matches!(x.dispatch().await.unwrap(), Dispatch::NotReady(_)));
    assert!(
        x.f.placement
            .retry_current_routine_task_receipt(&publication)
            .await
            .is_err()
    );
    x.f.placement.agents().shutdown().await;
}

async fn scheduler_home_hold(client: &ChannelClient, enabled: bool) {
    client
        .call(
            RequestAddress::Host,
            svode_runtime::lifecycle::local_automation::SET_LOCAL_AUTOMATION_HOLD,
            object(json!({"enabled": enabled})),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn prepared_scheduler_home_baseline_detach_then_original_automatic_task() {
    let x = AutomaticRoutineFixture::new(false).await;
    let access = ProjectAccess::new(x.f.placement.clone(), x.f.listener.owner().clone());
    let scheduler = &x.f.placement;
    authority::set_key(&x.f.project, &x.owner.identity(), false).unwrap();
    sqlx::query("DELETE FROM routine_schedule_state")
        .execute(&x.pool)
        .await
        .unwrap();
    scheduler.tick_current_automation(&access).await;
    let baseline = schedule_state(&x.pool, ".", &x.routine_id)
        .await
        .unwrap()
        .expect("scheduler sets a baseline without a run");
    assert_eq!(baseline.definition_fingerprint, x.fingerprint);
    x.assert_no_start().await;
    assert_eq!(
        latest_confirmed_skip(&x.pool, ".", &x.routine_id)
            .await
            .unwrap(),
        None
    );
    assert!(x.f.lifecycle.status().work.is_empty());

    let AutomaticInput::Schedule(previous) = &x.input else {
        panic!("schedule");
    };
    write_schedule_state(
        &x.pool,
        ".",
        &x.routine_id,
        &x.fingerprint,
        &previous.checkpoint_at,
        &previous.next_run_at,
    )
    .await
    .unwrap();
    authority::set_key(&x.f.project, &x.owner.identity(), true).unwrap();
    scheduler_home_hold(&x.home, false).await;
    scheduler.tick_current_automation(&access).await;
    x.assert_no_start().await;
    x.assert_original_coordination().await;
    assert!(matches!(
        x.dispatch().await,
        Err(CurrentAutomaticDispatchError::Work(_))
    ));
    x.assert_no_start().await;
    x.assert_original_coordination().await;

    scheduler_home_hold(&x.home, true).await;
    fs::write(x.program.with_extension("hold-prompt"), b"hold").unwrap();
    scheduler.tick_current_automation(&access).await;
    let coalesced = latest_confirmed_skip(&x.pool, ".", &x.routine_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(coalesced.reason, RoutineSkipReason::CoalescedSchedule);
    // Replayed checkpoint is not a new accepted or skipped run.
    // A due occurrence while the original run is genuinely live is
    // skipped without another admission/claim. Seed the next due checkpoint
    // in the fixture rather than wait for a wall-clock next day.
    write_schedule_state(
        &x.pool,
        ".",
        &x.routine_id,
        &x.fingerprint,
        &previous.checkpoint_at,
        &previous.next_run_at,
    )
    .await
    .unwrap();
    scheduler.tick_current_automation(&access).await;
    assert_eq!(x.run_count().await, 1);
    assert_eq!(
        latest_confirmed_skip(&x.pool, ".", &x.routine_id)
            .await
            .unwrap(),
        Some(coalesced)
    );
    assert_ne!(
        schedule_state(&x.pool, ".", &x.routine_id)
            .await
            .unwrap()
            .unwrap(),
        *previous
    );
    // The accepted task owns the same Work independently of the next tick
    // or the last Home hold. Exactly one marked admission advances state.
    scheduler_home_hold(&x.home, false).await;
    assert_eq!(x.run_count().await, 1);
    assert_eq!(x.f.lifecycle.status().work.len(), 1);
    fs::remove_file(x.program.with_extension("hold-prompt")).unwrap();
    let row = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(row) =
                svode_core::routines::operational::latest_run_record(&x.pool, ".", &x.routine_id)
                    .await
                    .unwrap()
                && row.terminal_status.is_some()
                && !row.has_unreleased_execution_scope()
                && x.f.lifecycle.status().work.is_empty()
            {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        row.terminal_status,
        Some(svode_core::routines::model::RoutineRunTerminalStatus::Done),
    );
    assert!(row.first_prompt_at.is_some());
    assert_eq!(
        fs::read_to_string(x.program.with_extension("prompted"))
            .unwrap()
            .lines()
            .count(),
        1,
    );
    assert_ne!(
        schedule_state(&x.pool, ".", &x.routine_id)
            .await
            .unwrap()
            .unwrap(),
        *previous,
    );
    scheduler_home_hold(&x.home, true).await;
    scheduler.tick_current_automation(&access).await;
    assert_eq!(x.run_count().await, 1);
    // A future schedule alone is not live Work. The original admitted
    // scope has actually ceased and its durable fence is gone.
    scheduler_home_hold(&x.home, false).await;
    assert!(x.f.lifecycle.stop_if_idle());
}

#[tokio::test]
async fn prepared_scheduler_home_checks_unopened_registered_project_without_recording_open() {
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (mut definition, program, _) = seed_current_fixture(&f).await;
    definition.enabled = Some(true);
    definition.trigger = RoutineTrigger::Schedule {
        cron: "0 0 * * *".into(),
        time_basis: RoutineTimeBasis::Fixed {
            timezone: "UTC".into(),
        },
        missed_runs: MissedRuns::RunOnce,
    };
    fs::write(
        f.project.join(".routines/review.md"),
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    assert!(!f.placement.serves(&f.project));
    let registry = fs::read(registry::file(&f.config)).unwrap();
    let (home, server) = super::super::local_active_context::connect_interface(&f).await;
    scheduler_home_hold(&home, true).await;
    let access = ProjectAccess::new(f.placement.clone(), f.listener.owner().clone());
    let check = async {
        let owner = service::resolve_owner(
            &f.project,
            &f.project,
            "root",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap();
        let item = service::discover_owner(&owner)
            .await
            .unwrap()
            .routines
            .remove(0);
        loop {
            if f.placement.serves(&f.project)
                && let Ok(pool) = f
                    .placement
                    .projects()
                    .routines()
                    .reopen_current_verified(&owner.index_key, &f.project)
                    .await
                && schedule_state(&pool, ".", item.routine_id.as_deref().unwrap())
                    .await
                    .unwrap()
                    .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fs::read(registry::file(&f.config)).unwrap(), registry);
        assert!(!program.with_extension("started").exists());
        scheduler_home_hold(&home, false).await;
        home.close().await.unwrap();
        server.await.unwrap();
        loop {
            if f.lifecycle.stop_if_idle() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(f.lifecycle.status().work.is_empty());
    };
    // Actual prepared periodic scheduler's initial tick and shutdown,
    // with no future-slot Work retaining the on-demand placement.
    tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(
            f.placement
                .run_prepared_scheduler(&access, std::future::pending()),
            check
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn prepared_scheduler_preserves_missed_skip_without_claim() {
    let mut x = AutomaticRoutineFixture::new(false).await;
    let RoutineTrigger::Schedule {
        missed_runs, cron, ..
    } = &mut x.definition.trigger
    else {
        panic!("schedule");
    };
    *missed_runs = MissedRuns::Skip;
    // Use the existing fixed UTC schedule, choosing the opposite daily
    // nominal time whenever the epoch clock is close to UTC midnight.
    let second_of_day = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        % 86_400;
    let next = if second_of_day < 120 || second_of_day > 86_280 {
        *cron = "0 12 * * *".into();
        "2025-01-02T12:00:00Z"
    } else {
        "2025-01-02T00:00:00Z"
    };
    fs::write(
        x.owner.owner_root.join(".routines/review.md"),
        parser::serialize_definition(&x.definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    let snapshot = service::discover_owner(&x.owner).await.unwrap();
    let fingerprint = &snapshot.routines[0].execution_fingerprint;
    write_schedule_state(
        &x.pool,
        ".",
        &x.routine_id,
        fingerprint,
        "2025-01-01T23:59:00Z",
        next,
    )
    .await
    .unwrap();
    let before = schedule_state(&x.pool, ".", &x.routine_id)
        .await
        .unwrap()
        .unwrap();
    let RoutineTrigger::Schedule {
        cron,
        time_basis,
        missed_runs,
    } = &x.definition.trigger
    else {
        panic!("schedule")
    };
    let expected = svode_core::routines::schedule::evaluate(
        cron,
        time_basis,
        before.checkpoint_at.parse().unwrap(),
        std::time::SystemTime::now().into(),
        *missed_runs,
    )
    .unwrap()
    .latest_policy_skip
    .expect("missed nominal slot");
    let access = ProjectAccess::new(x.f.placement.clone(), x.f.listener.owner().clone());
    x.f.placement.tick_current_automation(&access).await;
    let after = schedule_state(&x.pool, ".", &x.routine_id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(before, after, "confirmed missed slot advances checkpoint");
    x.assert_no_start().await;
    assert_eq!(expected.reason, RoutineSkipReason::MissedSchedulePolicy);
    assert_eq!(
        latest_confirmed_skip(&x.pool, ".", &x.routine_id)
            .await
            .unwrap(),
        Some(expected.clone())
    );
    x.f.placement.tick_current_automation(&access).await;
    assert_eq!(
        latest_confirmed_skip(&x.pool, ".", &x.routine_id)
            .await
            .unwrap(),
        Some(expected)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        0,
    );
}

#[tokio::test]
async fn prepared_scheduler_records_only_a_due_slot_discarded_during_manual_work() {
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let x = AutomaticRoutineFixture::new(false).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&x.f).await;
    fs::write(x.program.with_extension("hold-prompt"), "").unwrap();
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&x.f, &caller, manual_operation(&x.f), &x.routine_id, None)
            .await
            .unwrap()
    else {
        panic!("actual manual scope")
    };
    let record = handoff.record().clone();
    let CurrentRoutineTaskStart::Accepted {
        publication,
        git_key,
        completion,
    } =
        x.f.placement
            .start_current_routine_task(handoff)
            .await
            .unwrap()
    else {
        panic!("actual manual prompt")
    };
    let before = schedule_state(&x.pool, ".", &x.routine_id)
        .await
        .unwrap()
        .unwrap();
    let RoutineTrigger::Schedule {
        cron,
        time_basis,
        missed_runs,
    } = &x.definition.trigger
    else {
        panic!("schedule")
    };
    let expected = svode_core::routines::schedule::evaluate(
        cron,
        time_basis,
        before.checkpoint_at.parse().unwrap(),
        std::time::SystemTime::now().into(),
        *missed_runs,
    )
    .unwrap()
    .overlap_skip(Some(&RoutineExecutionTrigger::Manual))
    .unwrap();
    let access = ProjectAccess::new(x.f.placement.clone(), x.f.listener.owner().clone());
    x.f.placement.tick_current_automation(&access).await;
    assert_eq!(x.run_count().await, 1, "no second accepted run");
    assert_eq!(expected.reason, RoutineSkipReason::ActiveRunOverlap);
    assert_eq!(
        latest_confirmed_skip(&x.pool, ".", &x.routine_id)
            .await
            .unwrap(),
        Some(expected.clone())
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        0
    );
    fs::remove_file(x.program.with_extension("hold-prompt")).unwrap();
    drop(completion);
    await_current_task_close(&x.f, &x.pool, &record, &publication, &git_key).await;
    assert_eq!(
        latest_confirmed_skip(&x.pool, ".", &x.routine_id)
            .await
            .unwrap(),
        Some(expected)
    );
}

#[tokio::test]
async fn prepared_scheduler_permanent_approved_project_without_home() {
    use svode_runtime::lifecycle::RuntimeMode;
    let mut guarantees = foreground_spec(vec![]).guarantees;
    guarantees.mode = RuntimeMode::Permanent;
    let f = RecoveryClaimFixture::new_with_guarantees(Path::new("/tmp"), true, guarantees).await;
    let (mut definition, program, _) = seed_current_fixture(&f).await;
    definition.enabled = Some(true);
    definition.trigger = RoutineTrigger::Schedule {
        cron: "0 0 * * *".into(),
        time_basis: RoutineTimeBasis::Fixed {
            timezone: "UTC".into(),
        },
        missed_runs: MissedRuns::RunOnce,
    };
    fs::write(
        f.project.join(".routines/review.md"),
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    let owner = service::resolve_owner(
        &f.project,
        &f.project,
        "root",
        ".",
        RoutineOwnerInputKind::RegisteredSpace,
    )
    .unwrap();
    authority::set_key(&f.project, &owner.identity(), true).unwrap();
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    let access = ProjectAccess::new(f.placement.clone(), f.listener.owner().clone());
    f.placement.tick_current_automation(&access).await;
    assert!(!f.placement.serves(&f.project));
    // Fixture uses the existing service registration; neither an actual
    // OS service setup nor a synthetic per-dispatch approval boolean.
    let service_path = f.config.join(".rt/service.json");
    let set_service = |projects: Vec<&str>| {
        fs::write(
            &service_path,
            serde_json::to_vec(&json!({
                "enabled": true, "supervisor": null, "projects": projects,
            }))
            .unwrap(),
        )
        .unwrap();
    };
    set_service(vec!["unopened"]);
    f.placement.tick_current_automation(&access).await;
    assert!(f.placement.serves(&f.project));
    let snapshot = service::discover_owner(&owner).await.unwrap();
    let item = &snapshot.routines[0];
    let routine_id = item.routine_id.as_deref().unwrap();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&owner.index_key, &f.project)
        .await
        .unwrap();
    assert!(
        schedule_state(&pool, ".", routine_id)
            .await
            .unwrap()
            .is_some()
    );
    write_schedule_state(
        &pool,
        ".",
        routine_id,
        &item.execution_fingerprint,
        "2025-01-01T23:59:00Z",
        "2025-01-02T00:00:00Z",
    )
    .await
    .unwrap();
    set_service(vec![]);
    f.placement.tick_current_automation(&access).await;
    assert!(!program.with_extension("started").exists());
    assert_eq!(
        schedule_state(&pool, ".", routine_id)
            .await
            .unwrap()
            .unwrap()
            .checkpoint_at,
        "2025-01-01T23:59:00Z",
    );
    set_service(vec!["unopened"]);
    f.placement.tick_current_automation(&access).await;
    let row = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(row) =
                svode_core::routines::operational::latest_run_record(&pool, ".", routine_id)
                    .await
                    .unwrap()
                && row.terminal_status.is_some()
            {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        row.terminal_status,
        Some(svode_core::routines::model::RoutineRunTerminalStatus::Done)
    );
    assert!(row.first_prompt_at.is_some());
    assert_eq!(
        fs::read_to_string(program.with_extension("prompted"))
            .unwrap()
            .lines()
            .count(),
        1,
    );
}

#[tokio::test]
async fn prepared_scheduler_retires_only_invalid_pending_event_without_claim() {
    let x = AutomaticRoutineFixture::new(true).await;
    let observed: String = sqlx::query_scalar("SELECT observed_at FROM routine_event_queue")
        .fetch_one(&x.pool)
        .await
        .unwrap();
    std::fs::remove_file(x.owner.owner_root.join(".routines/review.md")).unwrap();
    let access = ProjectAccess::new(x.f.placement.clone(), x.f.listener.owner().clone());
    x.f.placement.tick_current_automation(&access).await;
    x.assert_no_start().await;
    assert_eq!(x.event_state().await, ("failed".into(), None));
    let skip = latest_confirmed_skip(&x.pool, &x.owner.descriptor.owner_path, &x.routine_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(skip.reason, RoutineSkipReason::InvalidPendingEvent);
    // The existing observation writer records milliseconds; the skip
    // projection normalizes to nanoseconds without changing that time.
    assert_eq!(
        skip.nominal_at,
        format!("{}000000Z", observed.strip_suffix("Z").unwrap())
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM routine_automatic_leases")
            .fetch_one(&x.pool)
            .await
            .unwrap(),
        0,
    );
    x.f.placement.tick_current_automation(&access).await;
    assert_eq!(x.event_state().await, ("failed".into(), None));
    assert!(x.f.lifecycle.status().work.is_empty());
    assert_eq!(
        latest_confirmed_skip(&x.pool, &x.owner.descriptor.owner_path, &x.routine_id)
            .await
            .unwrap(),
        Some(skip)
    );
}
