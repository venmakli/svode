use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use svode_core::git::access::{
    RepositoryAccessSnapshot, RoutineClaimObservation, RoutineClaimResult,
};
use svode_core::routines::{
    automatic_admission::{
        PrepareRemoteResult, pending_remote_claims, permit_remote_cas, prepare_remote_automatic,
    },
    boot_witness::PropertyOwnerBootWitness,
    model::{MissedRuns, RoutineTimeBasis},
    operational::{RoutineScheduleState, schedule_state, write_schedule_state},
};

const RUN: &str = "prior-remote-acp";
const ROUTINE: &str = "remote-acp";
const BEFORE: &str = "2026-12-07T11:00:00Z";
const DUE: &str = "2026-12-07T12:00:00Z";
const NEXT: &str = "2026-12-07T13:00:00Z";

struct Remote {
    _root: tempfile::TempDir,
    bare: PathBuf,
    cli: GitCli,
}

impl Remote {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bare = root.path().join("remote.git");
        fs::create_dir(&bare).unwrap();
        let remote = Self {
            _root: root,
            bare,
            cli: GitCli::detect().unwrap(),
        };
        remote.git(&remote.bare, &["init", "--bare"]).await;
        remote
    }

    async fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let result = self.cli.exec(cwd, args).await.unwrap();
        assert_eq!(result.exit_code, 0, "{args:?}: {}", result.stderr);
        result.stdout.trim().to_owned()
    }

    async fn attach(&self, f: &Fixture) -> (RepositoryAccessState, RepositoryAccessSnapshot) {
        self.git(&f.project, &["init"]).await;
        self.git(
            &f.project,
            &["remote", "add", "origin", self.bare.to_str().unwrap()],
        )
        .await;
        let access = RepositoryAccessState::new();
        let snapshot = access
            .verify_requested(
                &self.cli,
                &f.project,
                &f.config.join(ACCESS_STORE_FILE),
                false,
                |_| {},
            )
            .await
            .unwrap();
        (access, snapshot)
    }

    async fn refs(&self) -> String {
        self.git(
            &self.bare,
            &["for-each-ref", "--format=%(objectname) %(refname)"],
        )
        .await
    }

    fn forbid_new_writes(&self) {
        let hook = self.bare.join("hooks/pre-receive");
        svode_testkit::write_executable(
            &hook,
            "#!/bin/sh\nprintf 'unexpected push\\n' >> unexpected-push\nexit 1\n",
        )
        .unwrap();
    }

    fn assert_no_push(&self) {
        assert!(!self.bare.join("unexpected-push").exists());
    }
}

fn schedule(fingerprint: &str, after: bool) -> RoutineScheduleState {
    RoutineScheduleState {
        definition_fingerprint: fingerprint.into(),
        checkpoint_at: if after {
            fixture_time().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        } else {
            BEFORE.into()
        },
        next_run_at: if after { NEXT } else { DUE }.into(),
    }
}

async fn prepare(
    f: &Fixture,
    remote: &Remote,
    access: &RepositoryAccessState,
    snapshot: &RepositoryAccessSnapshot,
    prior: LocalBootObservation,
    event: bool,
) -> (
    RoutineDiscoveryIntent,
    AutomaticAdmission,
    RoutineClaimAttempt,
) {
    prepare_action(
        f, remote, access, snapshot, prior, event, false, ROUTINE, RUN, "prior",
    )
    .await
}

async fn prepare_action(
    f: &Fixture,
    remote: &Remote,
    access: &RepositoryAccessState,
    snapshot: &RepositoryAccessSnapshot,
    prior: LocalBootObservation,
    event: bool,
    property: bool,
    routine_id: &str,
    run_id: &str,
    queue_key: &str,
) -> (
    RoutineDiscoveryIntent,
    AutomaticAdmission,
    RoutineClaimAttempt,
) {
    let mut admission = f.admission(false, !property);
    admission.initiator = RoutineRunInitiator::Automatic {
        participant_id: f.host.identity().owner().participant_id,
    };
    let trigger;
    if event {
        admission.owner.kind = RoutineOwnerKind::Collection;
        admission.owner.owner_path = "tasks".into();
        admission.trigger = RoutineExecutionTrigger::Event {
            event: CollectionEvent::ItemCreated,
            entry_path: "tasks/Item.md".into(),
        };
        trigger = RoutineTrigger::Event {
            event: CollectionEvent::ItemCreated,
            match_: None,
        };
    } else {
        admission.trigger = RoutineExecutionTrigger::Schedule {
            nominal_civil_time: "2026-12-07T12:00".into(),
            due_at: DUE.into(),
        };
        trigger = RoutineTrigger::Schedule {
            cron: "0 * * * *".into(),
            time_basis: RoutineTimeBasis::Fixed {
                timezone: "UTC".into(),
            },
            missed_runs: MissedRuns::RunOnce,
        };
    }
    let definition = RoutineDefinition {
        name: None,
        description: None,
        enabled: Some(true),
        trigger,
        action: if property {
            RoutineAction::UpdateProperties {
                target: RoutineActionTarget::TriggerItem,
                set: std::collections::BTreeMap::from([(
                    "status".into(),
                    serde_json::json!("Done"),
                )]),
            }
        } else {
            RoutineAction::RunAgent {
                executor: "actor".into(),
            }
        },
        body: "Fixture".into(),
    };
    let fingerprint = execution_fingerprint(&definition);
    let (_, physical) = resolve_registered_routine_source(
        &f.host,
        &f.owner,
        &f.lease,
        &admission.project_id,
        admission.runtime.machine_id,
        &admission.owner,
    )
    .unwrap();
    let intent = RoutineDiscoveryIntent::generate();
    let launch_id = if property {
        assert!(event);
        fs::create_dir_all(f.project.join("tasks")).unwrap();
        fs::write(
            f.project.join("tasks/Item.md"),
            "---\nstatus: Todo\n---\nFixture Page\n",
        )
        .unwrap();
        admission.property_owner_boot_witness = Some(Box::new(
            PropertyOwnerBootWitness::new(
                &admission,
                routine_id,
                run_id,
                intent.id(),
                f.host.identity().owner(),
                physical,
                prior,
            )
            .unwrap(),
        ));
        None
    } else {
        let scope = RoutineBootScope {
            project_id: admission.project_id.clone(),
            owner: admission.owner.clone(),
            runtime: admission.runtime,
            routine_id: routine_id.into(),
            routine_run_id: run_id.into(),
            launch_id: format!("launch-{run_id}"),
        };
        admission.boot_witness = RoutineBootWitness::new_bound(scope.clone(), prior, physical);
        Some(scope.launch_id)
    };
    let run = NewAdmittedRoutineRun {
        routine_run_id: run_id,
        routine_id,
        definition_fingerprint: &fingerprint,
        definition: &definition,
        admission: &admission,
        operation_key: None,
        launch_id: launch_id.as_deref(),
        accepted_at: fixture_time(),
    };
    let pool = f.root_pool().await;
    let coordination = if event {
        let item = IndexedItemSnapshot {
            repository_path: f.project.to_string_lossy().into_owned(),
            collection_path: "tasks".into(),
            item_path: "tasks/Item.md".into(),
            title: "Item".into(),
            fields: Default::default(),
            created: fixture_time().to_rfc3339(),
            updated: fixture_time().to_rfc3339(),
        };
        let payload = CollectionEventPayload {
            repository_path: item.repository_path.clone(),
            collection_path: item.collection_path.clone(),
            item_path: item.item_path.clone(),
            event_type: CollectionEvent::ItemCreated.as_str().into(),
            property_key: None,
            old_value: None,
            new_value: None,
            old_item: None,
            new_item: Some(item),
            observed_at: fixture_time().to_rfc3339(),
            source_kind: "managed".into(),
            origin: Some("managed".into()),
            routine_run_id: None,
            lineage_depth: 0,
            execution_run_id: None,
        };
        sqlx::query("INSERT INTO routine_event_queue (queue_key,event_key,owner_path,routine_id,definition_fingerprint,event_type,entry_path,payload_json,observed_at,state) VALUES (?,'prior','tasks',?, ?,?,'tasks/Item.md',?,?,'pending')")
            .bind(queue_key).bind(routine_id).bind(&fingerprint).bind(CollectionEvent::ItemCreated.as_str())
            .bind(serde_json::to_string(&payload).unwrap()).bind(fixture_time().to_rfc3339()).execute(&pool).await.unwrap();
        AutomaticCoordination::Event {
            queue_key: queue_key.into(),
            event_key: "prior".into(),
        }
    } else {
        write_schedule_state(&pool, ".", routine_id, &fingerprint, BEFORE, DUE)
            .await
            .unwrap();
        AutomaticCoordination::Schedule {
            expected: schedule(&fingerprint, false),
            next: schedule(&fingerprint, true),
            discarded: None,
        }
    };
    f.owner
        .prepare_routine_discovery(&f.host, &f.lease, &f.runtime, &intent, &run)
        .await
        .unwrap();
    let repository_id = access
        .routine_repository_id(&remote.cli, &f.project, snapshot)
        .await
        .unwrap()
        .unwrap();
    let request = AutomaticAdmission::new(&repository_id, coordination, run).unwrap();
    let attempt = access
        .prepare_routine_claim(
            &remote.cli,
            &f.project,
            &f.config.join(ACCESS_STORE_FILE),
            snapshot,
            routine_id,
            request.run_key(),
            &fingerprint,
            fixture_time().timestamp(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        prepare_remote_automatic(&pool, &request, &attempt)
            .await
            .unwrap(),
        PrepareRemoteResult::Prepared
    ));
    (intent, request, attempt)
}

async fn submit(
    f: &Fixture,
    remote: &Remote,
    access: &RepositoryAccessState,
    snapshot: &RepositoryAccessSnapshot,
    request: &AutomaticAdmission,
    attempt: &RoutineClaimAttempt,
    send: bool,
) -> Option<bool> {
    let pool = f.root_pool().await;
    let permit = permit_remote_cas(&pool, attempt, request.run().unwrap().admission.runtime)
        .await
        .unwrap()
        .unwrap();
    if !send {
        return None;
    }
    let result = access
        .claim_routine_attempt(
            &remote.cli,
            &f.project,
            &f.config.join(ACCESS_STORE_FILE),
            snapshot,
            permit,
        )
        .await
        .unwrap();
    let RoutineClaimObservation::Proven(proof) = result else {
        panic!("expected conclusive fixture history")
    };
    assert_eq!(proof.candidate(), attempt);
    Some(proof.won())
}

async fn pool(startup: &StartupFixture) -> SqlitePool {
    startup.inspect_pool().await
}

async fn recover(
    startup: &StartupFixture,
    remote: &Remote,
    observe: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
) -> Result<bool, RoutineDiscoveryError> {
    let access = RepositoryAccessState::new();
    startup
        .runtime
        .recover_startup_acp_remote_with_test_observation(
            &startup.address,
            &access,
            &remote.cli,
            observe,
        )
        .await
}

async fn assert_cleared(startup: &StartupFixture, marker: &Path) {
    assert!(!marker.exists());
    assert!(
        startup
            .owner
            .routine_discovery_inventory(&startup.host)
            .unwrap()
            .is_empty()
    );
    assert!(startup.lifecycle.status().work.is_empty());
    assert!(startup.runtime.hold_repository(&startup.project).is_some());
    let work = startup.lifecycle.admit(startup.operation("git")).unwrap();
    drop(work);
    assert!(!startup.lifecycle.has_pending_work());
}

#[tokio::test]
async fn startup_remote_acp_prepared_never_submits_or_advances_coordination() {
    for event in [false, true] {
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let prior = fixture_boot(f.host.identity().machine.id);
        let (intent, request, _) = prepare(&f, &remote, &access, &snapshot, prior, event).await;
        let marker = f.path(&intent);
        let id = f.project_id.clone();
        let refs = remote.refs().await;
        let access_data = fs::read(f.config.join(ACCESS_STORE_FILE)).unwrap();
        remote.forbid_new_writes();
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
        assert!(recover(&startup, &remote, &|| Ok(changed)).await.unwrap());
        let pool = pool(&startup).await;
        assert!(pending_remote_claims(&pool).await.unwrap().is_empty());
        assert!(read_run_by_id(&pool, RUN).await.unwrap().is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM routine_remote_claims")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
        if event {
            assert_eq!(sqlx::query_as::<_, (String, Option<String>)>("SELECT state, json_extract(payload_json, '$.executionRunId') FROM routine_event_queue WHERE queue_key='prior'").fetch_one(&pool).await.unwrap(), ("pending".into(), None));
        } else {
            assert_eq!(
                schedule_state(&pool, ".", ROUTINE).await.unwrap(),
                Some(schedule(request.definition_fingerprint(), false))
            );
        }
        assert_cleared(&startup, &marker).await;
        assert_eq!(remote.refs().await, refs);
        assert_eq!(
            fs::read(startup.host.config_dir().join(ACCESS_STORE_FILE)).unwrap(),
            access_data
        );
        remote.assert_no_push();
    }
}

#[tokio::test]
async fn startup_remote_acp_submitted_win_and_loss_use_retained_real_history() {
    for event in [false, true] {
        for won in [true, false] {
            let remote = Remote::new().await;
            let f = Fixture::new().await;
            let (access, snapshot) = remote.attach(&f).await;
            let prior = fixture_boot(f.host.identity().machine.id);
            let (intent, request, candidate) =
                prepare(&f, &remote, &access, &snapshot, prior, event).await;
            let other = Fixture::new().await;
            let (other_access, other_snapshot) = remote.attach(&other).await;
            let (_, other_request, other_candidate) = prepare(
                &other,
                &remote,
                &other_access,
                &other_snapshot,
                fixture_boot(other.host.identity().machine.id),
                event,
            )
            .await;
            assert_eq!(request.run_key(), other_request.run_key());
            assert_ne!(candidate, other_candidate);
            if !won {
                assert_eq!(
                    submit(
                        &other,
                        &remote,
                        &other_access,
                        &other_snapshot,
                        &other_request,
                        &other_candidate,
                        true
                    )
                    .await,
                    Some(true)
                );
            }
            assert_eq!(
                submit(&f, &remote, &access, &snapshot, &request, &candidate, true).await,
                Some(won)
            );
            // Retain the original winner in parent history, not at head.
            assert!(matches!(
                other_access
                    .claim_routine(
                        &remote.cli,
                        &other.project,
                        &other.config.join(ACCESS_STORE_FILE),
                        &other_snapshot,
                        ROUTINE,
                        "later-claimed-key",
                        request.definition_fingerprint(),
                        fixture_time().timestamp() + 3600,
                    )
                    .await
                    .unwrap(),
                RoutineClaimResult::Claimed { .. }
            ));
            let actual_winner = access
                .observe_routine_claim(&remote.cli, &f.project, &candidate)
                .await
                .unwrap();
            let RoutineClaimObservation::Proven(winner) = actual_winner else {
                panic!("retained winner must be visible")
            };
            assert_eq!(winner.won(), won);
            let refs = remote.refs().await;
            remote.forbid_new_writes();
            let marker = f.path(&intent);
            let id = f.project_id.clone();
            let startup = StartupFixture::restart(f, id).await;
            startup.assert_fenced().await;
            let changed = fixture_boot(startup.host.identity().machine.id);
            assert!(recover(&startup, &remote, &|| Ok(changed)).await.unwrap());
            let pool = pool(&startup).await;
            assert!(pending_remote_claims(&pool).await.unwrap().is_empty());
            let record = read_run_by_id(&pool, RUN).await.unwrap();
            if won {
                let record = record.unwrap();
                assert_eq!(
                    record.admission.as_ref(),
                    Some(request.run().unwrap().admission)
                );
                assert_eq!(
                    record.terminal_status,
                    Some(RoutineRunTerminalStatus::Failed)
                );
                assert_eq!(
                    record.reason_code,
                    Some(RoutineRunReasonCode::DispatchFailed)
                );
                assert!(
                    record.execution_scope.is_none()
                        && record.scope_cessation_at.is_none()
                        && record.first_prompt_at.is_none()
                        && record.source_session_id.is_none()
                );
            } else {
                assert!(record.is_none());
            }
            assert_eq!(
                sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
                    .fetch_one(&pool)
                    .await
                    .unwrap(),
                if won { "admitted" } else { "lost" }
            );
            assert_eq!(
                sqlx::query_as::<_, (String, String)>(
                    "SELECT claimed_by, definition_fingerprint FROM routine_remote_claims"
                )
                .fetch_one(&pool)
                .await
                .unwrap(),
                (
                    winner.claimed_by().to_owned(),
                    winner.definition_hash().to_owned()
                )
            );
            if event {
                assert_eq!(sqlx::query_as::<_, (String, Option<String>)>("SELECT state, json_extract(payload_json, '$.executionRunId') FROM routine_event_queue WHERE queue_key='prior'").fetch_one(&pool).await.unwrap(), (if won {"failed"} else {"completed"}.into(), won.then(|| RUN.to_owned())));
            } else {
                assert_eq!(
                    schedule_state(&pool, ".", ROUTINE).await.unwrap(),
                    Some(schedule(request.definition_fingerprint(), true))
                );
            }
            assert_cleared(&startup, &marker).await;
            assert_eq!(remote.refs().await, refs);
            remote.assert_no_push();
        }
    }
}

#[tokio::test]
async fn startup_remote_acp_unknown_unavailable_retargeted_or_stale_access_keeps_intent() {
    for mode in [
        "unknown",
        "unavailable",
        "retarget",
        "stale-access",
        "foreign-access",
    ] {
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let prior = fixture_boot(f.host.identity().machine.id);
        let (intent, request, attempt) =
            prepare(&f, &remote, &access, &snapshot, prior, false).await;
        // Unknown may really have submitted; a missing ref is not loss.
        submit(
            &f,
            &remote,
            &access,
            &snapshot,
            &request,
            &attempt,
            mode != "unknown",
        )
        .await;
        let marker = f.path(&intent);
        let bytes = fs::read(&marker).unwrap();
        let config = f.config.clone();
        let project = f.project.clone();
        let id = f.project_id.clone();
        remote.forbid_new_writes();
        let replacement = Remote::new().await;
        let unavailable = remote.bare.with_extension("unavailable");
        let startup = StartupFixture::restart_with(f, id, || {
            match mode {
                "unavailable" => fs::rename(&remote.bare, &unavailable).unwrap(),
                "retarget" => {
                    // Use a different real local bare remote; no other network.
                    let config_path = project.join(".git/config");
                    let old = fs::read_to_string(&config_path).unwrap();
                    fs::write(
                        config_path,
                        old.replace(
                            remote.bare.to_str().unwrap(),
                            replacement.bare.to_str().unwrap(),
                        ),
                    )
                    .unwrap();
                }
                "stale-access" | "foreign-access" => {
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
                    fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
                }
                _ => {}
            }
        })
        .await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        assert!(
            !recover(&startup, &remote, &|| Ok(changed))
                .await
                .unwrap_or(false),
            "{mode}"
        );
        let p = pool(&startup).await;
        let pending = pending_remote_claims(&p).await.unwrap();
        assert_eq!(pending.len(), 1, "{mode}");
        assert_eq!(pending[0].candidate, attempt);
        assert!(pending[0].may_have_submitted);
        assert!(read_run_by_id(&p, RUN).await.unwrap().is_none());
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        assert_eq!(
            schedule_state(&p, ".", ROUTINE).await.unwrap(),
            Some(schedule(request.definition_fingerprint(), false))
        );
        startup.assert_fenced().await;
        if mode == "unavailable" {
            fs::rename(&unavailable, &remote.bare).unwrap();
        }
        remote.assert_no_push();
    }
}

#[tokio::test]
async fn startup_remote_acp_same_native_boot_and_live_owner_never_resolve() {
    for live in [false, true] {
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let prior = observe_local_boot_session(&f.host).unwrap();
        let (intent, request, attempt) =
            prepare(&f, &remote, &access, &snapshot, prior, false).await;
        assert_eq!(
            submit(&f, &remote, &access, &snapshot, &request, &attempt, true).await,
            Some(true)
        );
        let marker = f.path(&intent);
        let bytes = fs::read(&marker).unwrap();
        let id = f.project_id.clone();
        let (startup, old_live) = StartupFixture::restart_with_old_identity(f, id, |old| {
            live.then(|| LocalOwner::embedded(old).unwrap())
        })
        .await;
        remote.forbid_new_writes();
        if live {
            let changed = fixture_boot(startup.host.identity().machine.id);
            assert!(matches!(
                recover(&startup, &remote, &|| Ok(changed)).await,
                Err(RoutineDiscoveryError::Source(
                    RoutineBootRecoveryError::OldOwnerLive
                ))
            ));
        } else {
            let current = RepositoryAccessState::new();
            assert!(
                !startup
                    .runtime
                    .recover_startup_acp_project_with_remote(
                        &startup.address,
                        &current,
                        &remote.cli
                    )
                    .await
                    .unwrap()
            );
        }
        assert_eq!(
            pending_remote_claims(&pool(&startup).await).await.unwrap()[0].candidate,
            attempt
        );
        assert_eq!(fs::read(marker).unwrap(), bytes);
        startup.assert_fenced().await;
        remote.assert_no_push();
        drop(old_live);
    }
}

#[tokio::test]
async fn startup_remote_acp_wrong_scope_foreign_candidate_or_sql_failure_rolls_back() {
    for mode in [
        "scope",
        "definition",
        "missing-boot",
        "candidate",
        "sql",
        "prepared-sql",
    ] {
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let prior = fixture_boot(f.host.identity().machine.id);
        let (intent, request, attempt) =
            prepare(&f, &remote, &access, &snapshot, prior, false).await;
        if mode != "prepared-sql" {
            assert_eq!(
                submit(&f, &remote, &access, &snapshot, &request, &attempt, true).await,
                Some(true)
            );
        }
        let old_pool = f.root_pool().await;
        match mode {
            "scope" | "definition" | "missing-boot" => {
                let mut data = serde_json::to_value(&request).unwrap();
                match mode {
                    "scope" => {
                        data["admission"]["executionScopeId"] = serde_json::json!(Uuid::new_v4())
                    }
                    "definition" => {
                        data["definition"]["body"] = serde_json::json!("changed historic prompt")
                    }
                    _ => data["admission"]["bootWitness"] = serde_json::Value::Null,
                }
                sqlx::query("UPDATE routine_automatic_admissions SET intent_json=?")
                    .bind(serde_json::to_string(&data).unwrap())
                    .execute(&old_pool)
                    .await
                    .unwrap();
            }
            "candidate" => {
                let mut data = serde_json::to_value(&attempt).unwrap();
                data["payload"]["claimed_by"] = serde_json::json!("foreign-owner");
                sqlx::query("UPDATE routine_automatic_admissions SET attempt_json=?")
                    .bind(serde_json::to_string(&data).unwrap())
                    .execute(&old_pool)
                    .await
                    .unwrap();
            }
            "prepared-sql" => {
                sqlx::query("CREATE TRIGGER refuse_remote_recovery BEFORE DELETE ON routine_automatic_admissions BEGIN SELECT RAISE(ABORT,'fixture SQL failure'); END")
                    .execute(&old_pool).await.unwrap();
            }
            _ => {
                sqlx::query("CREATE TRIGGER refuse_remote_recovery BEFORE UPDATE ON routine_automatic_admissions BEGIN SELECT RAISE(ABORT,'fixture SQL failure'); END")
                    .execute(&old_pool).await.unwrap();
            }
        }
        let journal = sqlx::query_as::<_, (String, String, String)>(
            "SELECT phase,attempt_json,intent_json FROM routine_automatic_admissions",
        )
        .fetch_one(&old_pool)
        .await
        .unwrap();
        drop(old_pool);
        let id = f.project_id.clone();
        let marker = f.path(&intent);
        let bytes = fs::read(&marker).unwrap();
        remote.forbid_new_writes();
        let startup = StartupFixture::restart(f, id).await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        assert!(
            !recover(&startup, &remote, &|| Ok(changed))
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
            journal
        );
        assert!(read_run_by_id(&p, RUN).await.unwrap().is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM routine_remote_claims")
                .fetch_one(&p)
                .await
                .unwrap(),
            0
        );
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        startup.assert_fenced().await;
        remote.assert_no_push();
    }
}

#[tokio::test]
async fn startup_remote_acp_rechecks_candidate_and_boot_inside_pre_row_writer() {
    for change in ["boot", "candidate", "source"] {
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let prior = fixture_boot(f.host.identity().machine.id);
        let (intent, request, attempt) =
            prepare(&f, &remote, &access, &snapshot, prior, false).await;
        assert_eq!(
            submit(&f, &remote, &access, &snapshot, &request, &attempt, true).await,
            Some(true)
        );
        let id = f.project_id.clone();
        let marker = f.path(&intent);
        let bytes = fs::read(&marker).unwrap();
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
                // The existing admitted-row lookup already found no row.
                // The new pre-row owner still needs to read its own intent.
                4 => pending_read.notify_one(),
                // Read-only conclusive history obtained; next step is
                // the existing resolution writer acquisition.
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
        let mut recovery = Box::pin(recover(&startup, &remote, &observe));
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
                _ = &mut recovery => panic!("recovery passed the retained writer"),
            }
        })
        .await
        .unwrap();
        // Poll the actual recovery future while the existing writer is
        // retained, after conclusive history and before any writer check.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut recovery)
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 7);
        if change == "boot" {
            replace.store(1, Ordering::SeqCst);
        } else if change == "source" {
            fs::write(
                startup.project.join(".svode/config.json"),
                r#"{"name":"Project"}"#,
            )
            .unwrap();
        } else {
            let mut data = serde_json::to_value(&attempt).unwrap();
            data["payload"]["attempt_id"] = serde_json::json!(Uuid::new_v4());
            sqlx::query("UPDATE routine_automatic_admissions SET attempt_json=?")
                .bind(serde_json::to_string(&data).unwrap())
                .execute(&mut *writer)
                .await
                .unwrap();
        }
        writer.commit().await.unwrap();
        assert!(!recovery.await.unwrap_or(false));
        assert_eq!(pending_remote_claims(&p).await.unwrap().len(), 1);
        assert!(read_run_by_id(&p, RUN).await.unwrap().is_none());
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        startup.assert_fenced().await;
        remote.assert_no_push();
    }
}

#[tokio::test]
async fn startup_remote_acp_commit_before_clearance_does_not_reconstruct_proof() {
    for mode in ["prepared", "won", "lost"] {
        let won = mode == "won";
        let remote = Remote::new().await;
        let f = Fixture::new().await;
        let (access, snapshot) = remote.attach(&f).await;
        let prior = fixture_boot(f.host.identity().machine.id);
        let (intent, request, attempt) =
            prepare(&f, &remote, &access, &snapshot, prior, false).await;
        if mode == "lost" {
            let other = Fixture::new().await;
            let (other_access, other_snapshot) = remote.attach(&other).await;
            let (_, other_request, other_attempt) = prepare(
                &other,
                &remote,
                &other_access,
                &other_snapshot,
                fixture_boot(other.host.identity().machine.id),
                false,
            )
            .await;
            assert_eq!(
                submit(
                    &other,
                    &remote,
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
                submit(&f, &remote, &access, &snapshot, &request, &attempt, true).await,
                Some(won)
            );
        }
        let id = f.project_id.clone();
        let marker = f.path(&intent);
        let bytes = fs::read(&marker).unwrap();
        remote.forbid_new_writes();
        let startup = StartupFixture::restart(f, id).await;
        let changed = fixture_boot(startup.host.identity().machine.id);
        let calls = AtomicUsize::new(0);
        let observe = || {
            // Exact pre-row writer pre-commit checks have succeeded. The
            // first post-commit observation fails before marker clearance.
            if calls.fetch_add(1, Ordering::SeqCst) < if mode != "prepared" { 11 } else { 10 } {
                Ok(changed)
            } else {
                Err(RoutineDiscoveryError::Unverified)
            }
        };
        assert!(recover(&startup, &remote, &observe).await.is_err());
        let p = pool(&startup).await;
        assert!(pending_remote_claims(&p).await.unwrap().is_empty());
        let phase =
            sqlx::query_scalar::<_, String>("SELECT phase FROM routine_automatic_admissions")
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
        let before = read_run_by_id(&p, RUN).await.unwrap();
        assert_eq!(before.is_some(), won);
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        assert!(
            !recover(&startup, &remote, &|| Ok(changed))
                .await
                .unwrap_or(false)
        );
        assert_eq!(read_run_by_id(&p, RUN).await.unwrap(), before);
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        startup.assert_fenced().await;
        remote.assert_no_push();
    }
}

#[tokio::test]
async fn startup_remote_acp_positive_clearance_keeps_unrelated_prior_fence() {
    let remote = Remote::new().await;
    let f = Fixture::new().await;
    let (access, snapshot) = remote.attach(&f).await;
    let prior = fixture_boot(f.host.identity().machine.id);
    let (intent, _, _) = prepare(&f, &remote, &access, &snapshot, prior, false).await;
    let other_intent = RoutineDiscoveryIntent::generate();
    admit_marker_property(&f, &other_intent, "independent-prior").await;
    let marker = f.path(&intent);
    let other_marker = f.path(&other_intent);
    let bytes = fs::read(&other_marker).unwrap();
    let id = f.project_id.clone();
    remote.forbid_new_writes();
    let startup = StartupFixture::restart(f, id).await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    assert!(!recover(&startup, &remote, &|| Ok(changed)).await.unwrap());
    assert!(!marker.exists());
    assert!(
        pending_remote_claims(&pool(&startup).await)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(fs::read(&other_marker).unwrap(), bytes);
    assert_eq!(
        startup
            .owner
            .routine_discovery_inventory(&startup.host)
            .unwrap()[0]
            .intent_id(),
        other_intent.id()
    );
    startup.assert_fenced().await;
    remote.assert_no_push();
}

#[path = "routine_startup_remote_property_recovery_tests.rs"]
mod property;

#[tokio::test]
async fn complete_startup_native_mixed_remote_pre_row_claims_use_actual_read_only_history() {
    use super::complete_startup::GlobalFixture;
    use crate::project_runtime::StartupRecoveryState;
    let remote = Remote::new().await;
    let f = Fixture::new().await;
    let project = f.project.clone();
    let (access, snapshot) = remote.attach(&f).await;
    let prior = observe_local_boot_session(&f.host).unwrap();
    let (acp, acp_request, _) = prepare(&f, &remote, &access, &snapshot, prior, false).await;
    let (property, request, attempt) = prepare_action(
        &f,
        &remote,
        &access,
        &snapshot,
        prior,
        true,
        true,
        "global-property",
        "global-property-run",
        "global-property-queue",
    )
    .await;
    assert_eq!(
        submit(&f, &remote, &access, &snapshot, &request, &attempt, true).await,
        Some(true)
    );
    let refs = remote.refs().await;
    let access_bytes = fs::read(f.config.join(ACCESS_STORE_FILE)).unwrap();
    let page = fs::read(project.join("tasks/Item.md")).unwrap();
    let marker_paths = [f.path(&acp), f.path(&property)];
    remote.forbid_new_writes();
    let startup = GlobalFixture::restart(f).await;
    let changed = fixture_boot(startup.host.identity().machine.id);
    // A missing Git capability cannot settle a pre-row intent or infer
    // remote loss. Both retained scopes remain blocked.
    let blocked = startup
        .runtime
        .recover_complete_startup_with_test_observation(None, &|| Ok(changed))
        .await
        .unwrap();
    assert_eq!(blocked.state, StartupRecoveryState::Blocked);
    assert_eq!(blocked.prior.unwrap().len(), 2);
    assert!(marker_paths.iter().all(|path| path.exists()));
    let pool = startup.inspect(&project).await;
    assert_eq!(pending_remote_claims(&pool).await.unwrap().len(), 2);
    assert!(read_run_by_id(&pool, RUN).await.unwrap().is_none());
    assert!(
        read_run_by_id(&pool, "global-property-run")
            .await
            .unwrap()
            .is_none()
    );
    drop(pool);

    let fresh_access = RepositoryAccessState::new();
    let recovered = startup
        .runtime
        .recover_complete_startup_with_test_observation(Some((&fresh_access, &remote.cli)), &|| {
            Ok(changed)
        })
        .await
        .unwrap();
    assert_eq!(recovered.state, StartupRecoveryState::Clean);
    assert_eq!(recovered.prior, Some(vec![]));
    assert!(marker_paths.iter().all(|path| !path.exists()));
    let pool = startup.inspect(&project).await;
    assert!(pending_remote_claims(&pool).await.unwrap().is_empty());
    assert!(read_run_by_id(&pool, RUN).await.unwrap().is_none());
    assert_eq!(
        schedule_state(&pool, ".", ROUTINE).await.unwrap(),
        Some(schedule(acp_request.definition_fingerprint(), false))
    );
    let recovered_property = read_run_by_id(&pool, "global-property-run")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered_property.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert_eq!(
        recovered_property.reason_code,
        Some(RoutineRunReasonCode::DispatchFailed)
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM routine_event_queue WHERE queue_key='global-property-queue'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        "failed"
    );
    assert_eq!(fs::read(project.join("tasks/Item.md")).unwrap(), page);
    assert_eq!(
        fs::read(startup.host.config_dir().join(ACCESS_STORE_FILE)).unwrap(),
        access_bytes
    );
    assert_eq!(remote.refs().await, refs);
    remote.assert_no_push();
    startup.assert_no_ordinary_open().await;
    assert!(!startup.lifecycle.has_pending_work());
}
