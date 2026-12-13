use super::*;
const CURRENT_ROUTINE_PORTABLE_ID: &str = "01arz3ndektsv4rrffq69g5faw";
const CURRENT_ACTOR_ID: &str = "01arz3ndektsv4rrffq69g5fav";

use svode_core::routines::{
    model::{
        RoutineAction, RoutineDefinition, RoutineDispatchBlockedCode, RoutineOwnerDescriptor,
        RoutineOwnerInputKind, RoutineOwnerKind, RoutineTrigger,
    },
    parser, service,
    store_state::RoutineStoreState,
};
use svode_runtime::project_runtime::{
    CurrentRoutineAction, CurrentRoutineDispatch, CurrentRoutineDispatchRequest,
    CurrentRoutineFence, CurrentRoutinePreflightError, StartupRecoveryState,
};

fn current_descriptor() -> RoutineOwnerDescriptor {
    RoutineOwnerDescriptor {
        kind: RoutineOwnerKind::Project,
        space_id: "root".into(),
        owner_path: ".".into(),
    }
}

fn current_manual<'a>(
    routine_id: &'a str,
    expected_fingerprint: Option<&'a str>,
) -> CurrentRoutineDispatchRequest<'a> {
    CurrentRoutineDispatchRequest::Manual {
        routine_id,
        expected_fingerprint,
    }
}

async fn current_preflight(
    f: &RecoveryClaimFixture,
    request: CurrentRoutineDispatchRequest<'_>,
) -> Result<CurrentRoutineDispatch, CurrentRoutinePreflightError> {
    f.placement
        .preflight_current_routine(
            &f.host.local_project_address("unopened".into()),
            &current_descriptor(),
            request,
        )
        .await
}

async fn seed_current_fixture(f: &RecoveryClaimFixture) -> (RoutineDefinition, PathBuf, String) {
    use svode_agents::custom::CustomAgentDefinition;
    use svode_core::agent_actors::{ActorBinding, AgentActor};
    use svode_core::default_agent::DefaultAgent;
    use svode_runtime::actors::agent_catalog::{
        CatalogMutation, CompoundCatalogMutation, mutate_catalog_compound,
    };

    let cli = f.placement.git_runtime().require_cli().unwrap();
    for args in [
        vec!["init"],
        vec!["config", "user.name", "Fixture"],
        vec!["config", "user.email", "fixture@example.test"],
        vec!["config", "commit.gpgsign", "false"],
    ] {
        assert_eq!(
            cli.exec_redacted(&f.project, &args)
                .await
                .unwrap()
                .exit_code,
            0
        );
    }
    // A local never-executed custom plan; no real provider/check/install.
    let program = f.config.join("routine-fixture-agent");
    svode_testkit::write_executable(&program, r#"#!/bin/sh
printf 'entered\n' >> "$0.started"
printf '%s\n' "$$" > "$0.pid"
while IFS= read -r line; do
    id=${line#'{"id":'}; id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
        *'"method":"session/new"'*)
            if [ -f "$0.hold-new" ]; then
                printf 'new\n' > "$0.new-waiting"
                i=0
                while [ -f "$0.hold-new" ] && [ "$i" -lt 500 ]; do
                    sleep 0.02; i=$((i+1))
                done
                [ ! -f "$0.hold-new" ] || exit 74
            fi
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"current-fixture-session"}}\n' "$id";;
        *'"method":"session/prompt"'*) if [ -f "$0.write-result" ]; then printf 'Routine result\n' > RoutineResult.md; fi; printf '%s\n' "$line" >> "$0.prompted"
            # Only a test that needs a live publication at the actual
            # provider boundary creates this bounded fixture marker.
            i=0
            while [ -f "$0.hold-prompt" ] && [ "$i" -lt 500 ]; do
                sleep 0.02; i=$((i+1))
            done
            [ ! -f "$0.hold-prompt" ] || exit 73
            mode=end
            if [ -f "$0.terminal-mode" ]; then mode=$(cat "$0.terminal-mode"); fi
            case "$mode" in
                cancelled) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$id";;
                error) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"fixture error"}}\n' "$id";;
                lost) exit 0;;
                *) printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
            esac;;
    esac
done
"#).unwrap();
    let (custom, _) = f
        .placement
        .setup()
        .add_custom_agent(
            CustomAgentDefinition {
                name: "Fixture agent".into(),
                command: program.to_string_lossy().into(),
                args: vec!["acp".into()],
                env: Default::default(),
            },
            false,
        )
        .unwrap();
    f.placement
        .setup()
        .set_default_agent(Some(&DefaultAgent {
            agent: custom.id.agent_id().clone(),
            settings: vec![],
        }))
        .unwrap();
    mutate_catalog_compound(
        &f.project,
        None,
        CompoundCatalogMutation {
            mutation: CatalogMutation::Create(AgentActor {
                id: CURRENT_ACTOR_ID.into(),
                name: "Review".into(),
                description: None,
                binding: ActorBinding::Participant,
            }),
            mode: None,
        },
    )
    .unwrap();
    let definition = RoutineDefinition {
        name: Some("Review".into()),
        description: None,
        enabled: None,
        trigger: RoutineTrigger::Manual,
        action: RoutineAction::RunAgent {
            executor: format!("agent:{CURRENT_ACTOR_ID}"),
        },
        body: "Read current project".into(),
    };
    let path = f.project.join(".routines/review.md");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    let previous = RoutineStoreState::new();
    previous
        .get_or_create(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    previous.close_all().await;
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
    assert!(item.diagnostics.is_empty(), "{:?}", item.diagnostics);
    (definition, program, item.routine_id.unwrap())
}

async fn open_clean_current_fixture(f: &RecoveryClaimFixture) {
    // Explicit fixture preparation, separate from neutral dispatch. The
    // complete startup driver retains the actual claim and existing store.
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    assert!(
        !f.placement
            .projects()
            .index()
            .is_project_open(&f.project)
            .await
    );
    assert!(
        current_preflight(f, current_manual(CURRENT_ROUTINE_PORTABLE_ID, None))
            .await
            .is_err()
    );
    assert!(!f.project.join(".svode/index.db").exists());
    let claim = f.listener.owner().claim_project(&f.project).unwrap();
    f.placement
        .projects()
        .open_claimed_project(&f.placement, &f.project, claim)
        .await
        .unwrap();
    assert!(
        f.placement
            .projects()
            .index()
            .is_project_open(&f.project)
            .await
    );
}

#[tokio::test]
async fn actual_prepared_server_current_routine_neutral_preflight_refuses_without_effects() {
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    // Neither the refusal nor a foreign address may acquire a project.
    assert!(matches!(
        current_preflight(&f, current_manual(CURRENT_ROUTINE_PORTABLE_ID, None)).await,
        Err(CurrentRoutinePreflightError::Admission(RuntimeError::Operation { code, .. }))
            if code == "routine_startup_recovery_fenced"
    ));
    assert!(!f.placement.projects().owns_project(&f.project));
    f.assert_unopened(&f.project).await;
    let (definition, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;

    let owner = service::resolve_owner(
        &f.project,
        &f.project,
        "root",
        ".",
        RoutineOwnerInputKind::RegisteredSpace,
    )
    .unwrap();
    let first = service::discover_owner(&owner)
        .await
        .unwrap()
        .routines
        .remove(0);
    let before = fs::read(f.project.join(".routines/review.md")).unwrap();
    let registry_before = fs::read(registry::file(&f.config)).unwrap();
    let markers_before = f
        .listener
        .owner()
        .routine_discovery_inventory(&f.host)
        .unwrap();
    let work_before = f.lifecycle.status();
    let CurrentRoutineDispatch::Ready(ready) =
        current_preflight(&f, current_manual(&routine_id, Some(&first.fingerprint)))
            .await
            .unwrap()
    else {
        panic!("actual ready current owner");
    };
    assert_eq!(
        ready.address,
        f.host.local_project_address("unopened".into())
    );
    assert_eq!(ready.owner().owner_root, f.project);
    assert_eq!(ready.candidate.definition, definition);
    assert_eq!(ready.fingerprint, first.fingerprint);
    assert_eq!(ready.repository, f.project);
    let ready_database = ready.database_incarnation();
    let CurrentRoutineAction::RunAgent(action) = ready.action else {
        panic!("agent action");
    };
    assert_eq!(action.launch.program, program);
    assert_eq!(action.launch.cwd, f.project);
    assert_eq!(
        action.executor.actor_reference,
        format!("agent:{CURRENT_ACTOR_ID}")
    );
    assert!(!program.with_extension("started").exists());
    assert!(
        ready_database
            == f.placement
                .projects()
                .routines()
                .observe_verified_incarnation(&IndexKey::Root(f.project.clone()), &f.project)
                .await
                .unwrap()
    );

    // The exact placement's Git lock gates definition selection. A caller
    // stalled behind that lock must observe the edit, not a stale candidate.
    let lock = f.placement.git_runtime().get_lock(&f.project).await;
    let guard = lock.lock().await;
    let mut waiting = Box::pin(current_preflight(
        &f,
        current_manual(&routine_id, Some(&first.fingerprint)),
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut waiting)
            .await
            .is_err()
    );
    let mut edited = definition.clone();
    edited.body.push_str(" exact revision");
    fs::write(
        f.project.join(".routines/review.md"),
        parser::serialize_definition(&edited, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    drop(guard);
    assert!(matches!(
        waiting.await.unwrap(),
        CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::FingerprintConflict,
            ..
        }
    ));
    fs::write(f.project.join(".routines/review.md"), &before).unwrap();

    assert!(matches!(
        current_preflight(&f, current_manual(&routine_id, Some("old"))).await.unwrap(),
        CurrentRoutineDispatch::Blocked { code: RoutineDispatchBlockedCode::FingerprintConflict,
            current_fingerprint: Some(fingerprint), .. } if fingerprint == first.fingerprint
    ));
    assert!(matches!(
        current_preflight(
            &f,
            CurrentRoutineDispatchRequest::Scheduled {
                routine_id: &routine_id
            }
        )
        .await
        .unwrap(),
        CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::NonManualTrigger,
            ..
        }
    ));
    let foreign = f.host.local_project_address("absent".into());
    assert!(
        f.placement
            .preflight_current_routine(
                &foreign,
                &current_descriptor(),
                current_manual(&routine_id, None)
            )
            .await
            .is_err()
    );
    assert!(!f.placement.projects().owns_project(&f.replacement));

    // The same actual RepositoryAccessState's local-only mutation
    // authorization reflects a changed remote without a capability probe.
    let cli = f.placement.git_runtime().require_cli().unwrap();
    assert_eq!(
        cli.exec_redacted(
            &f.project,
            &["remote", "add", "origin", "/nonexistent-fixture-remote"]
        )
        .await
        .unwrap()
        .exit_code,
        0
    );
    assert!(matches!(
        current_preflight(&f, current_manual(&routine_id, None))
            .await
            .unwrap(),
        CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::RepositoryAccessDenied,
            ..
        }
    ));
    assert_eq!(
        cli.exec_redacted(&f.project, &["remote", "remove", "origin"])
            .await
            .unwrap()
            .exit_code,
        0
    );
    let agent = f.placement.setup().default_agent().unwrap().unwrap().agent;
    f.placement
        .setup()
        .set_choice(agent.as_str(), false)
        .unwrap();
    assert!(matches!(
        current_preflight(&f, current_manual(&routine_id, None))
            .await
            .unwrap(),
        CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::UnavailableExecutor,
            refusal: Some(_),
            ..
        }
    ));
    f.placement
        .setup()
        .set_choice(agent.as_str(), true)
        .unwrap();

    let routine_path = f.project.join(".routines/review.md");
    fs::remove_file(&routine_path).unwrap();
    assert!(matches!(
        current_preflight(&f, current_manual(&routine_id, Some(&first.fingerprint)))
            .await
            .unwrap(),
        CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::RoutineNotFound,
            ..
        }
    ));
    fs::write(&routine_path, &before).unwrap();
    assert_eq!(fs::read(&routine_path).unwrap(), before);
    let store = f
        .placement
        .projects()
        .routines()
        .hold_verified_discovery_store(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    assert!(!store.has_recovery_blockers().await.unwrap());
    drop(store);
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            == markers_before
    );
    assert_eq!(f.lifecycle.status(), work_before);
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    assert!(!program.with_extension("started").exists());

    // A current-looking durable row without any retained original
    // protected Work is not sufficient evidence of a live execution.
    // Fixture-write using the same core owner; preflight still only reads.
    {
        use svode_core::routines::{
            model::{
                RoutineExecutionAgent, RoutineExecutionOwner, RoutineExecutionTrigger,
                RoutineRunAdmission, RoutineRunInitiator,
            },
            operational::{
                NewAdmittedRoutineRun, RoutineRunAdmitResult, admit_run, latest_run_record,
                read_run_by_id,
            },
        };
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        assert!(
            latest_run_record(&pool, ".", &routine_id)
                .await
                .unwrap()
                .is_none()
        );
        let admission = RoutineRunAdmission {
            project_id: "unopened".into(),
            owner: current_descriptor(),
            executor: RoutineExecutionAgent::Agent {
                actor_id: format!("agent:{CURRENT_ACTOR_ID}"),
                agent: Some(agent.as_str().into()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: f.host.identity().owner(),
            },
            runtime: RoutineExecutionOwner {
                machine_id: f.host.identity().machine.id,
                instance_id: f.host.identity().instance_id,
            },
            manual_request: None,
            boot_witness: None,
            execution_scope_id: None,
            property_owner_boot_witness: None,
        };
        let RoutineRunAdmitResult::Admitted(row) = admit_run(
            &pool,
            NewAdmittedRoutineRun {
                routine_run_id: "unproven-current",
                routine_id: &routine_id,
                definition_fingerprint: &first.execution_fingerprint,
                definition: &definition,
                admission: &admission,
                operation_key: None,
                launch_id: Some("unproven-current-launch"),
                accepted_at: "2026-12-08T00:00:00Z".parse().unwrap(),
            },
        )
        .await
        .unwrap() else {
            panic!("fixture unknown current-looking row");
        };
        assert!(matches!(
            current_preflight(&f, current_manual(&routine_id, None))
                .await
                .unwrap(),
            CurrentRoutineDispatch::Fenced(CurrentRoutineFence::Unknown)
        ));
        assert_eq!(
            read_run_by_id(&pool, "unproven-current").await.unwrap(),
            Some(row)
        );
        assert_eq!(f.lifecycle.status(), work_before);
        assert!(
            f.listener
                .owner()
                .routine_discovery_inventory(&f.host)
                .unwrap()
                == markers_before
        );
    }

    // Same logical registration now points elsewhere. No stale clean
    // report, old settings or previous ready plan is authority to acquire it.
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    assert!(matches!(
        current_preflight(&f, current_manual(&routine_id, None)).await,
        Err(CurrentRoutinePreflightError::Admission(RuntimeError::Operation { code, .. }))
            if code == "routine_startup_recovery_fenced"
    ));
    assert!(!f.placement.projects().owns_project(&f.replacement));
    assert!(!database_path(&f.replacement).exists());
    assert!(!f.replacement.join(".svode/index.db").exists());
    assert_eq!(f.lifecycle.status(), work_before);
}

#[tokio::test]
async fn actual_prepared_server_current_routine_distinguishes_live_and_retained_terminal() {
    use svode_core::routines::{
        boot_witness::RoutineBootScope,
        model::{
            RoutineExecutionAgent, RoutineExecutionOwner, RoutineExecutionTrigger,
            RoutineRunAdmission, RoutineRunInitiator,
        },
        operational::NewAdmittedRoutineRun,
    };
    use svode_runtime::routine_execution::boot_witness::{
        PreparedLocalRoutineExecution, PreparedManualAdmissionResult,
    };
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    let CurrentRoutineDispatch::Ready(ready) =
        current_preflight(&f, current_manual(&routine_id, None))
            .await
            .unwrap()
    else {
        panic!("actual ready");
    };
    let descriptor = ready.owner().descriptor.clone();
    let CurrentRoutineAction::RunAgent(action) = ready.action else {
        panic!("agent action");
    };
    let address = ready.address;
    let owner = f.listener.owner();
    let lease = owner.claim_project(&f.project).unwrap();
    let runtime = RoutineExecutionOwner {
        machine_id: address.machine_id,
        instance_id: f.host.identity().instance_id,
    };
    let scope = RoutineBootScope {
        runtime,
        project_id: address.project_id.clone(),
        owner: descriptor,
        routine_id: routine_id.clone(),
        routine_run_id: "current-real".into(),
        launch_id: "current-real-launch".into(),
    };
    let admission = RoutineRunAdmission {
        project_id: scope.project_id.clone(),
        owner: scope.owner.clone(),
        executor: RoutineExecutionAgent::Agent {
            actor_id: action.executor.actor_reference.clone(),
            agent: Some(action.executor.agent.as_str().into()),
        },
        trigger: RoutineExecutionTrigger::Manual,
        initiator: RoutineRunInitiator::Explicit {
            caller: f.host.identity().owner(),
        },
        runtime,
        manual_request: None,
        boot_witness: None,
        execution_scope_id: None,
        property_owner_boot_witness: None,
    };
    let work = f
        .lifecycle
        .admit_in_project(
            Work::AgentTurn {
                agent: action.launch.agent.clone(),
                session: None,
                cwd: f.project.clone(),
            },
            Some(address),
        )
        .unwrap();
    // A real fixture admission through the existing native marker/row
    // owner. The neutral reader itself does not create this Work or row.
    let PreparedManualAdmissionResult::Admitted(admitted) =
        PreparedLocalRoutineExecution::prepare(&f.host, owner, &lease, scope.clone())
            .unwrap()
            .admit_manual(
                &f.host,
                owner,
                &lease,
                f.placement.projects(),
                &f.lifecycle,
                &work,
                NewAdmittedRoutineRun {
                    routine_run_id: &scope.routine_run_id,
                    routine_id: &scope.routine_id,
                    definition_fingerprint: &ready.candidate.execution_fingerprint,
                    definition: &ready.candidate.definition,
                    admission: &admission,
                    operation_key: None,
                    launch_id: Some(&scope.launch_id),
                    accepted_at: "2026-12-08T00:00:00Z".parse().unwrap(),
                },
            )
            .await
            .unwrap()
    else {
        panic!("fixture real admission");
    };
    let row = admitted.record().clone();
    let original_work = f.lifecycle.status().work;
    let markers = owner.routine_discovery_inventory(&f.host).unwrap();
    // The same actual protected topology owner must not consume an
    // admitted original mark when an unrelated project is created.
    // The marked root itself remains unavailable for source-changing
    // operations, without clearing its live Work or rewriting its row.
    let access = ProjectAccess::new(f.placement.clone(), owner.clone());
    assert!(access.open_folder(f.project.clone()).await.is_err());
    let unrelated = f.project.parent().unwrap().join("unrelated-while-marked");
    let created = access
        .create_project("Unrelated".into(), "".into(), None, unrelated.clone())
        .await
        .unwrap();
    assert!(database_path(&unrelated).exists());
    let unrelated_address = f.host.local_project_address(created.id);
    let probe = f
        .lifecycle
        .admit(Work::Operation {
            operation: "fixture_readback".into(),
            address: RequestAddress::Project {
                project: unrelated_address,
            },
        })
        .unwrap();
    drop(probe);
    let after_admit = f.lifecycle.status();
    assert_eq!(after_admit.work, original_work);
    assert!(owner.routine_discovery_inventory(&f.host).unwrap() == markers);
    assert!(matches!(
        current_preflight(&f, current_manual(&routine_id, None)).await.unwrap(),
        CurrentRoutineDispatch::AlreadyRunning(record) if *record == row
    ));
    assert_eq!(after_admit, f.lifecycle.status());
    assert!(owner.routine_discovery_inventory(&f.host).unwrap() == markers);
    assert!(!program.with_extension("started").exists());

    // Native Linux process-scope setup needs a live ordinary systemd user
    // manager; this cross-platform fixture covers pre-launch live there.
    #[cfg(target_os = "macos")]
    {
        use svode_agents::{LaunchValues, prompt::PromptPart};
        use svode_core::routines::{
            model::RoutineRunTerminalStatus,
            operational::{RoutineRunChangeResult, read_run_by_id},
        };
        let mut started = admitted
            .start(
                &f.host,
                owner,
                &lease,
                f.placement.projects(),
                &f.lifecycle,
                &work,
                f.placement.agents(),
                action.launch,
                &LaunchValues::default(),
            )
            .await
            .unwrap();
        started
            .accept_prompt(
                &f.host,
                owner,
                &lease,
                f.placement.projects(),
                &[PromptPart::text("fixture")],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            started
                .observe_terminal(&f.host, owner, &lease, f.placement.projects())
                .await
                .unwrap(),
            Some(RoutineRunChangeResult::Applied)
        );
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        let terminal = read_run_by_id(&pool, &scope.routine_run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            terminal.terminal_status,
            Some(RoutineRunTerminalStatus::Done)
        );
        assert!(terminal.scope_cessation_at.is_none());
        let terminal_work = f.lifecycle.status();
        assert!(matches!(
            current_preflight(&f, current_manual(&routine_id, None)).await.unwrap(),
            CurrentRoutineDispatch::Fenced(CurrentRoutineFence::RetainedExecution(record)) if *record == terminal
        ));
        let (_client, _accepted, caller) = accepted_manual_fixture_caller(&f).await;
        assert!(matches!(
            actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                .await.unwrap(),
            svode_runtime::project_runtime::PreparedCurrentManualDispatch::NotReady(
                CurrentRoutineDispatch::Fenced(CurrentRoutineFence::RetainedExecution(row))
            ) if *row == terminal
        ));
        assert_eq!(terminal_work, f.lifecycle.status());
        assert!(owner.routine_discovery_inventory(&f.host).unwrap() == markers);
        assert_eq!(
            read_run_by_id(&pool, &scope.routine_run_id).await.unwrap(),
            Some(terminal)
        );
        f.placement
            .agents()
            .runtime()
            .close_connection(started.connection().connection())
            .await
            .unwrap();
        drop(started);
    }
    // No successful release, work creation or ordinary terminal rewrite
    // is inferred from neutral observations. This isolated fixture ends.
    drop(work);
}

#[tokio::test]
async fn actual_prepared_server_current_routine_pending_intent_is_not_live_and_cannot_replay() {
    use svode_core::git::access::RoutineClaimAttempt;
    use svode_core::routines::{
        automatic_admission::{
            AutomaticAdmission, AutomaticCoordination, PrepareRemoteResult, pending_remote_claims,
            prepare_remote_automatic,
        },
        model::{
            MissedRuns, RoutineExecutionAgent, RoutineExecutionOwner, RoutineExecutionTrigger,
            RoutineRunAdmission, RoutineRunInitiator, RoutineTimeBasis,
        },
        operational::{
            NewAdmittedRoutineRun, RoutineScheduleState, read_run_by_id, schedule_state,
            write_schedule_state,
        },
    };
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
    definition.enabled = Some(true);
    definition.trigger = RoutineTrigger::Schedule {
        cron: "0 9 * * *".into(),
        time_basis: RoutineTimeBasis::Local,
        missed_runs: MissedRuns::RunOnce,
    };
    fs::write(
        f.project.join(".routines/review.md"),
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    open_clean_current_fixture(&f).await;
    let scheduled = || CurrentRoutineDispatchRequest::Scheduled {
        routine_id: &routine_id,
    };
    let CurrentRoutineDispatch::Ready(ready) = current_preflight(&f, scheduled()).await.unwrap()
    else {
        panic!("actual ready scheduled candidate");
    };
    let CurrentRoutineAction::RunAgent(action) = ready.action else {
        panic!("agent action");
    };
    let fingerprint = ready.candidate.execution_fingerprint;
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let expected = RoutineScheduleState {
        definition_fingerprint: fingerprint.clone(),
        checkpoint_at: "2026-12-08T08:58:00Z".into(),
        next_run_at: "2026-12-08T09:00:00Z".into(),
    };
    let next = RoutineScheduleState {
        definition_fingerprint: fingerprint.clone(),
        checkpoint_at: "2026-12-08T09:01:00Z".into(),
        next_run_at: "2026-12-09T09:00:00Z".into(),
    };
    write_schedule_state(
        &pool,
        ".",
        &routine_id,
        &fingerprint,
        &expected.checkpoint_at,
        &expected.next_run_at,
    )
    .await
    .unwrap();
    let admission = RoutineRunAdmission {
        project_id: ready.address.project_id.clone(),
        owner: current_descriptor(),
        executor: RoutineExecutionAgent::Agent {
            actor_id: action.executor.actor_reference,
            agent: Some(action.executor.agent.as_str().into()),
        },
        trigger: RoutineExecutionTrigger::Schedule {
            nominal_civil_time: "2026-12-08T09:00".into(),
            due_at: expected.next_run_at.clone(),
        },
        initiator: RoutineRunInitiator::Automatic {
            participant_id: f.host.identity().owner().participant_id,
        },
        runtime: RoutineExecutionOwner {
            machine_id: ready.address.machine_id,
            instance_id: f.host.identity().instance_id,
        },
        manual_request: None,
        boot_witness: None,
        execution_scope_id: None,
        property_owner_boot_witness: None,
    };
    // Seed the existing prepared remote journal through its real store
    // owner, no remote contact, CAS, provider or execution permission.
    let request = AutomaticAdmission::new(
        &ready.access.repository_id,
        AutomaticCoordination::Schedule {
            expected: expected.clone(),
            next,
            discarded: None,
        },
        NewAdmittedRoutineRun {
            routine_run_id: "current-pending",
            routine_id: &routine_id,
            definition_fingerprint: &fingerprint,
            definition: &definition,
            admission: &admission,
            operation_key: None,
            launch_id: Some("current-pending-launch"),
            accepted_at: "2026-12-08T09:01:00Z".parse().unwrap(),
        },
    )
    .unwrap();
    let attempt: RoutineClaimAttempt = serde_json::from_value(json!({
        "repository_id": request.repository_id(), "routine_id": request.routine_id(),
        "payload": {
            "run_key": request.run_key(), "definition_hash": request.definition_fingerprint(),
            "claimed_by": "fixture", "claimed_at": 1796720460,
            "attempt_id": "91d8403a-c50f-4d58-9961-f63adc5de461"
        }
    }))
    .unwrap();
    assert!(matches!(
        prepare_remote_automatic(&pool, &request, &attempt)
            .await
            .unwrap(),
        PrepareRemoteResult::Prepared
    ));
    let pending = pending_remote_claims(&pool).await.unwrap();
    let work_before = f.lifecycle.status();
    let marker_before = f
        .listener
        .owner()
        .routine_discovery_inventory(&f.host)
        .unwrap();
    for request in [scheduled(), current_manual(&routine_id, None)] {
        assert!(matches!(
            current_preflight(&f, request).await.unwrap(),
            CurrentRoutineDispatch::Fenced(CurrentRoutineFence::PendingAutomaticIntent)
        ));
    }
    let (_client, _accepted, caller) = accepted_manual_fixture_caller(&f).await;
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap(),
        svode_runtime::project_runtime::PreparedCurrentManualDispatch::NotReady(
            CurrentRoutineDispatch::Fenced(CurrentRoutineFence::PendingAutomaticIntent)
        )
    ));
    assert_eq!(f.lifecycle.status(), work_before);
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            == marker_before
    );
    let current_pending = pending_remote_claims(&pool).await.unwrap();
    assert_eq!(current_pending.len(), pending.len());
    assert_eq!(current_pending[0].candidate, pending[0].candidate);
    assert_eq!(current_pending[0].owner, pending[0].owner);
    assert_eq!(
        current_pending[0].may_have_submitted,
        pending[0].may_have_submitted
    );
    assert!(
        read_run_by_id(&pool, "current-pending")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        schedule_state(&pool, ".", &routine_id).await.unwrap(),
        Some(expected)
    );
    assert!(!program.with_extension("started").exists());
}

#[tokio::test]
async fn actual_prepared_server_current_routine_collection_event_selection_is_neutral() {
    use svode_core::routines::{
        model::{CollectionEvent, RoutineActionTarget},
        observation::{CollectionEventPayload, IndexedItemSnapshot},
        operational::QueuedRoutineEvent,
    };
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, _) = seed_current_fixture(&f).await;
    let tasks = f.project.join("tasks");
    let item = tasks.join("item.md");
    let routines = tasks.join(".routines");
    fs::create_dir_all(&routines).unwrap();
    fs::write(
        tasks.join("schema.yaml"),
        "columns:\n  - { name: reviewed, type: boolean }\nviews: []\n",
    )
    .unwrap();
    let before = b"---\ntitle: Item\nreviewed: false\n---\n";
    fs::write(&item, before).unwrap();
    let definition = RoutineDefinition {
        name: Some("Review item".into()),
        description: None,
        enabled: Some(true),
        trigger: RoutineTrigger::Event {
            event: CollectionEvent::ItemCreated,
            match_: None,
        },
        action: RoutineAction::UpdateProperties {
            target: RoutineActionTarget::TriggerItem,
            set: [("reviewed".into(), json!(true))].into(),
        },
        body: String::new(),
    };
    let path = routines.join("review-item.md");
    fs::write(
        &path,
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    open_clean_current_fixture(&f).await;
    let descriptor = RoutineOwnerDescriptor {
        kind: RoutineOwnerKind::Collection,
        space_id: "root".into(),
        owner_path: "tasks".into(),
    };
    let address = f.host.local_project_address("unopened".into());
    let observed = IndexedItemSnapshot {
        repository_path: f.project.to_string_lossy().into_owned(),
        collection_path: "tasks".into(),
        item_path: "tasks/item.md".into(),
        title: "Item".into(),
        fields: [("reviewed".into(), json!(false))].into(),
        created: "2026-12-08T09:00:00Z".into(),
        updated: "2026-12-08T09:00:00Z".into(),
    };
    let payload = CollectionEventPayload {
        repository_path: observed.repository_path.clone(),
        collection_path: observed.collection_path.clone(),
        item_path: observed.item_path.clone(),
        event_type: CollectionEvent::ItemCreated.as_str().into(),
        property_key: None,
        old_value: None,
        new_value: None,
        old_item: None,
        new_item: Some(observed),
        observed_at: "2026-12-08T09:00:01Z".into(),
        source_kind: "watcher".into(),
        origin: None,
        routine_run_id: None,
        lineage_depth: 0,
        execution_run_id: None,
    };
    let owner = service::resolve_owner(
        &f.project,
        &f.project,
        "root",
        "tasks",
        RoutineOwnerInputKind::CollectionDirectory,
    )
    .unwrap();
    let first = service::discover_owner(&owner)
        .await
        .unwrap()
        .routines
        .remove(0);
    assert!(first.diagnostics.is_empty(), "{:?}", first.diagnostics);
    let routine_id = first.routine_id.unwrap();
    let mut event = QueuedRoutineEvent {
        queue_key: "fixture-queue".into(),
        event_key: "fixture-event".into(),
        owner_path: "tasks".into(),
        routine_id: routine_id.clone(),
        definition_fingerprint: first.execution_fingerprint,
        payload_json: serde_json::to_string(&payload).unwrap(),
    };
    let work = f.lifecycle.status();
    let markers = f
        .listener
        .owner()
        .routine_discovery_inventory(&f.host)
        .unwrap();
    assert!(matches!(
        f.placement
            .preflight_current_routine(&address, &descriptor, current_manual(&routine_id, None))
            .await
            .unwrap(),
        CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::NonManualTrigger,
            ..
        }
    ));
    let CurrentRoutineDispatch::Ready(ready) = f
        .placement
        .preflight_current_routine(
            &address,
            &descriptor,
            CurrentRoutineDispatchRequest::Event(&event),
        )
        .await
        .unwrap()
    else {
        panic!("eligible concrete property event");
    };
    assert_eq!(ready.owner().owner_root, tasks);
    assert!(
        matches!(ready.action, CurrentRoutineAction::UpdateProperties { mutation_paths } if mutation_paths == [item.clone()])
    );
    event.definition_fingerprint = "obsolete".into();
    assert!(matches!(
        f.placement
            .preflight_current_routine(
                &address,
                &descriptor,
                CurrentRoutineDispatchRequest::Event(&event)
            )
            .await
            .unwrap(),
        CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::InvalidRoutine,
            ..
        }
    ));
    assert_eq!(fs::read(item).unwrap(), before.to_vec());
    assert_eq!(f.lifecycle.status(), work);
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            == markers
    );
    assert!(!program.with_extension("started").exists());
}

async fn automatic_intent(
    f: &RecoveryClaimFixture,
    descriptor: &RoutineOwnerDescriptor,
    request: svode_runtime::project_runtime::CurrentAutomaticRoutineRequest<'_>,
) -> Result<
    svode_runtime::project_runtime::PreparedCurrentAutomaticDispatch,
    CurrentRoutinePreflightError,
> {
    f.placement
        .prepare_current_automatic_intent(
            &f.host.local_project_address("unopened".into()),
            descriptor,
            request,
        )
        .await
}

#[tokio::test]
async fn actual_prepared_server_automatic_schedule_intent_is_current_and_neutral() {
    use svode_core::{
        git::access::{ACCESS_STORE_FILE, RepositoryAccessStatus},
        routines::{
            authority,
            automatic_admission::{
                AutomaticCoordination, PrepareRemoteResult, pending_remote_claims,
                prepare_remote_automatic,
            },
            model::{
                MissedRuns, RoutineExecutionAgent, RoutineExecutionTrigger, RoutineRunInitiator,
                RoutineTimeBasis,
            },
            operational::{
                RoutineScheduleState, latest_run_record, read_run_by_id, schedule_state,
                write_schedule_state,
            },
        },
    };
    use svode_runtime::project_runtime::{
        CurrentAutomaticRoutineRequest as Request, PreparedCurrentAutomaticDispatch as Result,
    };
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
    definition.enabled = Some(true);
    definition.trigger = RoutineTrigger::Schedule {
        cron: "0 0 * * *".into(),
        time_basis: RoutineTimeBasis::Fixed {
            timezone: "UTC".into(),
        },
        missed_runs: MissedRuns::RunOnce,
    };
    let path = f.project.join(".routines/review.md");
    let serialized =
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap();
    fs::write(&path, &serialized).unwrap();
    let descriptor = current_descriptor();
    let scheduled = || Request::Scheduled {
        routine_id: &routine_id,
    };
    assert!(
        automatic_intent(&f, &descriptor, scheduled())
            .await
            .is_err()
    );
    open_clean_current_fixture(&f).await;
    let owner = service::resolve_owner(
        &f.project,
        &f.project,
        "root",
        ".",
        RoutineOwnerInputKind::RegisteredSpace,
    )
    .unwrap();
    let catalog = service::discover_owner(&owner).await.unwrap();
    let fingerprint = catalog.routines[0].execution_fingerprint.clone();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&owner.index_key, &f.project)
        .await
        .unwrap();
    let work = f.lifecycle.status();
    let markers = f
        .listener
        .owner()
        .routine_discovery_inventory(&f.host)
        .unwrap();
    let registry_before = fs::read(registry::file(&f.config)).unwrap();
    // Missing baseline must not become a baseline.
    assert!(matches!(
        automatic_intent(&f, &descriptor, scheduled())
            .await
            .unwrap(),
        Result::NotReady(_)
    ));
    authority::set_key(&f.project, &owner.identity(), true).unwrap();
    assert!(matches!(
        automatic_intent(&f, &descriptor, scheduled())
            .await
            .unwrap(),
        Result::NotReady(_)
    ));
    assert!(
        schedule_state(&pool, ".", &routine_id)
            .await
            .unwrap()
            .is_none()
    );
    let expected = RoutineScheduleState {
        definition_fingerprint: fingerprint.clone(),
        checkpoint_at: "2025-01-01T23:59:00Z".into(),
        next_run_at: "2025-01-02T00:00:00Z".into(),
    };
    let write = |state: &RoutineScheduleState| {
        let state = state.clone();
        let pool = &pool;
        let routine_id = &routine_id;
        async move {
            write_schedule_state(
                pool,
                ".",
                routine_id,
                &state.definition_fingerprint,
                &state.checkpoint_at,
                &state.next_run_at,
            )
            .await
            .unwrap();
        }
    };
    write(&expected).await;
    // The selected catalog is real; consent denial cannot advance its row.
    authority::set_key(&f.project, &owner.identity(), false).unwrap();
    assert!(matches!(
        automatic_intent(&f, &descriptor, scheduled())
            .await
            .unwrap(),
        Result::NotReady(_)
    ));
    assert_eq!(
        schedule_state(&pool, ".", &routine_id).await.unwrap(),
        Some(expected.clone())
    );
    authority::set_key(&f.project, &owner.identity(), true).unwrap();
    let mut stale = expected.clone();
    stale.definition_fingerprint = "obsolete".into();
    write(&stale).await;
    assert!(matches!(
        automatic_intent(&f, &descriptor, scheduled())
            .await
            .unwrap(),
        Result::NotReady(_)
    ));
    assert_eq!(
        schedule_state(&pool, ".", &routine_id).await.unwrap(),
        Some(stale)
    );
    write(&expected).await;
    let Result::Intent(local) = automatic_intent(&f, &descriptor, scheduled())
        .await
        .unwrap()
    else {
        panic!("actual due local automatic intent");
    };
    let local_admission = local.admission_intent();
    let run = local_admission.run().unwrap();
    assert_eq!(run.definition, &definition);
    assert_eq!(run.definition_fingerprint, fingerprint);
    assert_eq!(run.admission.owner, descriptor);
    assert_eq!(
        run.admission.runtime.machine_id,
        f.host.identity().machine.id
    );
    assert_eq!(
        run.admission.runtime.instance_id,
        f.host.identity().instance_id
    );
    assert_eq!(
        run.admission.initiator,
        RoutineRunInitiator::Automatic {
            participant_id: f.host.identity().owner().participant_id
        }
    );
    assert!(
        matches!(run.admission.executor, RoutineExecutionAgent::Agent { ref actor_id, .. } if actor_id == &format!("agent:{CURRENT_ACTOR_ID}"))
    );
    assert!(matches!(
        run.admission.trigger,
        RoutineExecutionTrigger::Schedule { .. }
    ));
    assert!(run.operation_key.is_none());
    assert!(run.admission.boot_witness.is_none());
    assert!(run.admission.execution_scope_id.is_none());
    assert_eq!(local.ready().access.status, RepositoryAccessStatus::Local);
    assert!(
        matches!(&local.ready().action, CurrentRoutineAction::RunAgent(ready) if ready.launch.cwd == f.project && ready.launch.program == program)
    );
    let AutomaticCoordination::Schedule {
        expected: selected,
        next,
        ..
    } = local_admission.coordination()
    else {
        panic!("exact saved schedule");
    };
    assert_eq!(selected, &expected);
    assert_ne!(next, selected);
    assert_eq!(
        schedule_state(&pool, ".", &routine_id).await.unwrap(),
        Some(expected.clone())
    );
    assert!(
        read_run_by_id(&pool, run.routine_run_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(pending_remote_claims(&pool).await.unwrap().is_empty());
    write(next).await;
    assert!(matches!(
        automatic_intent(&f, &descriptor, scheduled())
            .await
            .unwrap(),
        Result::NotReady(_)
    ));
    assert_eq!(
        schedule_state(&pool, ".", &routine_id).await.unwrap(),
        Some(next.clone())
    );
    write(&expected).await;
    let mut disabled = definition.clone();
    disabled.enabled = Some(false);
    fs::write(
        &path,
        parser::serialize_definition(&disabled, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        automatic_intent(&f, &descriptor, scheduled())
            .await
            .unwrap(),
        Result::NotReady(_)
    ));
    fs::write(&path, &serialized).unwrap();

    // Real local Git remote configuration; Unknown must not silently admit
    // as local. Writable evidence is seeded separately, never by selection.
    let cli = f.placement.git_runtime().require_cli().unwrap();
    let bare = f.config.join("routine-remote.git");
    fs::create_dir_all(&bare).unwrap();
    assert_eq!(
        cli.exec_redacted(&bare, &["init", "--bare"])
            .await
            .unwrap()
            .exit_code,
        0
    );
    assert_eq!(
        cli.exec_redacted(
            &f.project,
            &["remote", "add", "origin", bare.to_str().unwrap()]
        )
        .await
        .unwrap()
        .exit_code,
        0
    );
    assert!(matches!(
        automatic_intent(&f, &descriptor, scheduled())
            .await
            .unwrap(),
        Result::NotReady(CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::RepositoryAccessDenied,
            ..
        })
    ));
    // Establish genuine successful write evidence on this isolated bare
    // fixture remote. No selector call performs this write or a claim.
    for args in [
        vec!["add", ".routines/review.md"],
        vec!["commit", "-m", "Fixture routine"],
        vec!["push", "origin", "HEAD:refs/heads/fixture"],
    ] {
        assert_eq!(
            cli.exec_redacted(&f.project, &args)
                .await
                .unwrap()
                .exit_code,
            0
        );
    }
    let writable = f
        .placement
        .actor_access()
        .record_writable_evidence(&cli, &f.project, &f.config.join(ACCESS_STORE_FILE))
        .await
        .unwrap();
    assert_eq!(writable.status, RepositoryAccessStatus::Writable);
    let refs_before = cli.exec_redacted(&bare, &["for-each-ref"]).await.unwrap();
    let Result::Intent(remote) = automatic_intent(&f, &descriptor, scheduled())
        .await
        .unwrap()
    else {
        panic!("actual writable remote automatic intent");
    };
    assert_eq!(remote.ready().access, writable);
    assert_ne!(
        remote.admission_intent().repository_id(),
        local_admission.repository_id()
    );
    assert_ne!(
        remote.admission_intent().run_key(),
        local_admission.run_key()
    );
    assert!(
        read_run_by_id(
            &pool,
            remote.admission_intent().run().unwrap().routine_run_id
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(pending_remote_claims(&pool).await.unwrap().is_empty());
    assert_eq!(
        cli.exec_redacted(&bare, &["for-each-ref"])
            .await
            .unwrap()
            .stdout,
        refs_before.stdout
    );
    assert_eq!(
        schedule_state(&pool, ".", &routine_id).await.unwrap(),
        Some(expected.clone())
    );

    // An existing pending automatic intent is the original durable
    // blocker, not a reason to choose another winner. Seed it explicitly
    // through the existing fixture writer; there is still no remote CAS.
    let selected = remote.admission_intent();
    let candidate = f
        .placement
        .actor_access()
        .prepare_routine_claim(
            &cli,
            &f.project,
            &f.config.join(ACCESS_STORE_FILE),
            &writable,
            selected.routine_id(),
            selected.run_key(),
            selected.definition_fingerprint(),
            selected.run().unwrap().accepted_at.timestamp(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        prepare_remote_automatic(&pool, selected, &candidate)
            .await
            .unwrap(),
        PrepareRemoteResult::Prepared
    ));
    let pending = pending_remote_claims(&pool).await.unwrap();
    assert!(matches!(
        automatic_intent(&f, &descriptor, scheduled())
            .await
            .unwrap(),
        Result::NotReady(CurrentRoutineDispatch::Fenced(
            CurrentRoutineFence::PendingAutomaticIntent
        ))
    ));
    let observed_pending = pending_remote_claims(&pool).await.unwrap();
    assert_eq!(observed_pending.len(), pending.len());
    assert_eq!(observed_pending[0].candidate, pending[0].candidate);
    assert_eq!(
        observed_pending[0].may_have_submitted,
        pending[0].may_have_submitted
    );
    assert_eq!(
        cli.exec_redacted(&bare, &["for-each-ref"])
            .await
            .unwrap()
            .stdout,
        refs_before.stdout
    );

    // The actual retained source cannot be substituted while the Git lock
    // is awaited. Neither a new source nor a stale attempt is admitted.
    let lock = f.placement.git_runtime().get_lock(&f.project).await;
    let guard = lock.lock().await;
    let mut waiting = Box::pin(automatic_intent(&f, &descriptor, scheduled()));
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut waiting)
            .await
            .is_err()
    );
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    drop(guard);
    assert!(waiting.await.is_err());
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.project, &f.alias).unwrap();
    assert_eq!(fs::read(&path).unwrap(), serialized.as_bytes());
    assert_eq!(f.lifecycle.status(), work);
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            == markers
    );
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    assert!(!program.with_extension("started").exists());
    assert!(
        latest_run_record(&pool, ".", &routine_id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        schedule_state(&pool, ".", &routine_id).await.unwrap(),
        Some(expected)
    );
}

#[tokio::test]
async fn actual_prepared_server_automatic_event_intent_uses_the_real_pending_head() {
    use svode_core::routines::{
        authority,
        automatic_admission::{AutomaticCoordination, pending_remote_claims},
        model::{
            CollectionEvent, CollectionEventOrigin, RoutineActionTarget, RoutineExecutionAgent,
            RoutineExecutionTrigger,
        },
        observation::{IndexedItemSnapshot, queue_collection_events},
        operational::{
            finish_event, latest_run_record, next_pending_event, replace_catalog_snapshot,
        },
    };
    use svode_runtime::project_runtime::{
        CurrentAutomaticRoutineRequest as Request, PreparedCurrentAutomaticDispatch as Result,
    };
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, _) = seed_current_fixture(&f).await;
    let tasks = f.project.join("tasks");
    let item = tasks.join("item.md");
    let routines = tasks.join(".routines");
    fs::create_dir_all(&routines).unwrap();
    fs::write(
        tasks.join("schema.yaml"),
        "columns:\n  - { name: reviewed, type: boolean }\nviews: []\n",
    )
    .unwrap();
    let before = b"---\ntitle: Item\nreviewed: false\n---\n";
    fs::write(&item, before).unwrap();
    let definition = RoutineDefinition {
        name: Some("Review item".into()),
        description: None,
        enabled: Some(true),
        trigger: RoutineTrigger::Event {
            event: CollectionEvent::ItemCreated,
            match_: None,
        },
        action: RoutineAction::UpdateProperties {
            target: RoutineActionTarget::TriggerItem,
            set: [("reviewed".into(), json!(true))].into(),
        },
        body: String::new(),
    };
    let path = routines.join("review-item.md");
    let serialized =
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap();
    fs::write(&path, &serialized).unwrap();
    open_clean_current_fixture(&f).await;
    let owner = service::resolve_owner(
        &f.project,
        &f.project,
        "root",
        "tasks",
        RoutineOwnerInputKind::CollectionDirectory,
    )
    .unwrap();
    let descriptor = owner.descriptor.clone();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&owner.index_key, &f.project)
        .await
        .unwrap();
    let catalog = service::discover_owner(&owner).await.unwrap();
    let routine_id = catalog.routines[0].routine_id.clone().unwrap();
    replace_catalog_snapshot(&pool, &catalog).await.unwrap();
    authority::set_key(&f.project, &owner.identity(), true).unwrap();
    // Use the existing observation owner to produce the actual durable
    // pending event, not the old neutral compatibility request's payload.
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
    assert_eq!(
        queue_collection_events(
            &mut tx,
            &f.project,
            None,
            Some(&observed),
            true,
            &CollectionEventOrigin::watcher()
        )
        .await
        .unwrap(),
        1
    );
    tx.commit().await.unwrap();
    let event = next_pending_event(&pool, "tasks").await.unwrap().unwrap();
    let request = || Request::Event {
        queue_key: &event.queue_key,
    };
    let work = f.lifecycle.status();
    let markers = f
        .listener
        .owner()
        .routine_discovery_inventory(&f.host)
        .unwrap();
    assert!(matches!(
        automatic_intent(
            &f,
            &descriptor,
            Request::Event {
                queue_key: "invented"
            }
        )
        .await
        .unwrap(),
        Result::NotReady(_)
    ));
    assert!(matches!(
        automatic_intent(&f, &current_descriptor(), request())
            .await
            .unwrap(),
        Result::NotReady(_)
    ));
    authority::set_key(&f.project, &owner.identity(), false).unwrap();
    assert!(matches!(
        automatic_intent(&f, &descriptor, request()).await.unwrap(),
        Result::NotReady(_)
    ));
    authority::set_key(&f.project, &owner.identity(), true).unwrap();
    let Result::Intent(intent) = automatic_intent(&f, &descriptor, request()).await.unwrap() else {
        panic!("actual pending property event");
    };
    assert!(matches!(
        f.placement
            .prepare_current_automatic_acp_dispatch(
                &f.host.local_project_address("unopened".into()),
                &descriptor,
                request(),
            )
            .await
            .unwrap(),
        svode_runtime::project_runtime::PreparedCurrentAutomaticAcpDispatch::NotReady(
            CurrentRoutineDispatch::Blocked {
                code: RoutineDispatchBlockedCode::UnsupportedAction,
                ..
            }
        )
    ));
    assert_eq!(f.lifecycle.status(), work);
    assert!(!program.with_extension("started").exists());
    assert_eq!(intent.event(), Some(&event));
    assert_eq!(
        intent.admission_intent().coordination(),
        &AutomaticCoordination::Event {
            queue_key: event.queue_key.clone(),
            event_key: event.event_key.clone()
        }
    );
    let run = intent.admission_intent().run().unwrap();
    assert_eq!(run.admission.executor, RoutineExecutionAgent::Runtime);
    assert_eq!(
        run.admission.trigger,
        RoutineExecutionTrigger::Event {
            event: CollectionEvent::ItemCreated,
            entry_path: observed.item_path.clone()
        }
    );
    assert_eq!(run.definition_fingerprint, event.definition_fingerprint);
    assert!(run.launch_id.is_none());
    assert!(
        matches!(&intent.ready().action, CurrentRoutineAction::UpdateProperties { mutation_paths } if mutation_paths.as_slice() == std::slice::from_ref(&item))
    );
    assert_eq!(
        next_pending_event(&pool, "tasks").await.unwrap(),
        Some(event.clone())
    );
    let mut changed = definition.clone();
    changed.action = RoutineAction::UpdateProperties {
        target: RoutineActionTarget::TriggerItem,
        set: [("reviewed".into(), json!(false))].into(),
    };
    fs::write(
        &path,
        parser::serialize_definition(&changed, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        automatic_intent(&f, &descriptor, request()).await.unwrap(),
        Result::NotReady(_)
    ));
    assert_eq!(
        next_pending_event(&pool, "tasks").await.unwrap(),
        Some(event.clone())
    );
    fs::write(&path, &serialized).unwrap();
    // Actual queue change while project/repo selection is waiting.
    let lock = f.placement.git_runtime().get_lock(&f.project).await;
    let guard = lock.lock().await;
    let mut waiting = Box::pin(automatic_intent(&f, &descriptor, request()));
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut waiting)
            .await
            .is_err()
    );
    finish_event(&pool, &event.queue_key, "completed")
        .await
        .unwrap();
    drop(guard);
    assert!(matches!(waiting.await.unwrap(), Result::NotReady(_)));
    assert!(next_pending_event(&pool, "tasks").await.unwrap().is_none());
    assert!(
        latest_run_record(&pool, "tasks", &routine_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(pending_remote_claims(&pool).await.unwrap().is_empty());
    assert_eq!(fs::read(item).unwrap(), before.to_vec());
    assert_eq!(f.lifecycle.status(), work);
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            == markers
    );
    assert!(!program.with_extension("started").exists());
}

/// Actual elected placement fixture. Its explicit candidate Work is
/// created by the setup, never by the neutral preflight under test.
struct CurrentClearanceCandidate {
    scope: svode_core::routines::boot_witness::RoutineBootScope,
    admission: svode_core::routines::model::RoutineRunAdmission,
    definition: RoutineDefinition,
    fingerprint: String,
    lease: svode_runtime::local::ProjectLease,
    work: svode_runtime::lifecycle::WorkLease,
}

impl CurrentClearanceCandidate {
    fn new(
        f: &RecoveryClaimFixture,
        ready: &svode_runtime::project_runtime::CurrentRoutineReady,
        routine_id: &str,
        run_id: &str,
    ) -> Self {
        use svode_core::routines::{
            boot_witness::RoutineBootScope,
            model::{
                RoutineExecutionAgent, RoutineExecutionOwner, RoutineExecutionTrigger,
                RoutineRunAdmission, RoutineRunInitiator,
            },
        };
        let CurrentRoutineAction::RunAgent(action) = &ready.action else {
            panic!("agent fixture");
        };
        let lease = f.listener.owner().claim_project(&f.project).unwrap();
        let runtime = RoutineExecutionOwner {
            machine_id: ready.address.machine_id,
            instance_id: f.host.identity().instance_id,
        };
        let scope = RoutineBootScope {
            runtime,
            project_id: ready.address.project_id.clone(),
            owner: ready.owner().descriptor.clone(),
            routine_id: routine_id.into(),
            routine_run_id: run_id.into(),
            launch_id: format!("launch-{run_id}"),
        };
        let admission = RoutineRunAdmission {
            project_id: scope.project_id.clone(),
            owner: scope.owner.clone(),
            executor: RoutineExecutionAgent::Agent {
                actor_id: action.executor.actor_reference.clone(),
                agent: Some(action.executor.agent.as_str().into()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit {
                caller: f.host.identity().owner(),
            },
            runtime,
            manual_request: None,
            boot_witness: None,
            execution_scope_id: None,
            property_owner_boot_witness: None,
        };
        let work = f
            .lifecycle
            .admit_in_project(
                Work::AgentTurn {
                    agent: action.launch.agent.clone(),
                    session: None,
                    cwd: f.project.clone(),
                },
                Some(ready.address.clone()),
            )
            .unwrap();
        Self {
            scope,
            admission,
            definition: ready.candidate.definition.clone(),
            fingerprint: ready.candidate.execution_fingerprint.clone(),
            lease,
            work,
        }
    }

    fn run(&self) -> svode_core::routines::operational::NewAdmittedRoutineRun<'_> {
        svode_core::routines::operational::NewAdmittedRoutineRun {
            routine_run_id: &self.scope.routine_run_id,
            routine_id: &self.scope.routine_id,
            definition_fingerprint: &self.fingerprint,
            definition: &self.definition,
            admission: &self.admission,
            operation_key: None,
            launch_id: Some(&self.scope.launch_id),
            accepted_at: "2026-12-08T00:00:00Z".parse().unwrap(),
        }
    }

    fn prepared(
        &self,
        f: &RecoveryClaimFixture,
    ) -> svode_runtime::routine_execution::boot_witness::PreparedLocalRoutineExecution {
        svode_runtime::routine_execution::boot_witness::PreparedLocalRoutineExecution::prepare(
            &f.host,
            f.listener.owner(),
            &self.lease,
            self.scope.clone(),
        )
        .unwrap()
    }

    async fn retain_contender(
        &self,
        f: &RecoveryClaimFixture,
        intent: &svode_runtime::local::RoutineDiscoveryIntent,
        attempt_marker: bool,
    ) -> Result<(), svode_runtime::routine_execution::boot_witness::PreparedRoutineAdmissionError>
    {
        self.prepared(f)
            .retain_marker_contender_for_test(
                &f.host,
                f.listener.owner(),
                &self.lease,
                f.placement.projects(),
                &f.lifecycle,
                &self.work,
                self.run(),
                intent,
                attempt_marker,
            )
            .await
    }
}

#[tokio::test]
async fn actual_prepared_server_current_routine_clearance_pending_exact_marker_and_work_only() {
    use svode_core::routines::{
        model::{RoutineRunLaunch, RoutineRunTerminalStatus},
        operational::{
            NewRoutineRun, create_run, latest_run_record, read_run_by_id, record_terminal_outcome,
        },
    };
    use svode_runtime::routine_execution::boot_witness::PreparedManualAdmissionResult;

    for work_only in [false, true] {
        let f = RecoveryClaimFixture::new_with_anchor(true).await;
        let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
        open_clean_current_fixture(&f).await;
        let CurrentRoutineDispatch::Ready(ready) =
            current_preflight(&f, current_manual(&routine_id, None))
                .await
                .unwrap()
        else {
            panic!("actual initial ready");
        };
        let candidate = CurrentClearanceCandidate::new(&f, &ready, &routine_id, "original");
        let owner = f.listener.owner();
        let PreparedManualAdmissionResult::Admitted(admitted) = candidate
            .prepared(&f)
            .admit_manual(
                &f.host,
                owner,
                &candidate.lease,
                f.placement.projects(),
                &f.lifecycle,
                &candidate.work,
                candidate.run(),
            )
            .await
            .unwrap()
        else {
            panic!("actual marked fixture admission");
        };
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        // Same existing post-verified fixture as the native admission tests,
        // no spawned process and no positive native cessation proof.
        let old = admitted
            .seed_post_verified_terminal_for_test(&pool, "2026-12-08T00:00:02Z", true)
            .await;
        drop(candidate.work);
        assert!(old.scope_cessation_at.is_some());
        if work_only {
            assert!(
                admitted
                    .interrupt_released_clearance_for_test(
                        &f.host,
                        owner,
                        &candidate.lease,
                        f.placement.projects(),
                        &old,
                    )
                    .await
                    .is_err()
            );
        }
        let markers = owner.routine_discovery_inventory(&f.host).unwrap();
        assert_eq!(markers.len(), if work_only { 0 } else { 1 });
        let work_before = f.lifecycle.status();
        assert_eq!(work_before.work.len(), 1);

        // The exact released row remains relevant even after the portable
        // definition changes and a newer ordinary history entry exists.
        definition.body = "Changed definition, same portable Routine".into();
        let definition_path = f.project.join(".routines/review.md");
        let changed =
            parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap();
        fs::write(&definition_path, &changed).unwrap();
        let definition_json = serde_json::to_string(&definition).unwrap();
        create_run(
            &pool,
            NewRoutineRun {
                routine_run_id: "newer-history",
                routine_id: &routine_id,
                owner_path: ".",
                trigger_type: "manual",
                definition_fingerprint: "newer",
                definition_json: &definition_json,
                launch_id: "newer-history-launch",
                source: "codex",
                source_session_id: None,
                agent_session_id: "codex:newer-history",
                created_at: "2026-12-08T00:05:00Z",
                launch: &RoutineRunLaunch::Acp,
            },
        )
        .await
        .unwrap();
        record_terminal_outcome(
            &pool,
            "newer-history",
            RoutineRunTerminalStatus::Stopped,
            None,
            "newer ordinary history",
            "2026-12-08T00:05:02Z",
        )
        .await
        .unwrap();
        let newer = latest_run_record(&pool, ".", &routine_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(newer.routine_run_id, "newer-history");
        let anchor_path = f.config.join("routine-discovery-integrity-v1");
        let anchor = fs::read(&anchor_path).unwrap();
        assert!(matches!(
            current_preflight(&f, current_manual(&routine_id, None)).await.unwrap(),
            CurrentRoutineDispatch::Fenced(CurrentRoutineFence::ClearancePending(row)) if *row == old
        ));
        let (_client, _accepted, caller) = accepted_manual_fixture_caller(&f).await;
        assert!(matches!(
            actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                .await.unwrap(),
            svode_runtime::project_runtime::PreparedCurrentManualDispatch::NotReady(
                CurrentRoutineDispatch::Fenced(CurrentRoutineFence::ClearancePending(row))
            ) if *row == old
        ));
        assert_eq!(f.lifecycle.status(), work_before);
        assert!(owner.routine_discovery_inventory(&f.host).unwrap() == markers);
        assert_eq!(fs::read(&anchor_path).unwrap(), anchor);
        assert_eq!(read_run_by_id(&pool, "original").await.unwrap(), Some(old));
        assert_eq!(
            read_run_by_id(&pool, "newer-history").await.unwrap(),
            Some(newer)
        );
        assert_eq!(fs::read_to_string(&definition_path).unwrap(), changed);
        assert!(!program.with_extension("started").exists());
    }
}

#[tokio::test]
async fn actual_prepared_server_current_routine_clearance_pending_pre_row_and_unknown() {
    use svode_core::routines::operational::read_run_by_id;
    use svode_runtime::local::RoutineDiscoveryIntent;

    for (attempt_marker, interrupted) in [(false, false), (true, false), (true, true)] {
        let f = RecoveryClaimFixture::new_with_anchor(true).await;
        let (_, program, routine_id) = seed_current_fixture(&f).await;
        open_clean_current_fixture(&f).await;
        let CurrentRoutineDispatch::Ready(ready) =
            current_preflight(&f, current_manual(&routine_id, None))
                .await
                .unwrap()
        else {
            panic!("actual initial ready");
        };
        let owner = f.listener.owner();
        let unrelated = CurrentClearanceCandidate::new(&f, &ready, "another-routine", "unrelated");
        let unrelated_intent = RoutineDiscoveryIntent::generate();
        unrelated
            .retain_contender(&f, &unrelated_intent, true)
            .await
            .unwrap();
        let candidate = CurrentClearanceCandidate::new(&f, &ready, &routine_id, "contender");
        let own_intent = RoutineDiscoveryIntent::generate();
        // The actual namespace writer detects a conflicting bound marker
        // for the same intent ID; the attempted original Work remains
        // unknown even though that unrelated marker is not relevant.
        let intent = if interrupted {
            &unrelated_intent
        } else {
            &own_intent
        };
        let prepared = candidate.retain_contender(&f, intent, attempt_marker).await;
        assert_eq!(prepared.is_err(), interrupted);
        let markers = owner.routine_discovery_inventory(&f.host).unwrap();
        assert_eq!(
            markers.len(),
            if attempt_marker && !interrupted { 2 } else { 1 }
        );
        let work_before = f.lifecycle.status();
        let anchor_path = f.config.join("routine-discovery-integrity-v1");
        let anchor = fs::read(&anchor_path).unwrap();
        let result = current_preflight(&f, current_manual(&routine_id, None))
            .await
            .unwrap();
        if interrupted {
            assert!(matches!(
                result,
                CurrentRoutineDispatch::Fenced(CurrentRoutineFence::Unknown)
            ));
        } else {
            assert!(matches!(result, CurrentRoutineDispatch::Ready(_)));
        }
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        assert!(read_run_by_id(&pool, "contender").await.unwrap().is_none());
        assert!(read_run_by_id(&pool, "unrelated").await.unwrap().is_none());
        assert_eq!(f.lifecycle.status(), work_before);
        assert!(owner.routine_discovery_inventory(&f.host).unwrap() == markers);
        assert_eq!(fs::read(anchor_path).unwrap(), anchor);
        assert!(!program.with_extension("started").exists());
    }
}

#[tokio::test]
async fn actual_prepared_server_current_routine_clearance_pending_wait_rechecks_source() {
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    // The existing Routine store opens four connections. Exhaust them
    // until this real neutral read owns the native namespace over its
    // asynchronous SQLite acquisition.
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(pool.acquire().await.unwrap());
    }
    let work_before = f.lifecycle.status();
    let owner = f.listener.owner();
    let markers = owner.routine_discovery_inventory(&f.host).unwrap();
    let anchor_path = f.config.join("routine-discovery-integrity-v1");
    let anchor = fs::read(&anchor_path).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.config.join(".rt/p"))
        .unwrap();
    let mut preflight = Box::pin(current_preflight(&f, current_manual(&routine_id, None)));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                _ = &mut preflight => panic!("neutral read escaped the held SQLite pool"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
            match lock.try_lock() {
                Ok(()) => lock.unlock().unwrap(),
                Err(std::fs::TryLockError::WouldBlock) => break,
                Err(error) => panic!("native namespace probe: {error:?}"),
            }
        }
    })
    .await
    .unwrap();

    // The old held store cannot authorize the new registered source.
    // Change the actual registration target while this exact read waits,
    // then release the original pool and require a fail-closed result.
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    drop(held);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), &mut preflight)
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(f.lifecycle.status(), work_before);
    assert!(owner.routine_discovery_inventory(&f.host).unwrap() == markers);
    assert_eq!(fs::read(anchor_path).unwrap(), anchor);
    assert!(!f.placement.projects().owns_project(&f.replacement));
    assert!(!database_path(&f.replacement).exists());
    assert!(!program.with_extension("started").exists());
}

/// Bind this prepared test call to the actual elected native local socket
/// acceptance. No bridge/wire operation grants the manual dispatch yet.
async fn accepted_manual_fixture_caller(
    f: &RecoveryClaimFixture,
) -> (
    tokio::net::UnixStream,
    local::LocalChannel,
    svode_runtime::Connection,
) {
    let client = local::connect(&f.config).await.unwrap();
    let (server, caller) = f.listener.accept().await.unwrap();
    (client, server, caller)
}

fn manual_operation(f: &RecoveryClaimFixture) -> svode_runtime::channel::OperationKey {
    svode_runtime::channel::OperationKey {
        instance_id: f.host.identity().instance_id,
        key: "38c358b7-2fc5-4b1f-9a48-e60ae0d1b510".parse().unwrap(),
    }
}

async fn actual_manual_dispatch<'a>(
    f: &'a RecoveryClaimFixture,
    caller: &svode_runtime::Connection,
    operation: svode_runtime::channel::OperationKey,
    routine_id: &str,
    expected_fingerprint: Option<&str>,
) -> Result<
    svode_runtime::project_runtime::PreparedCurrentManualDispatch<'a>,
    svode_runtime::project_runtime::CurrentManualDispatchError,
> {
    f.placement
        .prepare_current_manual_dispatch(
            caller,
            operation,
            &f.host.local_project_address("unopened".into()),
            &current_descriptor(),
            routine_id,
            expected_fingerprint,
        )
        .await
}

// Bind the actual existing operation group to its actual prepared server
// owner. Ordinary ClientPlacement::registry still never advertises it.
async fn current_routine_r2(
    config: &Path,
    listener: &local::LocalListener,
    host: &Arc<RuntimeHost>,
    placement: &ProjectPlacement,
    lifecycle: &svode_runtime::lifecycle::Lifecycle,
) -> (ChannelClient, tokio::task::JoinHandle<()>) {
    let io = local::connect(config).await.unwrap();
    let (accepted_io, caller) = listener.accept().await.unwrap();
    let host = host.clone();
    let placement = placement.clone();
    let lifecycle = lifecycle.clone();
    let server = tokio::spawn(async move {
        serve_channel_with_registry(
            accepted_io,
            &host,
            &caller,
            |subscriber, owner_device| {
                assert!(owner_device.is_none());
                ClientPlacement::registry(
                    placement.clone(),
                    subscriber,
                    lifecycle.clone(),
                    None,
                    None,
                    CallerAuthority::Local,
                    caller.identity().device_id.to_string(),
                    caller.identity(),
                )
            },
            "prepared-routine-r2-fixture",
            |_, _, entry| placement.serves(Path::new(&entry.path)),
            ChannelResources {
                signals: Some(placement.signals()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    });
    (ChannelClient::connect(io, hello()).await.unwrap(), server)
}

#[tokio::test]
async fn actual_prepared_server_r2_history_reads_same_recovery_and_served_source() {
    use svode_core::routines::{
        model::{
            RoutineHistoryLatest, RoutineHistoryPage, RoutineRunLaunch, RoutineRunTerminalStatus,
        },
        operational::{NewRoutineRun, create_run, record_remote_claim, record_terminal_outcome},
    };
    use svode_runtime::routine_execution::Operation;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, _, routine_id) = seed_current_fixture(&f).await;
    let previous = RoutineStoreState::new();
    let db = previous
        .get_or_create(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    for id in ["legacy-a", "legacy-b"] {
        create_run(
            &db,
            NewRoutineRun {
                routine_run_id: id,
                routine_id: &routine_id,
                owner_path: ".",
                trigger_type: "manual",
                definition_fingerprint: "old",
                definition_json: "{}",
                launch_id: id,
                source: "codex",
                source_session_id: None,
                agent_session_id: "old-session",
                created_at: "2026-12-01T01:00:00Z",
                launch: &RoutineRunLaunch::Acp,
            },
        )
        .await
        .unwrap();
    }
    record_terminal_outcome(
        &db,
        "legacy-a",
        RoutineRunTerminalStatus::Stopped,
        None,
        "cancelled",
        "2026-12-01T01:00:01Z",
    )
    .await
    .unwrap();
    record_remote_claim(
        &db,
        ".",
        &routine_id,
        "remote-key",
        "old",
        "another",
        "2026-12-01T01:00:02Z",
    )
    .await
    .unwrap();
    previous.close_all().await;
    let address = f.host.local_project_address("unopened".into());
    f.placement
        .projects()
        .claim_startup_project(&address)
        .await
        .unwrap();
    let (_socket, _accepted, caller) = accepted_manual_fixture_caller(&f).await;
    let recovery = f
        .placement
        .projects()
        .read_current_routine_history(
            &f.lifecycle,
            &caller,
            &address,
            &current_descriptor(),
            &routine_id,
            None,
            1,
        )
        .await
        .unwrap();
    assert!(!f.project.join(".svode/index.db").exists());
    assert!(!recovery.complete && recovery.next_cursor.is_some());
    assert_eq!(
        recovery.entries[0].outcome,
        Some(RoutineRunTerminalStatus::Unknown)
    );
    assert!(recovery.entries[0].runtime.is_none());
    assert!(matches!(
        recovery.latest,
        Some(RoutineHistoryLatest::Remote { .. })
    ));
    let mut wrong_machine = address.clone();
    wrong_machine.machine_id = "a09a8b07-bcd7-4a9d-b347-d1008c187fdd".parse().unwrap();
    assert!(
        f.placement
            .projects()
            .read_current_routine_history(
                &f.lifecycle,
                &caller,
                &wrong_machine,
                &current_descriptor(),
                &routine_id,
                None,
                1,
            )
            .await
            .is_err()
    );
    drop((_socket, _accepted, caller));

    open_clean_current_fixture(&f).await;
    let (client, server) =
        current_routine_r2(&f.config, &f.listener, &f.host, &f.placement, &f.lifecycle).await;
    let target = RequestAddress::Space {
        project: address,
        space_id: None,
    };
    let params = object(json!({
        "spaceId": "root", "ownerPath": ".", "ownerKind": "registered_space",
        "routineId": routine_id, "limit": 1,
    }));
    let first: RoutineHistoryPage = serde_json::from_value(
        client
            .call(
                target.clone(),
                Operation::ReadHistory.name(),
                params.clone(),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first, recovery);
    let mut next = params.clone();
    next.insert("cursor".into(), json!(first.next_cursor));
    let page: RoutineHistoryPage = serde_json::from_value(
        client
            .call(target.clone(), Operation::ReadHistory.name(), next)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(page.entries[0].routine_run_id, "legacy-a");
    assert_eq!(
        page.entries[0].outcome,
        Some(RoutineRunTerminalStatus::Stopped)
    );
    assert!(page.complete && page.next_cursor.is_none());
    let mut wrong = params.clone();
    wrong.insert("spaceId".into(), json!("not-root"));
    assert!(
        client
            .call(target.clone(), Operation::ReadHistory.name(), wrong)
            .await
            .is_err()
    );
    let mut wrong = params.clone();
    let mut cursor = first.next_cursor.unwrap();
    cursor.source.machine_id = "a09a8b07-bcd7-4a9d-b347-d1008c187fdd".parse().unwrap();
    wrong.insert("cursor".into(), json!(cursor));
    assert!(
        client
            .call(target.clone(), Operation::ReadHistory.name(), wrong)
            .await
            .is_err()
    );
    assert!(f.lifecycle.status().work.is_empty());
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    assert!(
        client
            .call(target, Operation::ReadHistory.name(), params)
            .await
            .is_err()
    );
    assert!(!database_path(&f.replacement).exists());
    drop(client);
    server.await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_routine_r2_exact_outer_key_and_task() {
    use svode_core::{git::versions::turns, routines::operational::read_run_by_id};
    use svode_runtime::{channel::OperationOutcome, routine_execution::Operation};
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    fs::write(program.with_extension("hold-prompt"), "").unwrap();
    open_clean_current_fixture(&f).await;
    f.placement.follow_agents();
    let (client, server) =
        current_routine_r2(&f.config, &f.listener, &f.host, &f.placement, &f.lifecycle).await;
    let (second, second_server) =
        current_routine_r2(&f.config, &f.listener, &f.host, &f.placement, &f.lifecycle).await;
    let target = RequestAddress::Space {
        project: f.host.local_project_address("unopened".into()),
        space_id: None,
    };
    let params = object(json!({
        "spaceId": "root", "ownerPath": ".", "ownerKind": "registered_space",
        "routineId": routine_id,
    }));
    let operation = Operation::DispatchManual.name();
    assert!(matches!(
        client.call(target.clone(), operation, params.clone()).await,
        Err(ChannelError::Operation(RuntimeError::OperationKeyRequired))
    ));
    let key = client.operation_key();
    let mut forged = params.clone();
    forged.insert("operationKey".into(), json!(key));
    assert!(matches!(
        client
            .call_keyed(target.clone(), operation, forged, client.operation_key())
            .await,
        Err(ChannelError::Operation(
            RuntimeError::InvalidParameters { .. }
        ))
    ));
    let mut wrong_space = params.clone();
    wrong_space.insert("spaceId".into(), json!("other"));
    assert!(matches!(
        client
            .call_keyed(
                target.clone(),
                operation,
                wrong_space,
                client.operation_key()
            )
            .await,
        Err(ChannelError::Operation(RuntimeError::AddressDenied))
    ));
    let (first, replay) = tokio::join!(
        client.call_keyed(target.clone(), operation, params.clone(), key),
        second.call_keyed(target.clone(), operation, params.clone(), key)
    );
    let first = first.unwrap();
    assert_eq!(first["status"], "started", "{first:?}");
    assert_eq!(first, replay.unwrap());
    let mut changed = params.clone();
    changed.insert("expectedFingerprint".into(), json!("changed"));
    assert!(matches!(
        second
            .call_keyed(target.clone(), operation, changed, key)
            .await,
        Err(ChannelError::Operation(RuntimeError::OperationKeyMismatch))
    ));
    assert!(matches!(
        second.operation_outcome(target.clone(), operation, key).await.unwrap(),
        OperationOutcome::Completed { value } if value == first
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !program.with_extension("prompted").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let run = read_run_by_id(&pool, first["routineRunId"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.operation_key, Some(key.key));
    assert_eq!(
        run.agent_session_id,
        first["agentSessionId"].as_str().unwrap()
    );
    assert_eq!(
        run.source_session_id.as_deref(),
        first["sourceSessionId"].as_str()
    );
    assert_eq!(f.lifecycle.status().work.len(), 1);
    assert!(matches!(
        f.lifecycle.status().work[0].work,
        Work::AgentTurn { .. }
    ));
    assert_eq!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .len(),
        1
    );
    let mut history_params = params.clone();
    history_params.insert("limit".into(), json!(10));
    let running: svode_core::routines::model::RoutineHistoryPage = serde_json::from_value(
        client
            .call(
                target.clone(),
                Operation::ReadHistory.name(),
                history_params.clone(),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(running.entries[0].routine_run_id, run.routine_run_id);
    assert_eq!(
        running.entries[0].live_state,
        Some(svode_core::routines::model::RoutineRunLiveState::Running)
    );
    assert!(running.entries[0].outcome.is_none());
    let project_target = RequestAddress::Project {
        project: f.host.local_project_address("unopened".into()),
    };
    // The same registry exposes existing launch-link and session catalogue
    // consumers, not an execution-only fixture dispatch.
    let links = second
        .call(
            project_target.clone(),
            Operation::ResolveLaunches.name(),
            object(json!({"launchIds": [run.launch_id], "sessionIds": []})),
        )
        .await
        .unwrap();
    assert!(
        links
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["launchId"] == run.launch_id)
    );
    let now: svode_runtime::agent_sessions::catalog::AgentSessionsListResult =
        serde_json::from_value(
            second
                .call(
                    project_target,
                    "agent_sessions_list",
                    serde_json::Map::new(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
    assert!(
        now.sessions
            .iter()
            .any(|session| session.id == run.agent_session_id)
    );
    assert_eq!(
        running.entries[0]
            .session
            .as_ref()
            .unwrap()
            .agent_session_id,
        run.agent_session_id
    );
    drop(client);
    drop(second);
    server.await.unwrap();
    second_server.await.unwrap();
    fs::remove_file(program.with_extension("hold-prompt")).unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let row = read_run_by_id(&pool, &run.routine_run_id)
                .await
                .unwrap()
                .unwrap();
            if row.terminal_status.is_some()
                && !row.has_unreleased_execution_scope()
                && !turns::holds(&f.project)
                && f.lifecycle.status().work.is_empty()
            {
                assert!(row.first_prompt_at.is_some());
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(program.with_extension("prompted"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
    let (reconnected, reconnected_server) =
        current_routine_r2(&f.config, &f.listener, &f.host, &f.placement, &f.lifecycle).await;
    assert!(matches!(
        reconnected.operation_outcome(target.clone(), operation, key).await.unwrap(),
        OperationOutcome::Completed { value } if value == first
    ));
    let terminal: svode_core::routines::model::RoutineHistoryPage = serde_json::from_value(
        reconnected
            .call(target, Operation::ReadHistory.name(), history_params)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(terminal.entries[0].routine_run_id, run.routine_run_id);
    assert_eq!(
        terminal.entries[0].outcome,
        Some(svode_core::routines::model::RoutineRunTerminalStatus::Done)
    );
    assert!(terminal.entries[0].live_state.is_none());
    drop(reconnected);
    reconnected_server.await.unwrap();
}

#[tokio::test]
async fn actual_prepared_server_routine_r2_request_hold_refuses_before_admission_when_detached() {
    use svode_core::routines::operational::read_run_by_key;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    let (client, server) =
        current_routine_r2(&f.config, &f.listener, &f.host, &f.placement, &f.lifecycle).await;
    let target = RequestAddress::Space {
        project: f.host.local_project_address("unopened".into()),
        space_id: None,
    };
    let operation = svode_runtime::routine_execution::Operation::DispatchManual.name();
    let key = client.operation_key();
    let params = object(json!({
        "spaceId": "root", "ownerPath": ".", "ownerKind": "registered_space",
        "routineId": routine_id,
    }));
    let index_key = IndexKey::Root(f.project.clone());
    let held = f
        .placement
        .projects()
        .routines()
        .hold_verified_discovery_store(&index_key, &f.project)
        .await
        .unwrap();
    let call = client.call_keyed(target, operation, params, key);
    let disconnect = async {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let work = f.lifecycle.status().work;
                if work.len() == 1 && matches!(&work[0].work, Work::Operation { operation: actual, .. } if actual == operation) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        // The common keyed request owns only the short operation hold;
        // there is no original AgentTurn before the verified read wait.
        assert!(!f.lifecycle.stop_if_idle());
        assert!(!program.with_extension("started").exists());
        assert!(
            f.listener
                .owner()
                .routine_discovery_inventory(&f.host)
                .unwrap()
                .is_empty()
        );
        client.disconnect();
        tokio::time::timeout(Duration::from_secs(8), server)
            .await
            .unwrap()
            .unwrap();
        // Losing the reader cannot drop this pending accepted request;
        // it is still waiting on the original store owner.
        assert_eq!(f.lifecycle.status().work.len(), 1);
        drop(held);
    };
    let (result, ()) = tokio::join!(call, disconnect);
    assert!(result.is_err());
    tokio::time::timeout(Duration::from_secs(8), async {
        while !f.lifecycle.status().work.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&index_key, &f.project)
        .await
        .unwrap();
    assert!(
        read_run_by_key(&pool, &current_descriptor(), &routine_id, key.key)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
    assert!(!program.with_extension("started").exists());
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_manual_dispatch_one_original_scoped_start_without_prompt() {
    use svode_core::routines::{
        model::{
            MissedRuns, RoutineExecutionAgent, RoutineExecutionTrigger, RoutineManualProjection,
            RoutineManualRequest, RoutineRunInitiator, RoutineTimeBasis,
        },
        operational::{latest_run_record, read_run_by_id, read_run_by_key},
    };
    use svode_runtime::project_runtime::{
        CurrentManualDispatchError, PreparedCurrentManualDispatch,
    };

    for explicit_schedule in [false, true] {
        let f = RecoveryClaimFixture::new_with_anchor(true).await;
        let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
        if explicit_schedule {
            definition.enabled = Some(false);
            definition.trigger = RoutineTrigger::Schedule {
                cron: "0 8 * * *".into(),
                time_basis: RoutineTimeBasis::Local,
                missed_runs: MissedRuns::Skip,
            };
            fs::write(
                f.project.join(".routines/review.md"),
                parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
            )
            .unwrap();
        }
        open_clean_current_fixture(&f).await;
        let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
        let operation = manual_operation(&f);
        let CurrentRoutineDispatch::Ready(neutral) =
            current_preflight(&f, current_manual(&routine_id, None))
                .await
                .unwrap()
        else {
            panic!("fixture ready");
        };
        let result = actual_manual_dispatch(
            &f,
            &caller,
            operation,
            &routine_id,
            Some(&neutral.fingerprint),
        )
        .await
        .unwrap();
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) = result else {
            panic!("actual scoped start, not a launched result");
        };
        assert_eq!(handoff.definition(), &definition);
        assert!(handoff.prompt().contains(definition.body.as_str()));
        assert_eq!(handoff.owner().owner_root, f.project);
        assert_eq!(handoff.repository(), f.project);
        let admitted = handoff.record();
        assert_eq!(admitted.routine_id, routine_id);
        assert_eq!(admitted.operation_key, Some(operation.key));
        assert_eq!(admitted.trigger_type, "manual");
        assert_eq!(
            admitted.definition_fingerprint,
            neutral.candidate.execution_fingerprint
        );
        let metadata = admitted.admission.as_ref().unwrap();
        assert_eq!(
            metadata.initiator,
            RoutineRunInitiator::Explicit {
                caller: caller.identity()
            }
        );
        assert_eq!(metadata.trigger, RoutineExecutionTrigger::Manual);
        assert_eq!(
            metadata.manual_request,
            Some(RoutineManualRequest {
                projection: RoutineManualProjection::Interface,
                expected_fingerprint: Some(neutral.fingerprint.clone()),
            })
        );
        assert!(matches!(
            &metadata.executor, RoutineExecutionAgent::Agent { actor_id, agent: Some(agent) }
                if actor_id == &format!("agent:{CURRENT_ACTOR_ID}")
                    && agent == &handoff.session().agent
        ));
        assert_eq!(metadata.runtime.instance_id, f.host.identity().instance_id);
        assert!(metadata.boot_witness.is_some());
        assert!(metadata.execution_scope_id.is_some());
        assert_eq!(handoff.session().session_id, "current-fixture-session");
        assert_current_scoped_origin(&f, &handoff.session());
        // The original row preceded real scoped exec, and remains the only
        // admitted attempt. Start did not send or settle a prompt.
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        let row = read_run_by_id(&pool, &admitted.routine_run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.admission, admitted.admission);
        assert_eq!(row.operation_key, Some(operation.key));
        assert!(row.execution_scope.is_some());
        assert!(row.first_prompt_at.is_none());
        assert!(row.terminal_status.is_none());
        assert!(row.scope_cessation_at.is_none());
        assert_eq!(
            read_run_by_key(&pool, &current_descriptor(), &routine_id, operation.key)
                .await
                .unwrap(),
            Some(row.clone())
        );
        assert_eq!(
            latest_run_record(&pool, ".", &routine_id).await.unwrap(),
            Some(row.clone())
        );
        let work = f.lifecycle.status();
        assert_eq!(work.work.len(), 1);
        assert_eq!(work.work[0].id, handoff.work_id());
        assert!(
            matches!(&work.work[0].work, Work::AgentTurn { agent, session: None, cwd }
            if agent == &handoff.session().agent && cwd == &f.project)
        );
        let markers = f
            .listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap();
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].routine_run_id(), row.routine_run_id);
        assert!(markers[0].database_incarnation() == neutral.database_incarnation());
        assert_eq!(
            fs::read_to_string(program.with_extension("started")).unwrap(),
            "entered\n"
        );
        assert!(!program.with_extension("prompted").exists());

        // Neither replay nor loss of this handoff creates another Work,
        // start, terminal outcome or clearance.
        for wrong in [None, Some("changed-request")] {
            assert!(matches!(
                actual_manual_dispatch(&f, &caller, operation, &routine_id, wrong).await,
                Err(CurrentManualDispatchError::Work(
                    RuntimeError::OperationKeyMismatch
                ))
            ));
        }
        assert!(matches!(
            actual_manual_dispatch(&f, &caller, operation, &routine_id, Some(&neutral.fingerprint))
                .await.unwrap(),
            PreparedCurrentManualDispatch::Existing(old) if *old == row
        ));
        assert_eq!(f.lifecycle.status(), work);
        drop(handoff);
        assert_eq!(f.lifecycle.status().work.len(), 1);
        assert!(matches!(
            actual_manual_dispatch(&f, &caller, operation, &routine_id, Some(&neutral.fingerprint))
                .await.unwrap(),
            PreparedCurrentManualDispatch::Existing(old) if *old == row
        ));
        // Replaying the explicit original source fingerprint must not
        // re-select a changed or removed definition on today's catalog.
        let path = f.project.join(".routines/review.md");
        for remove in [false, true] {
            if remove {
                fs::remove_file(&path).unwrap();
            } else {
                definition.body = "Changed after original explicit acceptance".into();
                fs::write(
                    &path,
                    parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
                )
                .unwrap();
            }
            assert!(matches!(
                actual_manual_dispatch(&f, &caller, operation, &routine_id, Some(&neutral.fingerprint))
                    .await.unwrap(),
                PreparedCurrentManualDispatch::Existing(old) if *old == row
            ));
        }
        assert_eq!(
            read_run_by_id(&pool, &row.routine_run_id).await.unwrap(),
            Some(row)
        );
        assert!(
            f.listener
                .owner()
                .routine_discovery_inventory(&f.host)
                .unwrap()
                == markers
        );
        assert_eq!(
            fs::read_to_string(program.with_extension("started")).unwrap(),
            "entered\n"
        );
        assert!(!program.with_extension("prompted").exists());
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_manual_dispatch_concurrent_first_returns_one_original_record() {
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    let (_client_a, _server_a, caller_a) = accepted_manual_fixture_caller(&f).await;
    let (_client_b, _server_b, caller_b) = accepted_manual_fixture_caller(&f).await;
    let operation = manual_operation(&f);
    let lock = f.placement.git_runtime().get_lock(&f.project).await;
    let guard = lock.lock().await;
    let mut a = Box::pin(actual_manual_dispatch(
        &f,
        &caller_a,
        operation,
        &routine_id,
        None,
    ));
    let mut b = Box::pin(actual_manual_dispatch(
        &f,
        &caller_b,
        operation,
        &routine_id,
        None,
    ));
    for waiting in [&mut a, &mut b] {
        assert!(
            tokio::time::timeout(Duration::from_millis(20), waiting)
                .await
                .is_err()
        );
    }
    assert!(f.lifecycle.status().work.is_empty());
    drop(guard);
    let (a, b) = tokio::join!(a, b);
    let (handoff, previous) = match (a.unwrap(), b.unwrap()) {
        (
            PreparedCurrentManualDispatch::ScopePrepared(handoff),
            PreparedCurrentManualDispatch::Existing(previous),
        )
        | (
            PreparedCurrentManualDispatch::Existing(previous),
            PreparedCurrentManualDispatch::ScopePrepared(handoff),
        ) => (handoff, previous),
        _ => panic!("two actual first requests must return one scope and one original record"),
    };
    assert_eq!(handoff.record().routine_run_id, previous.routine_run_id);
    assert_eq!(handoff.record().admission, previous.admission);
    assert_eq!(previous.operation_key, Some(operation.key));
    let work = f.lifecycle.status();
    let marks = f
        .listener
        .owner()
        .routine_discovery_inventory(&f.host)
        .unwrap();
    assert_eq!(work.work.len(), 1);
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].routine_run_id(), previous.routine_run_id);
    assert_eq!(
        fs::read_to_string(program.with_extension("started")).unwrap(),
        "entered\n"
    );
    assert!(!program.with_extension("prompted").exists());
    assert!(matches!(
        actual_manual_dispatch(&f, &caller_b, operation, &routine_id, None).await.unwrap(),
        PreparedCurrentManualDispatch::Existing(record) if record.routine_run_id == previous.routine_run_id
    ));
    assert_eq!(f.lifecycle.status(), work);
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            == marks
    );
}

#[tokio::test]
async fn actual_prepared_server_manual_dispatch_refuses_caller_key_and_source_without_effects() {
    use svode_runtime::{
        Connection, Projection,
        project_runtime::{CurrentManualDispatchError, PreparedCurrentManualDispatch},
    };
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    let (_client, server, caller) = accepted_manual_fixture_caller(&f).await;
    let operation = manual_operation(&f);
    let owner = f.host.identity().owner();
    for forged in [
        Connection::authenticated(Projection::Interface, owner),
        Connection::authenticated(Projection::Agent, owner),
        f.host.embedded_connection(),
    ] {
        assert!(matches!(
            actual_manual_dispatch(&f, &forged, operation, &routine_id, None).await,
            Err(CurrentManualDispatchError::CallerUnavailable)
        ));
    }
    let foreign = RecoveryClaimFixture::new().await;
    let (_other_client, _other_server, other_caller) =
        accepted_manual_fixture_caller(&foreign).await;
    assert!(matches!(
        actual_manual_dispatch(&f, &other_caller, operation, &routine_id, None).await,
        Err(CurrentManualDispatchError::CallerUnavailable)
    ));
    for key in [
        svode_runtime::channel::OperationKey {
            instance_id: "38c358b7-2fc5-4b1f-9a48-e60ae0d1b511".parse().unwrap(),
            ..operation
        },
        svode_runtime::channel::OperationKey {
            key: "00000000-0000-0000-0000-000000000000".parse().unwrap(),
            ..operation
        },
    ] {
        assert!(matches!(
            actual_manual_dispatch(&f, &caller, key, &routine_id, None).await,
            Err(CurrentManualDispatchError::InvalidOperationKey)
        ));
    }
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, Some("stale"))
            .await
            .unwrap(),
        PreparedCurrentManualDispatch::NotReady(CurrentRoutineDispatch::Blocked {
            code: RoutineDispatchBlockedCode::FingerprintConflict,
            ..
        })
    ));
    // The selected Actor is a current source fact, not caller arguments.
    definition.action = RoutineAction::RunAgent {
        executor: "agent:01arz3ndektsv4rrffq69g5faz".into(),
    };
    let path = f.project.join(".routines/review.md");
    fs::write(
        &path,
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None)
            .await
            .unwrap(),
        PreparedCurrentManualDispatch::NotReady(CurrentRoutineDispatch::Blocked { .. })
    ));
    definition.action = RoutineAction::RunAgent {
        executor: format!("agent:{CURRENT_ACTOR_ID}"),
    };
    fs::write(
        &path,
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        f.placement
            .prepare_current_manual_dispatch(
                &caller,
                operation,
                &svode_runtime::identity::ProjectAddress {
                    machine_id: "38c358b7-2fc5-4b1f-9a48-e60ae0d1b512".parse().unwrap(),
                    project_id: "unopened".into()
                },
                &current_descriptor(),
                &routine_id,
                None
            )
            .await,
        Err(CurrentManualDispatchError::Preflight(_))
    ));
    drop(server);
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None).await,
        Err(CurrentManualDispatchError::CallerUnavailable)
    ));
    let (_client2, _server2, caller2) = accepted_manual_fixture_caller(&f).await;
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    assert!(matches!(
        actual_manual_dispatch(&f, &caller2, operation, &routine_id, None).await,
        Err(CurrentManualDispatchError::Preflight(_))
    ));
    assert!(f.lifecycle.status().work.is_empty());
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
    assert!(!program.with_extension("started").exists());
    assert!(!program.with_extension("prompted").exists());
}

#[tokio::test]
async fn actual_prepared_server_manual_dispatch_refuses_unbound_legacy_key_before_work() {
    use svode_core::routines::{
        model::{RoutineRunReasonCode, RoutineRunTerminalStatus},
        operational::{
            NewAdmittedRoutineRun, RoutineRunAdmitResult, RoutineRunChange, RoutineRunChangeResult,
            admit_run, change_admitted_run, latest_run_record, read_run_by_id, read_run_by_key,
        },
    };
    use svode_runtime::project_runtime::CurrentManualDispatchError;

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let operation = manual_operation(&f);
    let CurrentRoutineDispatch::Ready(ready) =
        current_preflight(&f, current_manual(&routine_id, None))
            .await
            .unwrap()
    else {
        panic!("fixture ready");
    };
    // Historical ordinary admitted row predates the new marked process
    // contract, with no execution scope. Settling that existing legacy row
    // is valid and needs no manufactured positive process proof.
    let candidate = CurrentClearanceCandidate::new(&f, &ready, &routine_id, "old-key");
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let run = NewAdmittedRoutineRun {
        operation_key: Some(operation.key),
        ..candidate.run()
    };
    let RoutineRunAdmitResult::Admitted(_) = admit_run(&pool, run).await.unwrap() else {
        panic!("historical ordinary row");
    };
    assert_eq!(
        change_admitted_run(
            &pool,
            "old-key",
            candidate.scope.runtime,
            "2026-12-08T00:00:02Z".parse().unwrap(),
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Failed,
                reason: Some(RoutineRunReasonCode::DispatchFailed),
                detail: None,
                refusal: None,
            },
        )
        .await
        .unwrap(),
        RoutineRunChangeResult::Applied,
    );
    drop(candidate.work);
    let original = read_run_by_id(&pool, "old-key").await.unwrap().unwrap();
    assert!(original.terminal_status.is_some());
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None).await,
        Err(CurrentManualDispatchError::Work(
            RuntimeError::OperationKeyMismatch
        ))
    ));
    assert!(f.lifecycle.status().work.is_empty());
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
    definition.body = "Changed execution identity".into();
    fs::write(
        f.project.join(".routines/review.md"),
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None).await,
        Err(CurrentManualDispatchError::Work(
            RuntimeError::OperationKeyMismatch
        ))
    ));
    assert!(f.lifecycle.status().work.is_empty());
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        read_run_by_id(&pool, "old-key").await.unwrap(),
        Some(original.clone())
    );
    assert_eq!(
        read_run_by_key(&pool, &current_descriptor(), &routine_id, operation.key)
            .await
            .unwrap(),
        Some(original.clone())
    );
    assert_eq!(
        latest_run_record(&pool, ".", &routine_id).await.unwrap(),
        Some(original)
    );
    assert!(!program.with_extension("started").exists());
}

#[tokio::test]
async fn actual_prepared_server_manual_dispatch_rechecks_selection_after_marked_store_wait() {
    use svode_core::routines::operational::{read_run_by_id, read_run_by_key};
    use svode_runtime::project_runtime::CurrentManualDispatchError;
    for change_definition in [true, false] {
        let f = RecoveryClaimFixture::new_with_anchor(true).await;
        let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
        open_clean_current_fixture(&f).await;
        let (_client, server, caller) = accepted_manual_fixture_caller(&f).await;
        let mut server = Some(server);
        let operation = manual_operation(&f);
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        // Same existing store, real SQLite writer. The neutral reader can
        // complete, then the real marked owner retains the original intent
        // before waiting on its writer transaction.
        let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let dispatch = actual_manual_dispatch(&f, &caller, operation, &routine_id, None);
        let interruption = async {
            tokio::time::timeout(std::time::Duration::from_secs(8), async {
                loop {
                    if fs::read_dir(f.config.join(".rt")).unwrap().any(|entry| {
                        entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with("routine-discovery-v1-")
                    }) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(
                read_run_by_key(&pool, &current_descriptor(), &routine_id, operation.key)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(f.lifecycle.status().work.len(), 1);
            assert!(!program.with_extension("started").exists());
            if change_definition {
                definition.body = "Changed while the accepting writer waited".into();
                fs::write(
                    f.project.join(".routines/review.md"),
                    parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
                )
                .unwrap();
            } else {
                drop(server.take());
            }
            writer.rollback().await.unwrap();
        };
        let (result, ()) = tokio::join!(dispatch, interruption);
        assert!(matches!(
            result,
            Err(CurrentManualDispatchError::Admission(_))
        ));
        // Retain the original own marker/Work, never infer no effect or
        // clear on an unconfirmed marked admission.
        let markers = f
            .listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap();
        assert_eq!(markers.len(), 1);
        assert_eq!(f.lifecycle.status().work.len(), 1);
        assert!(
            read_run_by_id(&pool, markers[0].routine_run_id())
                .await
                .unwrap()
                .is_none()
        );
        let (_replacement_client, _replacement_server, replacement_caller) =
            accepted_manual_fixture_caller(&f).await;
        // A genuine exact pre-row marker is not a blanket latch for
        // independent contenders. The original retained Work, however,
        // keeps this accepted operation key even when no row was written.
        assert!(matches!(
            actual_manual_dispatch(&f, &replacement_caller, operation, &routine_id, None).await,
            Err(CurrentManualDispatchError::Work(
                RuntimeError::OperationOutcomeUnknown
            ))
        ));
        assert!(matches!(
            actual_manual_dispatch(
                &f,
                &replacement_caller,
                operation,
                &routine_id,
                Some("new-parameter")
            )
            .await,
            Err(CurrentManualDispatchError::Work(
                RuntimeError::OperationKeyMismatch
            ))
        ));
        assert_eq!(f.lifecycle.status().work.len(), 1);
        assert!(
            f.listener
                .owner()
                .routine_discovery_inventory(&f.host)
                .unwrap()
                == markers
        );
        assert!(!program.with_extension("started").exists());
        assert!(!program.with_extension("prompted").exists());
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_manual_dispatch_start_refusal_retains_original_fence() {
    use svode_core::routines::operational::read_run_by_id;
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    svode_testkit::write_executable(
        &program,
        r#"#!/bin/sh
printf 'entered\n' >> "$0.started"
exit 61
"#,
    )
    .unwrap();
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let operation = manual_operation(&f);
    let result = actual_manual_dispatch(&f, &caller, operation, &routine_id, None)
        .await
        .unwrap();
    let PreparedCurrentManualDispatch::StartUnconfirmed { record, .. } = result else {
        panic!("scoped process refusal must not fabricate a terminal or launched result");
    };
    assert_eq!(record.operation_key, Some(operation.key));
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let admitted = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted.admission, record.admission);
    assert!(admitted.execution_scope.is_some());
    assert!(admitted.terminal_status.is_none());
    assert!(admitted.first_prompt_at.is_none());
    assert!(admitted.scope_cessation_at.is_none());
    let markers = f
        .listener
        .owner()
        .routine_discovery_inventory(&f.host)
        .unwrap();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].routine_run_id(), admitted.routine_run_id);
    let retained = f.lifecycle.status();
    assert_eq!(retained.work.len(), 1);
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None)
            .await
            .unwrap(),
        PreparedCurrentManualDispatch::Existing(record) if *record == admitted
    ));
    assert_eq!(f.lifecycle.status(), retained);
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            == markers
    );
    assert_eq!(
        read_run_by_id(&pool, &admitted.routine_run_id)
            .await
            .unwrap(),
        Some(admitted)
    );
    assert_eq!(
        fs::read_to_string(program.with_extension("started")).unwrap(),
        "entered\n"
    );
    assert!(!program.with_extension("prompted").exists());
}

#[path = "project_host_current_automatic_acp_tests.rs"]
mod automatic_acp;

// Actual native one-shot prepared ACP through the common Routine Git group.
async fn await_current_fixture_prompt(program: &Path, prompt: &str) {
    let path = program.with_extension("prompted");
    let wire = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(wire) = fs::read_to_string(&path)
                && !wire.is_empty()
            {
                break wire;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(wire.lines().count(), 1);
    let wire: serde_json::Value = serde_json::from_str(wire.trim()).unwrap();
    assert_eq!(wire["params"]["sessionId"], "current-fixture-session");
    assert_eq!(wire["params"]["prompt"][0]["text"], prompt);
}

// Reuse the native wire fixture used by the original individual scoped
// peer tests, now launched by the actual current server's custom plan.
async fn current_native_custody_fixture(
    f: &RecoveryClaimFixture,
    change_root: bool,
) -> (local::AgentListener, PathBuf, PathBuf, PathBuf) {
    current_native_custody_fixture_with_mcp(f, change_root, None).await
}

async fn current_native_custody_fixture_with_mcp(
    f: &RecoveryClaimFixture,
    change_root: bool,
    mcp: Option<&Path>,
) -> (local::AgentListener, PathBuf, PathBuf, PathBuf) {
    use svode_agents::custom::CustomAgentDefinition;
    use svode_core::default_agent::DefaultAgent;
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../svode-runtime/tests/fixtures/exclusive_first_host.c");
    let program = f.config.join("native-provider");
    let replacement = f.config.join("native-replacement");
    #[cfg(target_os = "macos")]
    let compiler = "/usr/bin/clang";
    #[cfg(target_os = "linux")]
    let compiler = "/usr/bin/cc";
    for (binary, define) in [(&program, None), (&replacement, Some("-DROOT_REPLACEMENT"))] {
        let mut command = std::process::Command::new(compiler);
        command.arg("-O2");
        if let Some(define) = define {
            command.arg(define);
        }
        assert!(
            command
                .arg(&source)
                .arg("-o")
                .arg(binary)
                .status()
                .unwrap()
                .success()
        );
        #[cfg(target_os = "macos")]
        assert!(
            std::process::Command::new("/usr/bin/codesign")
                .args([
                    "--force",
                    "--sign",
                    "-",
                    "--timestamp=none",
                    "--identifier",
                    "app.svode.qa.routine-custody"
                ])
                .arg(binary)
                .status()
                .unwrap()
                .success()
        );
    }
    let trace = f.config.join("native-wire");
    let reply = f.config.join("native-reply");
    let change = f.config.join("native-change");
    let end = f.config.join("native-peer-end");
    if change_root {
        fs::write(&change, "change").unwrap();
    }
    let (custom, _) = f
        .placement
        .setup()
        .add_custom_agent(
            CustomAgentDefinition {
                name: "Native custody fixture".into(),
                command: program.to_str().unwrap().to_owned(),
                args: [&trace, &reply, &change, &replacement]
                    .into_iter()
                    .map(|p| p.to_str().unwrap().to_owned())
                    .collect(),
                env: {
                    let mut env = std::collections::BTreeMap::from([
                        (
                            "SVODE_FIXTURE_AGENT_SOCKET".into(),
                            f.config.join(".rt/as").to_str().unwrap().to_owned(),
                        ),
                        (
                            "SVODE_FIXTURE_PEER_END".into(),
                            end.to_str().unwrap().to_owned(),
                        ),
                        (
                            "SVODE_FIXTURE_R2_EXCHANGE".into(),
                            f.config.join("native-r2").to_str().unwrap().to_owned(),
                        ),
                    ]);
                    if let Some(mcp) = mcp {
                        let home = f.project.parent().unwrap().to_str().unwrap().to_owned();
                        env.extend([
                            (
                                "SVODE_FIXTURE_MCP_BINARY".into(),
                                mcp.to_str().unwrap().to_owned(),
                            ),
                            ("HOME".into(), home.clone()),
                            ("XDG_CONFIG_HOME".into(), home),
                            ("SVODE_PRODUCT_IDENTIFIER".into(), "config".into()),
                        ]);
                    }
                    env
                },
            },
            false,
        )
        .unwrap();
    f.placement
        .setup()
        .set_default_agent(Some(&DefaultAgent {
            agent: custom.id.agent_id().clone(),
            settings: vec![],
        }))
        .unwrap();
    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    (listener, f.config.join("native-reply.1"), end, trace)
}

async fn accept_current_fixture_peer(listener: &mut local::AgentListener) -> local::AcceptedAgent {
    tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
#[ignore = "requires native Unix compiler, same-account peer evidence and native Routine scope"]
async fn actual_prepared_server_current_custody_manual_live_peer_and_retained_receipt() {
    use svode_core::{
        git::versions::turns,
        routines::operational::{RoutineRunChangeResult, read_run_by_id},
    };
    use svode_runtime::project_runtime::{
        CurrentRoutinePromptResult, PreparedCurrentManualDispatch,
    };
    for change_root in [false, true] {
        let f = RecoveryClaimFixture::new_with_anchor(true).await;
        let (_, _, routine_id) = seed_current_fixture(&f).await;
        let (mut listener, reply, end, trace) =
            current_native_custody_fixture(&f, change_root).await;
        open_clean_current_fixture(&f).await;
        let (mut accepted, record, early, producer, liveness) = {
            let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
            let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
                actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                    .await
                    .unwrap()
            else {
                panic!("original scope");
            };
            let record = handoff.record().clone();
            let liveness = handoff.custody_liveness_for_test();
            assert!(liveness());
            let early = accept_current_fixture_peer(&mut listener).await;
            assert!(early.routine_publications().unwrap().is_empty());
            let mut publication = None;
            let CurrentRoutinePromptResult::Accepted(accepted) = handoff
                .accept_prompt(|p| {
                    assert!(f.lifecycle.accepted_routine_prompts().is_empty());
                    publication = Some(p);
                    Ok(())
                })
                .await
            else {
                panic!("actual prompt");
            };
            (accepted, record, early, publication.unwrap(), liveness)
            // Accepted must outlive the actual caller/preprompt borrows.
        };
        assert!(liveness());
        let late = accept_current_fixture_peer(&mut listener).await;
        assert_eq!(late.routine_publications().unwrap().len(), 1);
        assert_eq!(producer.native_root().is_none(), change_root);
        assert!(
            !early
                .matches_current_owned_routine_peer(
                    &producer,
                    &f.lifecycle,
                    f.listener.owner(),
                    f.placement.projects()
                )
                .await
        );
        let matches = || {
            late.matches_current_owned_routine_peer(
                &producer,
                &f.lifecycle,
                f.listener.owner(),
                f.placement.projects(),
            )
        };
        assert_eq!(matches().await, !change_root);
        let wait = accepted.begin_terminal_wait().await.unwrap();
        let mut wait = Box::pin(wait.observe());
        tokio::select! {
            _ = &mut wait => panic!("actual provider reply still gated"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), matches())
                .await
                .unwrap(),
            !change_root
        );
        let different_lifecycle = svode_runtime::lifecycle::Lifecycle::new(
            f.host.identity().instance_id,
            foreground_spec(vec![]).guarantees,
        );
        assert!(
            !late
                .matches_current_owned_routine_peer(
                    &producer,
                    &different_lifecycle,
                    f.listener.owner(),
                    f.placement.projects()
                )
                .await
        );
        let _foreign_stream = tokio::net::UnixStream::connect(f.config.join(".rt/as"))
            .await
            .unwrap();
        let foreign = accept_current_fixture_peer(&mut listener).await;
        assert!(
            !foreign
                .matches_current_owned_routine_peer(
                    &producer,
                    &f.lifecycle,
                    f.listener.owner(),
                    f.placement.projects()
                )
                .await
        );
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        let before = read_run_by_id(&pool, &record.routine_run_id)
            .await
            .unwrap()
            .unwrap();
        assert!(before.terminal_status.is_none());
        if !change_root {
            fs::remove_file(&f.alias).unwrap();
            std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
            assert!(!matches().await);
            fs::remove_file(&f.alias).unwrap();
            std::os::unix::fs::symlink(&f.project, &f.alias).unwrap();
            assert!(matches().await);
        }
        assert_eq!(f.lifecycle.status().work[0].id, producer.work_id());
        let key = accepted.git_key().to_owned();
        assert!(turns::work_for_turn(&key).is_some());
        sqlx::query("CREATE TRIGGER fixture_custody_failure BEFORE UPDATE OF terminal_status ON routine_runs WHEN NEW.terminal_status IS NOT NULL BEGIN SELECT RAISE(ABORT, 'fixture custody failure'); END").execute(&pool).await.unwrap();
        fs::write(reply, "done").unwrap();
        let observation = tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .unwrap();
        assert!(!matches().await);
        assert!(accepted.complete_terminal_wait(observation).await.is_err());
        assert_eq!(
            read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
            Some(before)
        );
        assert!(turns::work_for_turn(&key).is_some());
        assert!(liveness());
        sqlx::query("DROP TRIGGER fixture_custody_failure")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            accepted.observe_terminal().await.unwrap(),
            Some(RoutineRunChangeResult::Applied)
        );
        assert!(accepted.observe_terminal().await.is_err());
        let terminal = read_run_by_id(&pool, &record.routine_run_id)
            .await
            .unwrap()
            .unwrap();
        assert!(terminal.has_unreleased_execution_scope());
        assert_eq!(
            terminal.terminal_status,
            Some(svode_core::routines::model::RoutineRunTerminalStatus::Done)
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
            while turns::work_for_turn(&key).is_some() || turns::holds(&f.project) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(!matches().await);
        drop(accepted);
        assert!(
            liveness(),
            "same holder must remain in retained original Work"
        );
        assert_eq!(f.lifecycle.status().work[0].id, producer.work_id());
        fs::write(end, "end").unwrap();
        f.placement.agents().shutdown().await;
        drop(f);
        tokio::time::timeout(Duration::from_secs(5), async {
            while liveness() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("original holder must not form a strong Lifecycle/placement cycle");
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_prompt_manual_original_git_work_and_callback() {
    use svode_core::{
        git::versions::turns,
        routines::{
            model::RoutineRunTerminalStatus,
            operational::{RoutineRunChangeResult, read_run_by_id},
        },
    };
    use svode_runtime::project_runtime::{
        CurrentRoutinePromptResult, PreparedCurrentManualDispatch,
    };

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    let cli = f.placement.git_runtime().require_cli().unwrap();
    fs::write(f.project.join("Before.md"), "Initial content\n").unwrap();
    for args in [
        vec!["add", "Before.md"],
        vec!["commit", "-m", "Initial content"],
    ] {
        assert_eq!(
            cli.exec_redacted(&f.project, &args)
                .await
                .unwrap()
                .exit_code,
            0
        );
    }
    svode_core::git::policy::write_user_policy(
        &f.project,
        &svode_core::git::policy::GitUserPolicy {
            auto_commit_content: true,
            ..Default::default()
        },
    )
    .unwrap();
    fs::write(f.project.join("Before.md"), "Prior Routine content\n").unwrap();
    fs::write(program.with_extension("write-result"), "").unwrap();
    fs::write(program.with_extension("hold-prompt"), "").unwrap();
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("original native scope");
    };
    let prompt = handoff.prompt().to_owned();
    let record = handoff.record().clone();
    let scoped_id = record
        .admission
        .as_ref()
        .unwrap()
        .execution_scope_id
        .unwrap();
    let work_id = handoff.work_id();
    let session = handoff.session().clone();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    assert!(!turns::holds(&f.project));
    let mut observed = None;
    let accepted = handoff
        .accept_prompt(|producer| {
            assert_eq!(producer.scope().routine_run_id, record.routine_run_id);
            assert_eq!(producer.scope_id(), scoped_id);
            assert_eq!(producer.work_id(), work_id);
            assert_eq!(producer.session(), &session);
            assert!(f.lifecycle.accepted_routine_prompts().is_empty());
            observed = Some(producer);
            Ok(())
        })
        .await;
    let CurrentRoutinePromptResult::Accepted(mut accepted) = accepted else {
        match accepted {
            CurrentRoutinePromptResult::Refused(refused) => {
                panic!("actual prompt refused: {}", refused.detail)
            }
            _ => unreachable!(),
        }
    };
    let observed = observed.unwrap();
    assert_eq!(accepted.turn_id(), observed.turn_id());
    // The actual provider is held by the disposable fixture marker
    // until the live publication is observed before its reply.
    await_current_fixture_prompt(&program, &prompt).await;
    let publications = f.lifecycle.accepted_routine_prompts();
    assert_eq!(publications.len(), 1);
    assert_eq!(publications[0].turn_id(), observed.turn_id());
    assert_eq!(publications[0].work_id(), work_id);
    assert_eq!(publications[0].scope_id(), scoped_id);
    assert!(f.lifecycle.accepted_exclusive_turns().is_empty());
    assert!(accepted.git_key().starts_with("routine:"));
    assert!(turns::work_for_turn(accepted.git_key()).is_some());
    let wait = accepted.begin_terminal_wait().await.unwrap();
    let mut wait = Box::pin(wait.observe());
    tokio::select! {
        _ = &mut wait => panic!("receipt became ready before provider reply"),
        _ = tokio::time::sleep(Duration::from_millis(20)) => {}
    }
    assert!(accepted.begin_terminal_wait().await.is_err());
    assert!(accepted.observe_terminal().await.is_err());
    assert_eq!(f.lifecycle.accepted_routine_prompts().len(), 1);
    fs::remove_file(program.with_extension("hold-prompt")).unwrap();
    let show = cli
        .exec_redacted(&f.project, &["show", "HEAD:Before.md"])
        .await
        .unwrap();
    assert_eq!(show.exit_code, 0);
    assert_eq!(show.stdout.trim(), "Prior Routine content");
    assert_eq!(
        fs::read_to_string(f.project.join("RoutineResult.md")).unwrap(),
        "Routine result\n"
    );
    // Existing common group still owns the actual provider's filesystem
    // effect; a generic background close cannot split off its version.
    f.placement
        .git_service()
        .close_versions(std::slice::from_ref(&f.project))
        .await;
    assert_ne!(
        cli.exec_redacted(&f.project, &["show", "HEAD:RoutineResult.md"])
            .await
            .unwrap()
            .exit_code,
        0
    );
    let bound = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bound.admission, record.admission);
    assert_eq!(
        bound.source_session_id.as_deref(),
        Some("current-fixture-session")
    );
    assert!(bound.execution_scope.is_some());
    assert!(bound.first_prompt_at.is_none());
    assert!(bound.terminal_status.is_none());
    assert!(bound.scope_cessation_at.is_none());
    assert_eq!(f.lifecycle.status().work[0].id, work_id);
    assert_eq!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .len(),
        1
    );
    // Acceptance does not close the Routine's original Version group,
    // even after the actual scoped task has received a protocol response.
    assert!(turns::work_for_turn(accepted.git_key()).is_some());
    let observation = tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap();
    assert!(f.lifecycle.accepted_routine_prompts().is_empty());
    assert!(turns::work_for_turn(accepted.git_key()).is_some());
    assert_eq!(
        accepted.complete_terminal_wait(observation).await.unwrap(),
        Some(RoutineRunChangeResult::Applied)
    );
    assert!(f.lifecycle.accepted_routine_prompts().is_empty());
    let terminal = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        terminal.terminal_status,
        Some(RoutineRunTerminalStatus::Done)
    );
    assert!(terminal.first_prompt_at.is_some());
    assert!(terminal.has_unreleased_execution_scope());
    assert_eq!(terminal.admission, record.admission);
    // Ordinary completion closes precisely the period that held the
    // provider's content, without waiting for process-scope cessation.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let result = cli
                .exec_redacted(&f.project, &["show", "HEAD:RoutineResult.md"])
                .await
                .unwrap();
            if result.exit_code == 0 && !turns::holds(&f.project) {
                assert_eq!(result.stdout.trim(), "Routine result");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(!turns::holds(&f.project));
    assert!(turns::work_for_turn(accepted.git_key()).is_none());
    assert!(accepted.observe_terminal().await.is_err());
    assert_eq!(
        accepted.release_after_process_cessation().await.unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert!(matches!(
        current_preflight(&f, current_manual(&routine_id, None)).await.unwrap(),
        CurrentRoutineDispatch::Fenced(CurrentRoutineFence::RetainedExecution(row)) if *row == terminal
    ));
    assert_eq!(
        read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
        Some(terminal)
    );
    assert_eq!(f.lifecycle.status().work[0].id, work_id);
    assert_eq!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_prompt_terminal_cancel_error_and_loss() {
    use svode_core::{
        git::versions::turns,
        routines::{
            model::{RoutineRunReasonCode, RoutineRunTerminalStatus},
            operational::{RoutineRunChangeResult, read_run_by_id},
        },
    };
    use svode_runtime::project_runtime::{
        CurrentRoutinePromptResult, PreparedCurrentManualDispatch,
    };

    for (mode, expected, reason) in [
        (
            "cancelled",
            Some(RoutineRunTerminalStatus::Stopped),
            Some(RoutineRunReasonCode::Cancelled),
        ),
        (
            "error",
            Some(RoutineRunTerminalStatus::Failed),
            Some(RoutineRunReasonCode::AgentError),
        ),
        ("lost", None, None),
    ] {
        let f = RecoveryClaimFixture::new_with_anchor(true).await;
        let (_, program, routine_id) = seed_current_fixture(&f).await;
        fs::write(program.with_extension("terminal-mode"), mode).unwrap();
        open_clean_current_fixture(&f).await;
        let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
            actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                .await
                .unwrap()
        else {
            panic!("original native scope");
        };
        let prompt = handoff.prompt().to_owned();
        let record = handoff.record().clone();
        let work_id = handoff.work_id();
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        let CurrentRoutinePromptResult::Accepted(mut accepted) =
            handoff.accept_prompt(|_| Ok(())).await
        else {
            panic!("actual original prompt");
        };
        await_current_fixture_prompt(&program, &prompt).await;
        let outcome = accepted.observe_terminal().await;
        let current = read_run_by_id(&pool, &record.routine_run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.terminal_status, expected, "{mode}");
        assert_eq!(current.reason_code, reason, "{mode}");
        if expected.is_some() {
            assert_eq!(outcome.unwrap(), Some(RoutineRunChangeResult::Applied));
            assert!(current.first_prompt_at.is_some());
            tokio::time::timeout(Duration::from_secs(15), async {
                while turns::work_for_turn(accepted.git_key()).is_some() || turns::holds(&f.project)
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            assert!(turns::work_for_turn(accepted.git_key()).is_none());
        } else {
            // A closed transport has no ordinary terminal receipt, even
            // if the root process is already gone.
            assert!(!matches!(
                outcome,
                Ok(Some(
                    RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled
                ))
            ));
            assert!(current.first_prompt_at.is_none());
            assert!(turns::work_for_turn(accepted.git_key()).is_some());
        }
        assert!(current.has_unreleased_execution_scope());
        assert!(accepted.observe_terminal().await.is_err());
        assert_eq!(f.lifecycle.status().work[0].id, work_id);
        assert_eq!(
            f.listener
                .owner()
                .routine_discovery_inventory(&f.host)
                .unwrap()
                .len(),
            1
        );
        assert!(matches!(
            accepted.release_after_process_cessation().await,
            Ok(RoutineRunChangeResult::InvalidTransition) | Err(_)
        ));
        assert_eq!(
            read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
            Some(current)
        );
        // Test cleanup of the deliberately unresolved ordinary group,
        // not a successful receipt, execution release or replay.
        if expected.is_none() {
            f.placement
                .git_service()
                .end_turn_later_holding(accepted.git_key().to_owned(), None);
        }
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_prompt_terminal_refuses_stale_source_and_retries_only_receipt()
 {
    use svode_core::{
        git::versions::turns,
        routines::{
            model::RoutineRunTerminalStatus,
            operational::{RoutineRunChangeResult, read_run_by_id},
        },
    };
    use svode_runtime::project_runtime::{
        CurrentRoutinePromptResult, PreparedCurrentManualDispatch,
    };

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("original native scope");
    };
    let prompt = handoff.prompt().to_owned();
    let record = handoff.record().clone();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let CurrentRoutinePromptResult::Accepted(mut accepted) =
        handoff.accept_prompt(|_| Ok(())).await
    else {
        panic!("actual original prompt");
    };
    await_current_fixture_prompt(&program, &prompt).await;
    let before = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    let retained = f.lifecycle.status();
    assert_eq!(
        accepted.release_after_process_cessation().await.unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    assert!(accepted.observe_terminal().await.is_err());
    // Before original receipt readback schedules Git close, release is
    // prohibited even on stale source. It cannot consume the receipt or
    // original Work or attempt the native release.
    assert_eq!(
        accepted.release_after_process_cessation().await.unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(f.lifecycle.status(), retained);
    assert!(turns::work_for_turn(accepted.git_key()).is_some());
    assert_eq!(
        read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
        Some(before.clone())
    );
    assert!(!database_path(&f.replacement).exists());
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.project, &f.alias).unwrap();

    // Observe the existing native ownership transaction while the exact
    // same SQLite writer is deliberately held. The stale registration
    // appears *after* the live marked receipt's outer source check.
    let writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.config.join(".rt/p"))
        .unwrap();
    let mut observation = Box::pin(accepted.observe_terminal());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                _ = &mut observation => panic!("terminal observation escaped the held writer"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
            match lock.try_lock() {
                Ok(()) => lock.unlock().unwrap(),
                Err(std::fs::TryLockError::WouldBlock) => break,
                Err(error) => panic!("native namespace probe: {error:?}"),
            }
        }
    })
    .await
    .unwrap();
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    writer.rollback().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(10), &mut observation)
            .await
            .unwrap()
            .is_err()
    );
    drop(observation);
    assert!(turns::work_for_turn(accepted.git_key()).is_some());
    assert_eq!(
        read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
        Some(before.clone())
    );
    assert!(!database_path(&f.replacement).exists());
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.project, &f.alias).unwrap();

    sqlx::query("CREATE TRIGGER fixture_terminal_failure BEFORE UPDATE OF terminal_status ON routine_runs WHEN NEW.terminal_status IS NOT NULL BEGIN SELECT RAISE(ABORT, 'fixture terminal failure'); END")
        .execute(&pool).await.unwrap();
    assert!(accepted.observe_terminal().await.is_err());
    assert_eq!(
        accepted.release_after_process_cessation().await.unwrap(),
        RoutineRunChangeResult::InvalidTransition
    );
    assert_eq!(f.lifecycle.status(), retained);
    assert!(turns::work_for_turn(accepted.git_key()).is_some());
    let pending = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending, before);
    assert!(pending.has_unreleased_execution_scope());
    sqlx::query("DROP TRIGGER fixture_terminal_failure")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        accepted.observe_terminal().await.unwrap(),
        Some(RoutineRunChangeResult::Applied)
    );
    let terminal = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        terminal.terminal_status,
        Some(RoutineRunTerminalStatus::Done)
    );
    assert!(terminal.has_unreleased_execution_scope());
    tokio::time::timeout(Duration::from_secs(15), async {
        while turns::work_for_turn(accepted.git_key()).is_some() || turns::holds(&f.project) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(turns::work_for_turn(accepted.git_key()).is_none());
    assert!(accepted.observe_terminal().await.is_err());
    assert_eq!(
        read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
        Some(terminal)
    );
    // Retry used the one retained opaque receipt, not another provider call.
    await_current_fixture_prompt(&program, &prompt).await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_prompt_manual_changed_selection_no_send() {
    use svode_core::{
        git::{access::ACCESS_STORE_FILE, versions::turns},
        routines::{
            model::RoutineRunTerminalStatus,
            operational::{RoutineRunChangeResult, read_run_by_id},
        },
    };
    use svode_runtime::project_runtime::{
        CurrentRoutinePromptResult, PreparedCurrentManualDispatch,
    };

    for changed in [
        "definition",
        "actor",
        "access",
        "repository",
        "db",
        "origin",
    ] {
        let f = RecoveryClaimFixture::new_with_anchor(true).await;
        let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
        open_clean_current_fixture(&f).await;
        let (client, server, caller) = accepted_manual_fixture_caller(&f).await;
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
            actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                .await
                .unwrap()
        else {
            panic!("original native scope");
        };
        let record = handoff.record().clone();
        let work_id = handoff.work_id();
        // A detached admitting caller must not hide stale source/actor
        // detection: each changed fact still forbids the original prompt.
        drop((client, server, caller));
        let db = database_path(&f.project);
        let parked = f.config.join("old-routines.db");
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        match changed {
            "definition" => {
                definition.body.push_str(" changed");
                fs::write(
                    f.project.join(".routines/review.md"),
                    parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
                )
                .unwrap();
            }
            "actor" => f.placement.setup().set_default_agent(None).unwrap(),
            "access" => {
                let cli = f.placement.git_runtime().require_cli().unwrap();
                f.placement
                    .actor_access()
                    .invalidate(&cli, &f.project)
                    .await
                    .unwrap();
                // The current publication must be a distinct generation;
                // its semantics alone cannot refresh the original.
                let _ = f
                    .placement
                    .actor_access()
                    .record_writable_evidence(&cli, &f.project, &f.config.join(ACCESS_STORE_FILE))
                    .await
                    .unwrap();
            }
            "repository" => {
                let git = f.project.join(".git");
                fs::rename(&git, f.config.join("old-git")).unwrap();
                let cli = f.placement.git_runtime().require_cli().unwrap();
                assert_eq!(
                    cli.exec_redacted(&f.project, &["init"])
                        .await
                        .unwrap()
                        .exit_code,
                    0
                );
            }
            "db" => fs::rename(&db, &parked).unwrap(),
            "origin" => {
                let bound = f
                    .config
                    .join("session-origins")
                    .join(f.host.identity().machine.id.to_string())
                    .join(
                        f.host
                            .embedded_connection()
                            .identity()
                            .participant_id
                            .to_string(),
                    )
                    .join("bound");
                fs::remove_dir_all(bound).unwrap();
            }
            _ => unreachable!(),
        }
        let CurrentRoutinePromptResult::Refused(refusal) = handoff
            .accept_prompt(|_| {
                panic!("changed prepared input cannot reach actual admission callback")
            })
            .await
        else {
            panic!("refuse changed {changed}");
        };
        assert_eq!(refusal.record().routine_run_id, record.routine_run_id);
        assert!(!program.with_extension("prompted").exists(), "{changed}");
        assert!(!turns::holds(&f.project), "{changed}");
        if matches!(changed, "db" | "origin") {
            if changed == "db" {
                assert!(!db.try_exists().unwrap());
            }
            assert!(refusal.settle_no_send_refusal().await.is_err());
            if changed == "db" {
                // Neither refusal may recreate the store. Restore the original
                // inode before readback, which can open a fresh pool connection.
                assert!(!db.try_exists().unwrap());
                fs::rename(&parked, &db).unwrap();
            }
        }
        let bound = read_run_by_id(&pool, &record.routine_run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bound.admission, record.admission);
        assert!(bound.first_prompt_at.is_none());
        assert!(bound.scope_cessation_at.is_none());
        if matches!(changed, "db" | "origin") {
            assert!(bound.terminal_status.is_none(), "{changed}");
        } else {
            assert_eq!(
                bound.terminal_status,
                Some(RoutineRunTerminalStatus::Failed),
                "{changed}"
            );
            assert!(
                matches!(
                    refusal.ready_abort,
                    Some(Ok(RoutineRunChangeResult::Applied))
                ),
                "{changed}: {:?}; {}",
                refusal.ready_abort,
                refusal.detail
            );
        }
        assert_eq!(f.lifecycle.status().work[0].id, work_id);
        assert_eq!(
            f.listener
                .owner()
                .routine_discovery_inventory(&f.host)
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_prompt_manual_actual_callback_no_send() {
    use svode_core::routines::{
        model::RoutineRunTerminalStatus,
        operational::{RoutineRunChangeResult, read_run_by_id},
    };
    use svode_runtime::project_runtime::{
        CurrentRoutinePromptResult, PreparedCurrentManualDispatch,
    };

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("original native scope");
    };
    let liveness = handoff.custody_liveness_for_test();
    assert!(liveness());
    let record = handoff.record().clone();
    let work_id = handoff.work_id();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let mut callback = false;
    let CurrentRoutinePromptResult::Refused(refusal) = handoff
        .accept_prompt(|producer| {
            assert_eq!(producer.work_id(), work_id);
            callback = true;
            Err(svode_agents::AgentRuntimeError::WriterRequired)
        })
        .await
    else {
        panic!("actual callback refusal");
    };
    assert!(callback);
    assert!(f.lifecycle.accepted_routine_prompts().is_empty());
    assert!(refusal.ready_abort.is_none());
    assert_eq!(
        refusal.settle_no_send_refusal().await.unwrap(),
        RoutineRunChangeResult::Settled
    );
    let bound = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bound.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert_eq!(
        bound.source_session_id.as_deref(),
        Some("current-fixture-session")
    );
    assert!(bound.first_prompt_at.is_none());
    assert!(bound.scope_cessation_at.is_none());
    assert!(!program.with_extension("prompted").exists());
    assert_eq!(f.lifecycle.status().work[0].id, work_id);
    assert_eq!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .len(),
        1
    );
    drop(refusal);
    assert!(
        !liveness(),
        "a refused actual callback never attaches custody to retained Work"
    );
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_prompt_manual_git_refusal_is_exact_no_send() {
    use svode_core::{
        git::{
            version_context::{AuthorSource, scope_project},
            versions::turns,
        },
        routines::{
            model::RoutineRunTerminalStatus,
            operational::{RoutineRunChangeResult, read_run_by_id},
        },
        runtime::identity::{ParticipantProfile, ProfileSnapshot},
    };
    use svode_runtime::project_runtime::{
        CurrentRoutinePromptResult, PreparedCurrentManualDispatch,
    };

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("original native scope");
    };
    let record = handoff.record().clone();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let cli = f.placement.git_runtime().require_cli().unwrap();
    for args in [
        vec!["add", "-A"],
        vec!["commit", "-m", "Clean isolated fixture"],
    ] {
        let result = cli.exec_redacted(&f.project, &args).await.unwrap();
        assert_eq!(result.exit_code, 0, "{args:?}: {}", result.stderr);
    }
    let status = cli
        .exec_redacted(&f.project, &["status", "--porcelain"])
        .await
        .unwrap();
    assert!(status.stdout.trim().is_empty(), "{}", status.stdout);
    // Another existing legitimate Version period with a different author.
    // The prepared Routine cannot annex it or admit a prompt on conflict.
    let prior = f
        .placement
        .git_runtime()
        .version_work(AuthorSource::Participant(ProfileSnapshot {
            participant_id: "38c358b7-2fc5-4b1f-9a48-e60ae0d1b571".parse().unwrap(),
            profile: Some(ParticipantProfile {
                name: "Fixture".into(),
                email: "fixture@example.test".into(),
            }),
            revision: "38c358b7-2fc5-4b1f-9a48-e60ae0d1b572".parse().unwrap(),
        }));
    let (prior_key, _) = scope_project(
        f.project.clone(),
        prior.scope(async {
            prior.admit([f.project.clone()]).await.unwrap();
            f.placement
                .git_service()
                .routine_began(&f.project)
                .await
                .unwrap()
        }),
    )
    .await;
    let CurrentRoutinePromptResult::Refused(refusal) = handoff
        .accept_prompt(|_| panic!("Git preparation failed before any scoped prompt"))
        .await
    else {
        panic!("actual incompatible Version period must refuse");
    };
    assert!(
        matches!(
            refusal.ready_abort,
            Some(Ok(RoutineRunChangeResult::Applied))
        ),
        "{:?}; {}",
        refusal.ready_abort,
        refusal.detail,
    );
    assert!(turns::work_for_turn(&prior_key).is_some());
    let bound = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bound.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert!(bound.first_prompt_at.is_none());
    assert!(bound.scope_cessation_at.is_none());
    assert!(!program.with_extension("prompted").exists());
    assert_eq!(f.lifecycle.status().work.len(), 1);
    assert_eq!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .len(),
        1
    );
    f.placement
        .git_service()
        .end_turn_later_holding(prior_key, None);
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_prompt_manual_rechecks_after_real_link_wait() {
    use svode_core::{
        git::versions::turns,
        routines::{
            model::RoutineRunTerminalStatus,
            operational::{RoutineRunChangeResult, read_run_by_id},
        },
    };
    use svode_runtime::project_runtime::{
        CurrentRoutinePromptResult, PreparedCurrentManualDispatch,
    };

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
    // The default policy does not hold content/system groups even when
    // a Routine has a VersionWork. Enable real content grouping for this
    // fixture's assertion and give Git a clean original committed base.
    let cli = f.placement.git_runtime().require_cli().unwrap();
    for args in [
        vec!["add", "-A"],
        vec!["commit", "-m", "Initial link-wait fixture"],
    ] {
        let result = cli.exec_redacted(&f.project, &args).await.unwrap();
        assert_eq!(result.exit_code, 0, "{args:?}: {}", result.stderr);
    }
    svode_core::git::policy::write_user_policy(
        &f.project,
        &svode_core::git::policy::GitUserPolicy {
            auto_commit_content: true,
            ..Default::default()
        },
    )
    .unwrap();
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(mut handoff) =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("original native scope");
    };
    let record = handoff.record().clone();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    // Warm the existing verified pool before taking its writer. Otherwise
    // a new connection may initialize its WAL pragma behind that writer,
    // and a fixture reader acquiring it can extend the lock past timeout.
    let mut connections = Vec::new();
    for _ in 0..4 {
        connections.push(pool.acquire().await.unwrap());
    }
    drop(connections);
    let mut writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let link_wait = std::sync::Arc::new(tokio::sync::Notify::new());
    handoff.observe_link_wait_for_test(link_wait.clone());
    let accept = handoff.accept_prompt(|_| panic!("changed catalog after Git/SQLite wait"));
    let change = async {
        // The exact original LinkSession future actually polled Pending
        // with our writer held. No pool-idle estimate or synthetic proof.
        tokio::time::timeout(Duration::from_secs(15), link_wait.notified())
            .await
            .unwrap();
        assert!(turns::holds(&f.project));
        // Read the original row on the held writer; never acquire another
        // connection while the actual two writers contend.
        let linked: Option<String> =
            sqlx::query_scalar("SELECT source_session_id FROM routine_runs WHERE routine_run_id=?")
                .bind(&record.routine_run_id)
                .fetch_one(&mut *writer)
                .await
                .unwrap();
        assert!(linked.is_none());
        assert!(!program.with_extension("prompted").exists());
        definition.body.push_str(" changed after Git group");
        fs::write(
            f.project.join(".routines/review.md"),
            parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
        )
        .unwrap();
        writer.rollback().await.unwrap();
    };
    let (result, ()) = tokio::join!(accept, change);
    let CurrentRoutinePromptResult::Refused(refusal) = result else {
        panic!("actual post-wait refusal");
    };
    assert_eq!(
        refusal.detail,
        svode_runtime::routine_execution::boot_witness::RoutineBootRecoveryError::WrongScope
            .to_string(),
        "the actual link must have completed before the changed selection refused"
    );
    assert!(
        matches!(
            refusal.ready_abort,
            Some(Ok(RoutineRunChangeResult::Applied))
        ),
        "{:?}; {}",
        refusal.ready_abort,
        refusal.detail,
    );
    let bound = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bound.terminal_status,
        Some(RoutineRunTerminalStatus::Failed)
    );
    assert!(bound.first_prompt_at.is_none());
    assert!(bound.scope_cessation_at.is_none());
    assert!(!program.with_extension("prompted").exists());
    assert_eq!(f.lifecycle.status().work.len(), 1);
    assert_eq!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .len(),
        1
    );
    tokio::time::timeout(Duration::from_secs(15), async {
        while turns::holds(&f.project) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

// Observe the original session close separately from the native scope
// evidence. Polling here is only test readback of a detached executor.
async fn await_current_task_close(
    f: &RecoveryClaimFixture,
    pool: &sqlx::SqlitePool,
    record: &svode_core::routines::model::RoutineRunRecord,
    publication: &svode_runtime::routine_execution::boot_witness::RoutinePromptProducer,
    key: &str,
) -> svode_core::routines::model::RoutineRunRecord {
    use svode_agents::activity::ConnectionState;
    use svode_core::{
        git::versions::turns,
        routines::{model::RoutineRunTerminalStatus, operational::read_run_by_id},
    };
    let runtime = f.placement.agents().runtime();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let row = read_run_by_id(pool, &record.routine_run_id)
                .await
                .unwrap()
                .unwrap();
            if row.terminal_status.is_some()
                && runtime
                    .watch(publication.session())
                    .unwrap()
                    .snapshot
                    .connection
                    == ConnectionState::Closed
                && turns::work_for_turn(key).is_none()
                && !turns::holds(&f.project)
            {
                // The exact duplicate-refusal lookup also synchronizes
                // with the custody lock if native release is still running.
                assert!(
                    f.placement
                        .retry_current_routine_task_receipt(publication)
                        .await
                        .is_err()
                );
                let row = read_run_by_id(pool, &record.routine_run_id)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(row.terminal_status, Some(RoutineRunTerminalStatus::Done));
                assert!(row.first_prompt_at.is_some());
                assert_eq!(row.admission, record.admission);
                return row;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

fn assert_current_task_scope_released(
    f: &RecoveryClaimFixture,
    record: &svode_core::routines::model::RoutineRunRecord,
) {
    assert!(record.scope_cessation_at.is_some());
    assert!(!record.has_unreleased_execution_scope());
    assert!(f.lifecycle.status().work.is_empty());
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
}

fn assert_current_task_scope_fence(
    f: &RecoveryClaimFixture,
    record: &svode_core::routines::model::RoutineRunRecord,
    work_id: u64,
) {
    let marks = f
        .listener
        .owner()
        .routine_discovery_inventory(&f.host)
        .unwrap();
    // Missing ordinary receipt or unknown scope/row clearance retains the
    // fence. Closing or dropping the owner alone is never proof.
    assert!(record.has_unreleased_execution_scope());
    assert_eq!(f.lifecycle.status().work[0].id, work_id);
    assert_eq!(marks.len(), 1);
    assert!(
        !f.lifecycle
            .stop_for_update(Some(&f.lifecycle.status().confirmation))
    );
    assert!(record.scope_cessation_at.is_none());
}

#[tokio::test]
#[ignore = "requires native Unix compiler, same-account peer evidence and native Routine scope"]
async fn actual_prepared_server_current_task_manual_detached_caller_and_join_handle() {
    use svode_core::{
        git::versions::turns,
        routines::{
            model::{RoutineManualProjection, RoutineManualRequest, RoutineRunInitiator},
            operational::read_run_by_key,
        },
    };
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    let (mut listener, reply, _end, trace) = current_native_custody_fixture(&f, false).await;
    open_clean_current_fixture(&f).await;
    // A separate ordinary connection is held in the exact same runtime.
    // Closing the original Routine must not shut this one down.
    let runtime = f.placement.agents().runtime();
    let unrelated = runtime
        .acquire(svode_agents::AcpLaunch {
            agent: "unrelated-fixture".into(),
            program,
            args: vec![],
            environment: None,
            env: Default::default(),
            cwd: f.project.clone(),
            acp_id_is_native: true,
            lists_catalog: false,
            read_only_open: false,
            reads_during_external_turn: false,
            writer_refusal: None,
            session_per_connection: false,
            keeps_loaded_sessions: false,
            draft_session: Default::default(),
        })
        .await
        .unwrap();
    let operation = manual_operation(&f);
    let CurrentRoutineDispatch::Ready(neutral) =
        current_preflight(&f, current_manual(&routine_id, None))
            .await
            .unwrap()
    else {
        panic!("fixture ready");
    };
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let (handoff, record, work_id) = {
        let (client, server, caller) = accepted_manual_fixture_caller(&f).await;
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) = actual_manual_dispatch(
            &f,
            &caller,
            operation,
            &routine_id,
            Some(&neutral.fingerprint),
        )
        .await
        .unwrap() else {
            panic!("actual original scope");
        };
        let record = handoff.record().clone();
        let metadata = record.admission.as_ref().unwrap();
        assert_eq!(
            metadata.initiator,
            RoutineRunInitiator::Explicit {
                caller: caller.identity()
            }
        );
        assert_eq!(
            metadata.manual_request,
            Some(RoutineManualRequest {
                projection: RoutineManualProjection::Interface,
                expected_fingerprint: Some(neutral.fingerprint.clone()),
            })
        );
        let committed = read_run_by_key(&pool, &current_descriptor(), &routine_id, operation.key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(committed.admission, record.admission);
        assert_eq!(committed.routine_run_id, record.routine_run_id);
        assert!(committed.execution_scope.is_some());
        assert!(committed.first_prompt_at.is_none());
        let work_id = handoff.work_id();
        // Both native streams and the original accepted caller are dropped
        // before the first prompt or task ownership transfer.
        drop((client, server, caller));
        (handoff, record, work_id)
    };
    let early = accept_current_fixture_peer(&mut listener).await;
    assert!(
        !fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .any(|line| line == "session/prompt")
    );
    let (publication, key) = {
        let CurrentRoutineTaskStart::Accepted {
            publication,
            git_key,
            completion,
        } = f
            .placement
            .start_current_routine_task(handoff)
            .await
            .unwrap()
        else {
            panic!("actual original prompt");
        };
        assert_eq!(publication.work_id(), work_id);
        drop(completion);
        (publication, git_key)
        // No caller or JoinHandle owns the Work now.
    };
    let late = accept_current_fixture_peer(&mut listener).await;
    // The actual response is still gated: allow the executor to enter
    // its waiter before requiring a live native peer check under timeout.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let matches = || {
        late.matches_current_owned_routine_peer(
            &publication,
            &f.lifecycle,
            f.listener.owner(),
            f.placement.projects(),
        )
    };
    assert!(
        !early
            .matches_current_owned_routine_peer(
                &publication,
                &f.lifecycle,
                f.listener.owner(),
                f.placement.projects()
            )
            .await
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(5), matches())
            .await
            .unwrap()
    );
    let assert_unverified = |result| {
        assert!(matches!(
            result,
            Err(RuntimeError::Operation { code, evidence })
                if code == "AGENT_CALLER_ORIGIN_UNVERIFIED"
                    && evidence == serde_json::json!({
                        "message": "The origin of this automatic Agent call could not be verified."
                    })
        ));
    };
    assert_unverified(f.placement.classify_automatic_agent_origin(&early).await);
    let late_cut = late.routine_publications().unwrap();
    assert_eq!(late_cut.len(), 1);
    let Ok(local::AcceptedNativeCandidate::Routine(selected)) =
        f.placement.classify_automatic_agent_origin(&late).await
    else {
        panic!("actual protected Routine task must be the unique native candidate");
    };
    assert!(std::ptr::eq(selected, &late_cut[0]));
    assert_eq!(selected.work_id(), publication.work_id());
    let _foreign_stream = tokio::net::UnixStream::connect(f.config.join(".rt/as"))
        .await
        .unwrap();
    let foreign = accept_current_fixture_peer(&mut listener).await;
    assert_eq!(foreign.routine_publications().unwrap().len(), 1);
    assert_unverified(f.placement.classify_automatic_agent_origin(&foreign).await);
    assert!(turns::work_for_turn(&key).is_some());
    assert!(matches!(
        f.placement.retry_current_routine_task_receipt(&publication).await,
        Err(svode_runtime::routine_execution::boot_witness::RoutineBootRecoveryError::TurnUnavailable)
    ));
    assert!(
        matches().await,
        "retry cannot revoke or acquire the live prompt"
    );
    fs::write(reply, "done").unwrap();
    let row = await_current_task_close(&f, &pool, &record, &publication, &key).await;
    assert!(!matches().await);
    assert_unverified(f.placement.classify_automatic_agent_origin(&late).await);
    assert!(unrelated.is_open());
    assert_eq!(
        fs::read_to_string(trace)
            .unwrap()
            .lines()
            .filter(|line| *line == "session/prompt")
            .count(),
        1
    );
    assert!(
        f.placement
            .retry_current_routine_task_receipt(&publication)
            .await
            .is_err()
    );
    assert_current_task_scope_released(&f, &row);
    f.placement.agents().shutdown().await;
}

#[tokio::test]
#[ignore = "requires native Unix compiler, same-account peer evidence and native Routine scope"]
async fn actual_prepared_server_current_task_retained_receipt_only_after_work_drop() {
    use svode_agents::activity::ConnectionState;
    use svode_core::{
        git::versions::turns,
        routines::operational::{RoutineRunChangeResult, read_run_by_id},
    };
    use svode_runtime::{
        project_runtime::PreparedCurrentManualDispatch,
        routine_execution::boot_witness::RoutineBootRecoveryError,
    };
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, _, routine_id) = seed_current_fixture(&f).await;
    let (mut listener, reply, _end, trace) = current_native_custody_fixture(&f, false).await;
    open_clean_current_fixture(&f).await;
    let (record, publication, key, completion, liveness) = {
        let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
            actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                .await
                .unwrap()
        else {
            panic!("actual original scope");
        };
        let record = handoff.record().clone();
        let liveness = handoff.custody_liveness_for_test();
        let _early = accept_current_fixture_peer(&mut listener).await;
        let CurrentRoutineTaskStart::Accepted {
            publication,
            git_key,
            completion,
        } = f
            .placement
            .start_current_routine_task(handoff)
            .await
            .unwrap()
        else {
            panic!("actual original prompt");
        };
        (record, publication, git_key, completion, liveness)
    };
    let late = accept_current_fixture_peer(&mut listener).await;
    let matches = || {
        late.matches_current_owned_routine_peer(
            &publication,
            &f.lifecycle,
            f.listener.owner(),
            f.placement.projects(),
        )
    };
    assert!(matches().await);
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let before = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("CREATE TRIGGER fixture_task_failure BEFORE UPDATE OF terminal_status ON routine_runs WHEN NEW.terminal_status IS NOT NULL BEGIN SELECT RAISE(ABORT, 'fixture task failure'); END").execute(&pool).await.unwrap();
    fs::write(reply, "done").unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(15), completion)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    // The task and its original WorkLease have returned. Their exact
    // holder is still in the retention fence, but no longer actionable.
    assert!(liveness());
    assert_eq!(f.lifecycle.status().work[0].id, publication.work_id());
    assert!(!matches().await);
    assert!(f.lifecycle.accepted_routine_prompts().is_empty());
    assert_eq!(
        read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
        Some(before.clone())
    );
    assert!(turns::work_for_turn(&key).is_some());
    assert_ne!(
        f.placement
            .agents()
            .runtime()
            .watch(publication.session())
            .unwrap()
            .snapshot
            .connection,
        ConnectionState::Closed
    );

    let foreign = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, foreign_program, foreign_routine_id) = seed_current_fixture(&foreign).await;
    fs::write(foreign_program.with_extension("hold-prompt"), "").unwrap();
    open_clean_current_fixture(&foreign).await;
    let (foreign_publication, foreign_key, foreign_completion) = {
        let (_client, _server, caller) = accepted_manual_fixture_caller(&foreign).await;
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) = actual_manual_dispatch(
            &foreign,
            &caller,
            manual_operation(&foreign),
            &foreign_routine_id,
            None,
        )
        .await
        .unwrap() else {
            panic!("foreign original scope");
        };
        let CurrentRoutineTaskStart::Accepted {
            publication,
            git_key,
            completion,
        } = foreign
            .placement
            .start_current_routine_task(handoff)
            .await
            .unwrap()
        else {
            panic!("foreign original prompt");
        };
        (publication, git_key, completion)
    };
    // A different protected generation may have the same Work number.
    // Runtime and Git owner substitution also cannot settle our receipt.
    assert_eq!(foreign_publication.work_id(), publication.work_id());
    assert!(matches!(
        f.placement
            .retry_current_routine_task_receipt(&foreign_publication)
            .await,
        Err(RoutineBootRecoveryError::WrongScope)
    ));
    assert!(matches!(
        foreign
            .placement
            .retry_current_routine_task_receipt(&publication)
            .await,
        Err(RoutineBootRecoveryError::WrongScope)
    ));
    assert!(matches!(
        f.placement
            .projects()
            .retry_current_routine_receipt(
                &foreign.lifecycle,
                f.placement.git_service(),
                &publication
            )
            .await,
        Err(RoutineBootRecoveryError::WrongScope)
    ));
    assert!(matches!(
        f.placement
            .projects()
            .retry_current_routine_receipt(
                &f.lifecycle,
                foreign.placement.git_service(),
                &publication
            )
            .await,
        Err(RoutineBootRecoveryError::WrongScope)
    ));
    fs::remove_file(foreign_program.with_extension("hold-prompt")).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(15), foreign_completion)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .ordinary,
        Some(RoutineRunChangeResult::Applied)
    );
    tokio::time::timeout(Duration::from_secs(15), async {
        while turns::work_for_turn(&foreign_key).is_some() || turns::holds(&foreign.project) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    sqlx::query("DROP TRIGGER fixture_task_failure")
        .execute(&pool)
        .await
        .unwrap();
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    assert!(
        f.placement
            .retry_current_routine_task_receipt(&publication)
            .await
            .is_err()
    );
    assert_eq!(
        read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
        Some(before)
    );
    assert!(turns::work_for_turn(&key).is_some());
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.project, &f.alias).unwrap();
    let outcome = f
        .placement
        .retry_current_routine_task_receipt(&publication)
        .await
        .unwrap();
    assert_eq!(outcome.ordinary, Some(RoutineRunChangeResult::Applied));
    assert!(matches!(
        outcome.cessation,
        Some(Ok(
            RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled
        ))
    ));
    let row = await_current_task_close(&f, &pool, &record, &publication, &key).await;
    assert_current_task_scope_released(&f, &row);
    assert!(!matches().await);
    assert!(
        f.placement
            .retry_current_routine_task_receipt(&publication)
            .await
            .is_err()
    );
    assert_eq!(
        read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
        Some(row)
    );
    assert_eq!(
        fs::read_to_string(trace)
            .unwrap()
            .lines()
            .filter(|line| *line == "session/prompt")
            .count(),
        1
    );
    f.placement.agents().shutdown().await;
    foreign.placement.agents().shutdown().await;
    drop(f);
    tokio::time::timeout(Duration::from_secs(5), async {
        while liveness() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("receipt holder must not form a strong placement cycle");
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_task_transport_loss_has_no_synthetic_receipt() {
    use svode_core::{git::versions::turns, routines::operational::read_run_by_id};
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    fs::write(program.with_extension("terminal-mode"), "lost").unwrap();
    fs::write(program.with_extension("hold-prompt"), "").unwrap();
    open_clean_current_fixture(&f).await;
    let (record, publication, key, completion, prompt) = {
        let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
            actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                .await
                .unwrap()
        else {
            panic!("actual original scope");
        };
        let record = handoff.record().clone();
        let prompt = handoff.prompt().to_owned();
        let CurrentRoutineTaskStart::Accepted {
            publication,
            git_key,
            completion,
        } = f
            .placement
            .start_current_routine_task(handoff)
            .await
            .unwrap()
        else {
            panic!("actual original prompt");
        };
        (record, publication, git_key, completion, prompt)
    };
    await_current_fixture_prompt(&program, &prompt).await;
    fs::remove_file(program.with_extension("hold-prompt")).unwrap();
    if let Ok(outcome) = tokio::time::timeout(Duration::from_secs(15), completion)
        .await
        .unwrap()
        .unwrap()
    {
        assert!(outcome.ordinary.is_none());
        assert!(outcome.cessation.is_none());
    }
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let row = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.terminal_status.is_none());
    assert!(row.first_prompt_at.is_none());
    assert!(row.has_unreleased_execution_scope());
    assert_current_task_scope_fence(&f, &row, publication.work_id());
    assert!(turns::work_for_turn(&key).is_some());
    assert!(
        f.placement
            .retry_current_routine_task_receipt(&publication)
            .await
            .is_err()
    );
    assert_eq!(
        read_run_by_id(&pool, &record.routine_run_id).await.unwrap(),
        Some(row)
    );
    assert_eq!(
        fs::read_to_string(program.with_extension("prompted"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    // Cleanup the deliberately unresolved Git fixture, not a new outcome.
    f.placement.git_service().end_turn_later_holding(key, None);
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_current_task_refuses_foreign_handoff_and_no_send() {
    use svode_core::{git::versions::turns, routines::operational::read_run_by_id};
    use svode_runtime::{
        project_runtime::PreparedCurrentManualDispatch,
        routine_execution::boot_witness::RoutineBootRecoveryError,
    };
    for wrong_placement in [false, true] {
        let f = RecoveryClaimFixture::new_with_anchor(true).await;
        let (_, program, routine_id) = seed_current_fixture(&f).await;
        open_clean_current_fixture(&f).await;
        let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
            actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                .await
                .unwrap()
        else {
            panic!("actual original scope");
        };
        let record = handoff.record().clone();
        if wrong_placement {
            let foreign = RecoveryClaimFixture::new_with_anchor(true).await;
            assert!(matches!(
                foreign.placement.start_current_routine_task(handoff).await,
                Err(RoutineBootRecoveryError::WrongScope)
            ));
            assert!(foreign.lifecycle.status().work.is_empty());
        } else {
            f.placement.setup().set_default_agent(None).unwrap();
            let CurrentRoutineTaskStart::Refused(refusal) = f
                .placement
                .start_current_routine_task(handoff)
                .await
                .unwrap()
            else {
                panic!("changed actual selection must not spawn task");
            };
            assert_eq!(refusal.record().routine_run_id, record.routine_run_id);
        }
        let pool = f
            .placement
            .projects()
            .routines()
            .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
            .await
            .unwrap();
        let row = read_run_by_id(&pool, &record.routine_run_id)
            .await
            .unwrap()
            .unwrap();
        assert!(row.first_prompt_at.is_none());
        assert!(row.has_unreleased_execution_scope());
        assert!(f.lifecycle.accepted_routine_prompts().is_empty());
        assert!(!program.with_extension("prompted").exists());
        assert!(!turns::holds(&f.project));
        f.placement.agents().shutdown().await;
    }
}

async fn read_fixture_manual_key(
    f: &RecoveryClaimFixture,
    caller: &svode_runtime::Connection,
    operation: svode_runtime::channel::OperationKey,
    routine_id: &str,
) -> Result<
    Option<svode_core::routines::model::RoutineRunRecord>,
    svode_runtime::project_runtime::CurrentManualDispatchError,
> {
    f.placement
        .read_current_manual_run_by_key(
            caller,
            operation,
            &f.host.local_project_address("unopened".into()),
            &current_descriptor(),
            routine_id,
        )
        .await
}

#[tokio::test]
async fn actual_prepared_server_manual_key_readback_never_creates_store_or_claim_or_falls_back() {
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let address = f.host.local_project_address("unopened".into());
    let operation = manual_operation(&f);
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    assert!(
        read_fixture_manual_key(&f, &caller, operation, "unknown")
            .await
            .is_err()
    );
    assert!(!f.placement.projects().owns_project(&f.project));
    f.assert_unopened(&f.project).await;

    f.placement
        .projects()
        .claim_startup_project(&address)
        .await
        .unwrap();
    assert!(
        read_fixture_manual_key(&f, &caller, operation, "unknown")
            .await
            .is_err()
    );
    assert!(!database_path(&f.project).exists());
    assert!(
        f.placement
            .projects()
            .routines()
            .open_keys_for_project(&f.project)
            .await
            .is_empty()
    );
    assert!(f.lifecycle.status().work.is_empty());

    let (_, program, routine_id) = seed_current_fixture(&f).await;
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    // The clean gate is now ordinary. The startup store exists but the
    // ordinary index/source has not been opened, so no fallback is allowed.
    assert!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id)
            .await
            .is_err()
    );
    assert!(!f.placement.serves(&f.project));
    assert!(!f.project.join(".svode/index.db").exists());
    assert!(!program.with_extension("started").exists());
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
    assert!(f.lifecycle.status().work.is_empty());
}

// First process: an actual scoped task in the elected placement. Preserve
// only the isolated fixture and expected observation for the next owner.
async fn manual_key_readback_original_fixture(parent: &Path) {
    use svode_core::{git::versions::turns, routines::operational::read_run_by_id};
    use svode_runtime::{
        Connection, Projection,
        project_runtime::{CurrentManualDispatchError, PreparedCurrentManualDispatch},
    };

    let f = RecoveryClaimFixture::new_with_anchor_in(parent, true).await;
    let (mut definition, program, routine_id) = seed_current_fixture(&f).await;
    fs::write(program.with_extension("hold-prompt"), "").unwrap();
    open_clean_current_fixture(&f).await;
    let operation = manual_operation(&f);
    let (_old_client, old_server, old_caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &old_caller, operation, &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("actual original scope");
    };
    let original = handoff.record().clone();
    let prompt = handoff.prompt().to_owned();
    let CurrentRoutineTaskStart::Accepted {
        publication,
        git_key,
        completion,
    } = f
        .placement
        .start_current_routine_task(handoff)
        .await
        .unwrap()
    else {
        panic!("actual original prompt");
    };
    drop(old_server);
    let (_client, server, caller) = accepted_manual_fixture_caller(&f).await;
    await_current_fixture_prompt(&program, &prompt).await;
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let pending = read_run_by_id(&pool, &original.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert!(pending.terminal_status.is_none());
    assert!(pending.has_unreleased_execution_scope());
    let status = f.lifecycle.status();
    let marks = f
        .listener
        .owner()
        .routine_discovery_inventory(&f.host)
        .unwrap();
    let wire = fs::read(program.with_extension("prompted")).unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(status.work.len(), 1);
    assert!(turns::work_for_turn(&git_key).is_some());
    assert_eq!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id)
            .await
            .unwrap(),
        Some(pending.clone()),
    );
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None).await.unwrap(),
        PreparedCurrentManualDispatch::Existing(record) if *record == pending
    ));
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, Some("new-parameter")).await,
        Err(CurrentManualDispatchError::Work(
            RuntimeError::OperationKeyMismatch
        ))
    ));

    for fake in [
        old_caller,
        Connection::authenticated(Projection::Interface, f.host.identity().owner()),
        Connection::authenticated(Projection::Agent, f.host.identity().owner()),
        f.host.embedded_connection(),
    ] {
        assert!(matches!(
            read_fixture_manual_key(&f, &fake, operation, &routine_id).await,
            Err(CurrentManualDispatchError::CallerUnavailable)
        ));
    }
    let foreign = RecoveryClaimFixture::new().await;
    let (_other_client, _other_server, other_caller) =
        accepted_manual_fixture_caller(&foreign).await;
    assert!(matches!(
        read_fixture_manual_key(&f, &other_caller, operation, &routine_id).await,
        Err(CurrentManualDispatchError::CallerUnavailable)
    ));
    for bad_key in [
        svode_runtime::channel::OperationKey {
            instance_id: "00000000-0000-0000-0000-000000000000".parse().unwrap(),
            ..operation
        },
        svode_runtime::channel::OperationKey {
            key: "00000000-0000-0000-0000-000000000000".parse().unwrap(),
            ..operation
        },
    ] {
        assert!(matches!(
            read_fixture_manual_key(&f, &caller, bad_key, &routine_id).await,
            Err(CurrentManualDispatchError::InvalidOperationKey)
        ));
    }
    for other_key in [
        svode_runtime::channel::OperationKey {
            instance_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            ..operation
        },
        svode_runtime::channel::OperationKey {
            key: "00000000-0000-4000-8000-000000000002".parse().unwrap(),
            ..operation
        },
    ] {
        // An original-instance mismatch or absence is not a dispatch
        // failure or permission to repeat.
        assert!(
            read_fixture_manual_key(&f, &caller, other_key, &routine_id)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert!(
        read_fixture_manual_key(&f, &caller, operation, "another-routine")
            .await
            .unwrap()
            .is_none()
    );
    let address = f.host.local_project_address("unopened".into());
    for wrong_address in [
        svode_runtime::identity::ProjectAddress {
            machine_id: "00000000-0000-4000-8000-000000000003".parse().unwrap(),
            ..address.clone()
        },
        f.host.local_project_address("missing".into()),
    ] {
        assert!(
            f.placement
                .read_current_manual_run_by_key(
                    &caller,
                    operation,
                    &wrong_address,
                    &current_descriptor(),
                    &routine_id,
                )
                .await
                .is_err()
        );
    }
    let wrong_owner = RoutineOwnerDescriptor {
        kind: RoutineOwnerKind::Collection,
        owner_path: "Former Collection".into(),
        ..current_descriptor()
    };
    assert!(
        f.placement.read_current_manual_run_by_key(
            &caller, operation, &address, &wrong_owner, &routine_id,
        ).await.unwrap().is_none()
    );
    let absent_space = RoutineOwnerDescriptor {
        kind: RoutineOwnerKind::Space,
        space_id: "absent-space".into(),
        ..current_descriptor()
    };
    assert!(
        f.placement
            .read_current_manual_run_by_key(
                &caller,
                operation,
                &address,
                &absent_space,
                &routine_id,
            )
            .await
            .is_err()
    );
    assert_eq!(
        read_run_by_id(&pool, &original.routine_run_id)
            .await
            .unwrap(),
        Some(pending)
    );
    assert_eq!(f.lifecycle.status(), status);
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            == marks
    );
    assert_eq!(fs::read(program.with_extension("prompted")).unwrap(), wire);
    assert!(turns::work_for_turn(&git_key).is_some());

    // A confirmed ordinary outcome must survive an unconfirmed durable
    // scope release and owner loss. Refuse only clearance in this fixture.
    sqlx::query("CREATE TRIGGER fixture_scope_clearance BEFORE UPDATE OF scope_cessation_at ON routine_runs WHEN NEW.scope_cessation_at IS NOT NULL BEGIN SELECT RAISE(ABORT,'fixture retained clearance'); END")
        .execute(&pool).await.unwrap();
    fs::remove_file(program.with_extension("hold-prompt")).unwrap();
    tokio::time::timeout(Duration::from_secs(20), completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let terminal = await_current_task_close(&f, &pool, &original, &publication, &git_key).await;
    assert_current_task_scope_fence(&f, &terminal, publication.work_id());
    sqlx::query("DROP TRIGGER fixture_scope_clearance")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id)
            .await
            .unwrap(),
        Some(terminal.clone()),
    );
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None).await.unwrap(),
        PreparedCurrentManualDispatch::Existing(record) if *record == terminal
    ));

    // Actual fixture only: a different projection on this same durable
    // row or a legacy unbound request is never a missing key. Corrupt
    // typed projection refuses without interpreting it as legacy.
    let original_metadata = serde_json::to_value(terminal.admission.as_ref().unwrap()).unwrap();
    for projection in [Some("agent"), None, Some("corrupt-projection")] {
        let mut altered = original_metadata.clone();
        if let Some(projection) = projection {
            altered["manualRequest"]["projection"] = json!(projection);
        } else {
            altered.as_object_mut().unwrap().remove("manualRequest");
        }
        sqlx::query("UPDATE routine_runs SET admission_json=? WHERE routine_run_id=?")
            .bind(serde_json::to_string(&altered).unwrap())
            .bind(&terminal.routine_run_id)
            .execute(&pool)
            .await
            .unwrap();
        let replay = actual_manual_dispatch(&f, &caller, operation, &routine_id, None).await;
        if projection == Some("corrupt-projection") {
            assert!(matches!(
                replay,
                Err(CurrentManualDispatchError::Preflight(_))
            ));
        } else {
            assert!(matches!(
                replay,
                Err(CurrentManualDispatchError::Work(
                    RuntimeError::OperationKeyMismatch
                ))
            ));
            assert!(
                read_fixture_manual_key(&f, &caller, operation, &routine_id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }
    sqlx::query("UPDATE routine_runs SET admission_json=? WHERE routine_run_id=?")
        .bind(serde_json::to_string(&original_metadata).unwrap())
        .bind(&terminal.routine_run_id)
        .execute(&pool)
        .await
        .unwrap();

    // A definition edited or removed today does not change the original
    // stored receipt. No new selection or dispatch is needed to read it.
    definition.body = "Changed current definition".into();
    let path = f.project.join(".routines/review.md");
    fs::write(
        &path,
        parser::serialize_definition(&definition, CURRENT_ROUTINE_PORTABLE_ID).unwrap(),
    )
    .unwrap();
    assert_eq!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id)
            .await
            .unwrap(),
        Some(terminal.clone()),
    );
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None).await.unwrap(),
        PreparedCurrentManualDispatch::Existing(record) if *record == terminal
    ));
    fs::remove_file(path).unwrap();
    assert_eq!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id)
            .await
            .unwrap(),
        Some(terminal.clone()),
    );
    assert!(matches!(
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None).await.unwrap(),
        PreparedCurrentManualDispatch::Existing(record) if *record == terminal
    ));

    // Native retained registry/claim must be reobserved after waiting for
    // the existing store key lock. A retargeted alias carries no authority.
    let key = IndexKey::Root(f.project.clone());
    let guard = f
        .placement
        .projects()
        .routines()
        .hold_verified_discovery_store(&key, &f.project)
        .await
        .unwrap();
    let mut waiting = Box::pin(read_fixture_manual_key(&f, &caller, operation, &routine_id));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut waiting)
            .await
            .is_err()
    );
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    drop(guard);
    assert!(waiting.await.is_err());
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.project, &f.alias).unwrap();
    assert_eq!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id)
            .await
            .unwrap(),
        Some(terminal.clone()),
    );

    // Do not open/read the parked live SQLite inode: only reobserve its
    // path incarnation. Neither the absence nor a replacement is repaired.
    let db = database_path(&f.project);
    let parked = db.with_extension("parked");
    fs::rename(&db, &parked).unwrap();
    assert!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id)
            .await
            .is_err()
    );
    assert!(!db.exists());
    fs::write(&db, b"other incarnation").unwrap();
    assert!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id)
            .await
            .is_err()
    );
    assert_eq!(fs::read(&db).unwrap(), b"other incarnation");
    fs::remove_file(&db).unwrap();
    fs::rename(parked, &db).unwrap();
    assert_eq!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id)
            .await
            .unwrap(),
        Some(terminal.clone()),
    );
    drop(server);
    assert!(matches!(
        read_fixture_manual_key(&f, &caller, operation, &routine_id).await,
        Err(CurrentManualDispatchError::CallerUnavailable)
    ));
    assert_eq!(
        read_run_by_id(&pool, &original.routine_run_id)
            .await
            .unwrap(),
        Some(terminal.clone())
    );
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            == marks
    );
    assert_eq!(fs::read(program.with_extension("prompted")).unwrap(), wire);
    assert!(turns::work_for_turn(&git_key).is_none());
    assert_current_task_scope_fence(&f, &terminal, publication.work_id());

    // Observe the native owner-loss boundary by exiting this isolated
    // test process, not by a product Stop or fabricated scope release.
    fs::write(
        parent.join("accepted.json"),
        serde_json::to_vec(&json!({
            "fixture": f._fixture.path(),
            "operation": operation,
            "routine_id": routine_id,
            "row": &terminal,
            "marker": marks[0].intent_id(),
        }))
        .unwrap(),
    )
    .unwrap();
    f.placement.agents().shutdown().await;
    let _ = f._fixture.keep();
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_manual_key_readback_original_task_and_recovery_owner_restart() {
    use svode_runtime::{
        channel::OperationKey,
        project_runtime::{CurrentManualDispatchError, PreparedCurrentManualDispatch},
    };
    const CHILD: &str = "SVODE_MANUAL_KEY_READBACK_FIXTURE_PARENT";
    let test_name = format!(
        "{}::actual_prepared_server_manual_key_readback_original_task_and_recovery_owner_restart",
        module_path!().split_once("::").unwrap().1,
    );
    if let Some(parent) = std::env::var_os(CHILD) {
        let parent = PathBuf::from(parent);
        assert!(
            parent
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("sv-key-")
        );
        assert!(parent.is_dir());
        manual_key_readback_original_fixture(&parent).await;
        return;
    }

    let parent = tempfile::Builder::new()
        .prefix("sv-key-")
        .tempdir_in("/tmp")
        .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test_name, "--include-ignored", "--nocapture"])
        .env(CHILD, parent.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "old owner test: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let accepted: Value =
        serde_json::from_slice(&fs::read(parent.path().join("accepted.json")).unwrap()).unwrap();
    let fixture = PathBuf::from(accepted["fixture"].as_str().unwrap())
        .canonicalize()
        .unwrap();
    assert_eq!(
        fixture.parent().unwrap(),
        parent.path().canonicalize().unwrap()
    );
    let config = fixture.join("config");
    let project = fixture.join("project");
    let operation: OperationKey = serde_json::from_value(accepted["operation"].clone()).unwrap();
    let routine_id = accepted["routine_id"].as_str().unwrap();

    // Re-elect the actual native owner over the same physical installation
    // and original source. The old scope is intentionally unproved on the
    // same boot; the complete startup driver retains only recovery access.
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    assert_ne!(host.identity().instance_id, operation.instance_id);
    let LocalStart::Serve(listener) = local::start_or_connect(host.clone()).await.unwrap() else {
        panic!("old isolated owner must have exited");
    };
    let (placement, lifecycle) = ProjectPlacement::prepared_startup_recovery(
        &listener,
        host.clone(),
        &fixture.join("data"),
        foreground_spec(vec![]).guarantees,
    )
    .unwrap();
    let address = host.local_project_address("unopened".into());
    let _client = local::connect(&config).await.unwrap();
    let (_server, caller) = listener.accept().await.unwrap();
    assert!(
        placement
            .read_current_manual_run_by_key(
                &caller,
                operation,
                &address,
                &current_descriptor(),
                routine_id,
            )
            .await
            .is_err()
    );
    assert!(!placement.projects().owns_project(&project));
    let report = placement.recover_prepared_startup().await.unwrap();
    assert_ne!(report.state, StartupRecoveryState::Clean);
    assert!(placement.projects().owns_project(&project));
    assert!(!placement.serves(&project));
    assert!(!placement.projects().index().is_project_open(&project).await);
    let marks = listener.owner().routine_discovery_inventory(&host).unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(
        serde_json::to_value(marks[0].intent_id()).unwrap(),
        accepted["marker"]
    );
    let status = lifecycle.status();
    assert!(status.work.is_empty());
    let before = fs::read(config.join("routine-fixture-agent.prompted")).unwrap();
    let row = placement
        .read_current_manual_run_by_key(
            &caller,
            operation,
            &address,
            &current_descriptor(),
            routine_id,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(serde_json::to_value(&row).unwrap(), accepted["row"]);
    let (r2, r2_server) =
        current_routine_r2(&config, &listener, &host, &placement, &lifecycle).await;
    let r2_target = RequestAddress::Space {
        project: address.clone(),
        space_id: None,
    };
    let r2_operation = svode_runtime::routine_execution::Operation::DispatchManual.name();
    assert!(matches!(
        r2.operation_outcome(r2_target.clone(), r2_operation, operation).await.unwrap(),
        svode_runtime::channel::OperationOutcome::Completed { value }
            if value["status"] == "started" && value["routineRunId"] == row.routine_run_id
    ));
    assert!(matches!(
        r2.operation_outcome(
            r2_target,
            r2_operation,
            OperationKey {
                key: r2.operation_key().key,
                ..operation
            }
        )
        .await
        .unwrap(),
        svode_runtime::channel::OperationOutcome::Unknown
    ));
    drop(r2);
    r2_server.await.unwrap();
    assert!(row.has_unreleased_execution_scope());
    assert!(row.scope_cessation_at.is_none());
    assert!(matches!(
        placement.prepare_current_manual_dispatch(
            &caller, operation, &address, &current_descriptor(), routine_id, None
        ).await.unwrap(),
        PreparedCurrentManualDispatch::Existing(record) if *record == row
    ));
    for (supplied, expected) in [
        (operation, Some("changed-parameter")),
        (
            OperationKey {
                instance_id: host.identity().instance_id,
                ..operation
            },
            None,
        ),
    ] {
        assert!(matches!(
            placement
                .prepare_current_manual_dispatch(
                    &caller,
                    supplied,
                    &address,
                    &current_descriptor(),
                    routine_id,
                    expected
                )
                .await,
            Err(CurrentManualDispatchError::Work(
                RuntimeError::OperationKeyMismatch
            ))
        ));
    }
    let missing_prior = OperationKey {
        key: "00000000-0000-4000-8000-000000000004".parse().unwrap(),
        ..operation
    };
    assert!(matches!(
        placement
            .prepare_current_manual_dispatch(
                &caller,
                missing_prior,
                &address,
                &current_descriptor(),
                routine_id,
                None
            )
            .await,
        Err(CurrentManualDispatchError::InvalidOperationKey)
    ));
    assert!(
        placement
            .read_current_manual_run_by_key(
                &caller,
                OperationKey {
                    instance_id: host.identity().instance_id,
                    ..operation
                },
                &address,
                &current_descriptor(),
                routine_id,
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        placement
            .read_current_manual_run_by_key(
                &caller,
                operation,
                &address,
                &current_descriptor(),
                routine_id,
            )
            .await
            .unwrap(),
        Some(row),
    );
    assert_eq!(
        fs::read(config.join("routine-fixture-agent.prompted")).unwrap(),
        before
    );
    assert_eq!(lifecycle.status(), status);
    assert!(listener.owner().routine_discovery_inventory(&host).unwrap() == marks);
    assert!(!placement.serves(&project));
    assert!(!placement.projects().index().is_project_open(&project).await);
}

fn current_origin_store(
    f: &RecoveryClaimFixture,
) -> svode_core::runtime::session_origin::SessionOriginStore {
    svode_core::runtime::session_origin::SessionOriginStore::new(
        &f.config,
        f.host.identity().machine.id,
        f.host.embedded_connection().identity().participant_id,
    )
}

fn assert_current_scoped_origin(
    f: &RecoveryClaimFixture,
    session: &svode_agents::identity::SessionKey,
) {
    use svode_core::runtime::session_origin::SessionOrigin;
    assert_eq!(
        current_origin_store(f)
            .lookup(&session.origin_storage_key())
            .unwrap(),
        Some(SessionOrigin {
            project_id: "unopened".into(),
            space_id: None
        }),
    );
    assert_eq!(
        svode_runtime::agent_sessions::session_origin_project(&f.host, session).unwrap(),
        Some("unopened".into()),
    );
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_scoped_origin_conflict_does_not_link_or_prompt() {
    use svode_agents::identity::SessionKey;
    use svode_core::{
        routines::operational::read_run_by_id, runtime::session_origin::SessionOrigin,
    };
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    let agent = f.placement.setup().default_agent().unwrap().unwrap().agent;
    let session = SessionKey::from_acp(agent.as_str(), "current-fixture-session", false);
    let original = SessionOrigin {
        project_id: "other".into(),
        space_id: Some("other-space".into()),
    };
    let store = current_origin_store(&f);
    store
        .begin(original.clone())
        .unwrap()
        .bind(&session.origin_storage_key())
        .unwrap();
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::StartUnconfirmed { record, refusal } =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("conflicting origin must refuse original start");
    };
    assert!(refusal.left.is_none());
    assert!(program.with_extension("started").exists());
    assert!(!program.with_extension("prompted").exists());
    assert_eq!(
        store.lookup(&session.origin_storage_key()).unwrap(),
        Some(original)
    );
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let row = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.source_session_id.is_none());
    assert!(row.first_prompt_at.is_none());
    assert!(row.terminal_status.is_none());
    assert_current_task_scope_fence(&f, &row, f.lifecycle.status().work[0].id);
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_scoped_origin_pending_failure_precedes_provider() {
    use svode_core::routines::operational::read_run_by_id;
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    // An existing non-directory prevents only the normal origin store.
    fs::write(f.config.join("session-origins"), "not a directory").unwrap();
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::StartUnconfirmed { record, refusal } =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("unreadable origin store must prevent scoped exec");
    };
    assert!(refusal.left.is_none());
    assert!(!program.with_extension("started").exists());
    assert!(!program.with_extension("prompted").exists());
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let row = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.execution_scope.is_none());
    assert!(row.source_session_id.is_none());
    assert!(row.first_prompt_at.is_none());
    assert!(row.terminal_status.is_none());
    assert!(row.scope_cessation_at.is_none());
    assert_eq!(f.lifecycle.status().work.len(), 1);
    assert_eq!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_scoped_origin_refusal_binds_actual_left_session() {
    use svode_core::{agent_actors::AgentSettingValue, routines::operational::read_run_by_id};
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    let mut default = f.placement.setup().default_agent().unwrap().unwrap();
    // The actual ACP fixture creates a session, but declares no settings.
    // Custom adapters keep such a session (DraftSession::Unsupported).
    default.settings = vec![AgentSettingValue {
        setting: "not-declared".into(),
        value: "fixture".into(),
    }];
    f.placement
        .setup()
        .set_default_agent(Some(&default))
        .unwrap();
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::StartUnconfirmed { record, refusal } =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("actual launch values must refuse before prompt");
    };
    let left = refusal.left.expect("actual retained provider session");
    assert_eq!(left.agent, default.agent.as_str());
    assert_eq!(left.session_id, "current-fixture-session");
    assert_current_scoped_origin(&f, &left);
    assert!(program.with_extension("started").exists());
    assert!(!program.with_extension("prompted").exists());
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let row = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.source_session_id.is_none());
    assert!(row.first_prompt_at.is_none());
    assert!(row.terminal_status.is_none());
    assert_current_task_scope_fence(&f, &row, f.lifecycle.status().work[0].id);
}

#[tokio::test]
#[ignore = "requires native Unix compiler, same-account peer evidence and native Routine scope"]
async fn actual_prepared_server_scoped_origin_existing_interface_cancel_exact_session() {
    for stop_by_run in [false, true] {
        assert_scoped_cancel_surface(stop_by_run).await;
    }
}

async fn assert_scoped_cancel_surface(stop_by_run: bool) {
    use svode_agents::{activity::ConnectionState, custom::CustomAgentDefinition};
    use svode_core::{
        default_agent::DefaultAgent,
        routines::{
            model::RoutineRunTerminalStatus,
            operational::{RoutineRunChangeResult, read_run_by_id},
        },
    };
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, _, routine_id) = seed_current_fixture(&f).await;
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../svode-agents/tests/fixtures/native_connection_root.c");
    let program = f.config.join("native-cancel");
    #[cfg(target_os = "macos")]
    let compiler = "/usr/bin/clang";
    #[cfg(target_os = "linux")]
    let compiler = "/usr/bin/cc";
    assert!(
        std::process::Command::new(compiler)
            .arg("-O2")
            .arg(source)
            .arg("-o")
            .arg(&program)
            .status()
            .unwrap()
            .success()
    );
    #[cfg(target_os = "macos")]
    assert!(
        std::process::Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--timestamp=none",
                "--identifier",
                "app.svode.qa.routine-cancel"
            ])
            .arg(&program)
            .status()
            .unwrap()
            .success()
    );
    let (custom, _) = f
        .placement
        .setup()
        .add_custom_agent(
            CustomAgentDefinition {
                name: "Native cancellation fixture".into(),
                command: program.to_str().unwrap().into(),
                args: vec![program.to_str().unwrap().into(), "unique-sessions".into()],
                env: Default::default(),
            },
            false,
        )
        .unwrap();
    f.placement
        .setup()
        .set_default_agent(Some(&DefaultAgent {
            agent: custom.id.agent_id().clone(),
            settings: vec![],
        }))
        .unwrap();

    // Prepare a real, separately registered and served copy. Wrong-copy
    // refusal must reach ordinary session authorization, not merely fail
    // channel address resolution or omit the wrong project's claim.
    registry::add(&f.config, "second", f.replacement.to_str().unwrap()).unwrap();
    let cli = f.placement.git_runtime().require_cli().unwrap();
    assert_eq!(
        cli.exec_redacted(&f.replacement, &["init"])
            .await
            .unwrap()
            .exit_code,
        0
    );
    let previous = RoutineStoreState::new();
    previous
        .get_or_create(&IndexKey::Root(f.replacement.clone()), &f.replacement)
        .await
        .unwrap();
    previous.close_all().await;
    open_clean_current_fixture(&f).await;
    let copy_claim = f.listener.owner().claim_project(&f.replacement).unwrap();
    f.placement
        .projects()
        .open_claimed_project(&f.placement, &f.replacement, copy_claim)
        .await
        .unwrap();
    assert!(f.placement.serves(&f.replacement));
    let (session, record, publication, completion) = {
        let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
            actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                .await
                .unwrap()
        else {
            panic!("actual scoped session");
        };
        let session = handoff.session().clone();
        let record = handoff.record().clone();
        assert_current_scoped_origin(&f, &session);
        let CurrentRoutineTaskStart::Accepted {
            publication,
            completion,
            ..
        } = f
            .placement
            .start_current_routine_task(handoff)
            .await
            .unwrap()
        else {
            panic!("actual original prompt");
        };
        (session, record, publication, completion)
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        while !f.project.join(&session.session_id).exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let owner = f.listener.owner().clone();
    let access = ProjectAccess::new(f.placement.clone(), owner);
    let io = local::connect(&f.config).await.unwrap();
    let (accepted_io, caller) = f.listener.accept().await.unwrap();
    let server = tokio::spawn({
        let placement = f.placement.clone();
        let lifecycle = f.lifecycle.clone();
        let host = f.host.clone();
        async move {
            serve_channel_with_registry(
                accepted_io,
                &host,
                &caller,
                |subscriber, owner_device| {
                    assert!(owner_device.is_none());
                    ClientPlacement::registry(
                        placement.clone(),
                        subscriber,
                        lifecycle,
                        Some(access.clone()),
                        Some(access),
                        CallerAuthority::Local,
                        caller.identity().device_id.to_string(),
                        caller.identity(),
                    )
                    .with_project_catalogue(host.clone())
                },
                "prepared-scoped-cancel-fixture",
                |_, _, entry| placement.serves(Path::new(&entry.path)),
                ChannelResources {
                    signals: Some(placement.signals()),
                    streams: Some(&placement),
                    allow_owner_devices: true,
                },
            )
            .await
            .unwrap();
        }
    });
    let client = ChannelClient::connect(io, hello()).await.unwrap();
    let wrong = RequestAddress::Project {
        project: f.host.local_project_address("second".into()),
    };
    let exact = RequestAddress::Project {
        project: f.host.local_project_address("unopened".into()),
    };
    let params = object(json!({"session": session}));
    let denied = client
        .call(wrong.clone(), "agent_runtime_cancel", params.clone())
        .await;
    assert!(
        matches!(denied, Err(ChannelError::Operation(_))),
        "{denied:?}"
    );
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    assert!(
        read_run_by_id(&pool, &record.routine_run_id)
            .await
            .unwrap()
            .unwrap()
            .terminal_status
            .is_none()
    );
    let run_params = object(json!({"routineRunId": record.routine_run_id}));
    assert!(
        client
            .call(wrong, "routines_stop_run", run_params.clone())
            .await
            .is_err()
    );
    if stop_by_run {
        client
            .call(exact, "routines_stop_run", run_params)
            .await
            .unwrap();
    } else {
        client
            .call(exact, "agent_runtime_cancel", params)
            .await
            .unwrap();
    }
    let outcome = tokio::time::timeout(Duration::from_secs(20), completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        outcome.ordinary,
        Some(RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled)
    ));
    let row = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.terminal_status, Some(RoutineRunTerminalStatus::Stopped));
    assert!(row.first_prompt_at.is_some());
    assert_eq!(
        row.source_session_id.as_deref(),
        Some(session.session_id.as_str())
    );
    assert!(matches!(
        outcome.cessation,
        Some(Ok(
            RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled
        ))
    ));
    assert_current_task_scope_released(&f, &row);
    assert!(
        f.lifecycle
            .accepted_routine_prompts()
            .iter()
            .all(|current| current.work_id() != publication.work_id())
    );
    assert_current_scoped_origin(&f, &session);
    let runtime = f.placement.agents().runtime();
    assert_eq!(
        runtime.watch(&session).unwrap().snapshot.connection,
        ConnectionState::Closed
    );
    let pid = session
        .session_id
        .strip_prefix('s')
        .unwrap()
        .split('-')
        .next()
        .unwrap();
    let trace = fs::read_to_string(f.project.join(format!("wire-{pid}"))).unwrap();
    assert_eq!(trace.matches("\"method\":\"session/prompt\"").count(), 1);
    assert_eq!(trace.matches("\"method\":\"session/cancel\"").count(), 1);
    client.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_prepared_server_scoped_origin_retarget_during_provider_new_does_not_bind() {
    use svode_agents::identity::SessionKey;
    use svode_core::routines::operational::read_run_by_id;
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, program, routine_id) = seed_current_fixture(&f).await;
    let agent = f.placement.setup().default_agent().unwrap().unwrap().agent;
    // Bounded test-only pause at the actual provider session/new response.
    fs::write(program.with_extension("hold-new"), "").unwrap();
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let dispatch = actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None);
    let retarget = async {
        tokio::time::timeout(Duration::from_secs(15), async {
            while !program.with_extension("new-waiting").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        fs::remove_file(&f.alias).unwrap();
        std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
        fs::remove_file(program.with_extension("hold-new")).unwrap();
    };
    let (result, ()) = tokio::join!(dispatch, retarget);
    let PreparedCurrentManualDispatch::StartUnconfirmed { record, refusal } = result.unwrap()
    else {
        panic!("retargeted source must not attribute or hand off the original session");
    };
    assert!(refusal.left.is_none());
    assert!(!program.with_extension("prompted").exists());
    let session = SessionKey::from_acp(agent.as_str(), "current-fixture-session", false);
    assert!(
        current_origin_store(&f)
            .lookup(&session.origin_storage_key())
            .unwrap()
            .is_none()
    );
    // The original store is already open. Read the original row only after
    // restoring the fixture alias; the new source never received authority.
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.project, &f.alias).unwrap();
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let row = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert!(row.source_session_id.is_none());
    assert!(row.first_prompt_at.is_none());
    assert!(row.terminal_status.is_none());
    assert_current_task_scope_fence(&f, &row, f.lifecycle.status().work[0].id);
    assert!(!f.placement.serves(&f.replacement));
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires an ordinary native Linux account and live systemd user manager"
)]
async fn actual_protected_topology_native_orphan_prior_survives_new_project() {
    // Reuse the real previous-process admission fixture that has an
    // unresolved native execution, then remove only its registry entry
    // before the replacement owner recovers. No fake marker/catalogue.
    let parent = tempfile::Builder::new()
        .prefix("sv-key-")
        .tempdir_in("/tmp")
        .unwrap();
    let original_test = format!(
        "{}::actual_prepared_server_manual_key_readback_original_task_and_recovery_owner_restart",
        module_path!().split_once("::").unwrap().1,
    );
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &original_test,
            "--include-ignored",
            "--nocapture",
        ])
        .env("SVODE_MANUAL_KEY_READBACK_FIXTURE_PARENT", parent.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let accepted: Value =
        serde_json::from_slice(&fs::read(parent.path().join("accepted.json")).unwrap()).unwrap();
    let fixture = PathBuf::from(accepted["fixture"].as_str().unwrap())
        .canonicalize()
        .unwrap();
    assert_eq!(
        fixture.parent(),
        Some(parent.path().canonicalize().unwrap().as_path())
    );
    let config = fixture.join("config");
    let old_project = fixture.join("project");
    registry::remove(&config, "unopened").unwrap();
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    let LocalStart::Serve(listener) = local::start_or_connect(host.clone()).await.unwrap() else {
        panic!("previous isolated owner exited");
    };
    let (placement, lifecycle) = ProjectPlacement::prepared_startup_recovery(
        &listener,
        host.clone(),
        &fixture.join("data"),
        foreground_spec(vec![]).guarantees,
    )
    .unwrap();
    let report = placement.recover_prepared_startup().await.unwrap();
    let prior = report.prior.unwrap();
    assert_eq!(prior.len(), 1);
    assert!(prior[0].affected_projects.is_empty());
    let marks = listener.owner().routine_discovery_inventory(&host).unwrap();
    assert_eq!(marks.len(), 1);
    assert!(lifecycle.has_pending_work());
    let access = ProjectAccess::new(placement.clone(), listener.owner().clone());
    let fresh = fixture.join("fresh-while-orphan");
    let created = access
        .create_project("Fresh".into(), "".into(), None, fresh.clone())
        .await
        .unwrap();
    assert!(database_path(&fresh).exists());
    let probe = lifecycle
        .admit(Work::Operation {
            operation: "fixture_readback".into(),
            address: RequestAddress::Project {
                project: host.local_project_address(created.id),
            },
        })
        .unwrap();
    drop(probe);
    let before = fs::read(registry::file(&config)).unwrap();
    assert!(access.open(old_project.clone()).await.is_err());
    assert_eq!(fs::read(registry::file(&config)).unwrap(), before);
    assert!(!placement.projects().owns_project(&old_project));
    assert!(listener.owner().routine_discovery_inventory(&host).unwrap() == marks);
    assert!(lifecycle.has_pending_work());
    assert!(!lifecycle.stop_if_idle());
}

async fn managed_agent_fixture_frame(
    fixture: &RecoveryClaimFixture,
    n: u64,
    payload: serde_json::Value,
) -> serde_json::Value {
    let request = fixture.config.join(format!("native-r2.{n}.request"));
    let temporary = fixture.config.join(format!("native-r2.{n}.input"));
    let response = fixture.config.join(format!("native-r2.{n}.response"));
    fs::write(&temporary, serde_json::to_vec(&payload).unwrap()).unwrap();
    fs::rename(temporary, request).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(bytes) = fs::read(&response) {
                let reply: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                // The native fixture consumes R2 flow frames for a large
                // reply body and returns that Reply instead of its envelope.
                return if reply.get("status").is_some() {
                    serde_json::json!({"type":"reply", "id":n, "outcome":reply})
                } else {
                    reply
                };
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("actual native Agent peer frame")
}

fn managed_agent_project(f: &RecoveryClaimFixture) -> svode_runtime::identity::ProjectAddress {
    let entry = svode_core::project::registry::find_by_path(&f.config, &f.project).unwrap();
    f.host.local_project_address(entry.id)
}

fn managed_agent_read_frame(f: &RecoveryClaimFixture, id: u64) -> serde_json::Value {
    serde_json::json!({
        "type": "request",
        "id": id,
        "address": {
            "scope": "project",
            "project": managed_agent_project(f)
        },
        "operation": "read_page",
        "params": {"path":"bridge.md"}
    })
}

async fn prepare_other_native_agent_source(f: &RecoveryClaimFixture) {
    // Use a genuine registered physical copy, not an unknown ID that the
    // generic address resolver would reject independently of the origin.
    registry::add(
        &f.config,
        "other-native-agent-project",
        f.replacement.to_str().unwrap(),
    )
    .unwrap();
    fs::write(f.replacement.join("bridge.md"), "Other copy").unwrap();
    let cli = f.placement.git_runtime().require_cli().unwrap();
    assert_eq!(
        cli.exec_redacted(&f.replacement, &["init"])
            .await
            .unwrap()
            .exit_code,
        0
    );
    let previous = RoutineStoreState::new();
    previous
        .get_or_create(&IndexKey::Root(f.replacement.clone()), &f.replacement)
        .await
        .unwrap();
    previous.close_all().await;
}

async fn assert_native_agent_tool_route(f: &RecoveryClaimFixture) {
    let hello = managed_agent_fixture_frame(
        f,
        1,
        serde_json::json!({
            "type":"hello", "generations":{"min":1,"max":1},
            "clientClass":"agent_bridge", "build":"native-fixture"
        }),
    )
    .await;
    assert_eq!(hello["type"], "welcome", "{hello:?}");
    assert_eq!(hello["projection"], "agent", "{hello:?}");
    assert!(
        hello["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "agent_tools"),
        "{hello:?}"
    );
    let reply = managed_agent_fixture_frame(f, 2, managed_agent_read_frame(f, 2)).await;
    assert_eq!(reply["outcome"]["status"], "ok", "{reply:?}");
    let value = &reply["outcome"]["value"];
    assert!(!value["isError"].as_bool().unwrap_or(false), "{value:?}");
    assert_eq!(
        value["structuredContent"]["page"]["body"], "Bridge fixture\n",
        "{value:?}"
    );
    let version = value["structuredContent"]["sourceVersion"].clone();
    let write = managed_agent_fixture_frame(f, 3, serde_json::json!({
        "type":"request", "id":3,
        "address":{"scope":"project","project":managed_agent_project(f)},
        "operation":"write_page",
        "params":{"path":"bridge.md","content":"Written by actual native Agent", "sourceVersion":version}
    })).await;
    assert_eq!(write["outcome"]["status"], "ok", "{write:?}");
    assert!(
        !write["outcome"]["value"]["isError"]
            .as_bool()
            .unwrap_or(false),
        "{write:?}"
    );
    assert!(
        fs::read_to_string(f.project.join("bridge.md"))
            .unwrap()
            .contains("Written by actual native Agent")
    );
    let wrong = managed_agent_fixture_frame(
        f,
        4,
        serde_json::json!({
            "type":"request", "id":4,
            "address":{"scope":"project","project":{
                "machineId": f.host.identity().machine.id,
                "projectId":"other-native-agent-project"
            }},
            "operation":"read_page","params":{"path":"bridge.md"}
        }),
    )
    .await;
    assert_eq!(wrong["outcome"]["status"], "error", "{wrong:?}");
    assert_eq!(wrong["outcome"]["error"]["class"], "address_denied");
    assert_eq!(
        fs::read_to_string(f.replacement.join("bridge.md")).unwrap(),
        "Other copy"
    );
    let guidance = managed_agent_fixture_frame(
        f,
        5,
        serde_json::json!({
            "type":"request", "id":5,
            "address":{"scope":"host"},
            "operation":"get_svode_guide","params":{}
        }),
    )
    .await;
    assert_eq!(guidance["outcome"]["status"], "ok", "{guidance:?}");
    assert!(
        !guidance["outcome"]["value"]["isError"]
            .as_bool()
            .unwrap_or(false),
        "{guidance:?}"
    );
    assert_eq!(
        guidance["outcome"]["value"]["structuredContent"]["guide"],
        svode_tools::catalog::guide_text()
    );
    let invalid_address = managed_agent_fixture_frame(
        f,
        6,
        serde_json::json!({
            "type":"request", "id":6,
            "address":{"scope":"host"},
            "operation":"list_spaces","params":{}
        }),
    )
    .await;
    assert_eq!(
        invalid_address["outcome"]["status"], "error",
        "{invalid_address:?}"
    );
    let manifest = managed_agent_fixture_frame(
        f, 7, serde_json::json!({
            "type":"request","id":7,"address":{"scope":"host"},
            "operation":"validate_app_manifest","params":{"yaml":"runtime: { type: url, url: https://example.invalid }"}
        })
    ).await;
    assert_eq!(manifest["outcome"]["status"], "ok", "{manifest:?}");
    assert_eq!(
        manifest["outcome"]["value"]["structuredContent"]["valid"], true,
        "{manifest:?}"
    );
    let wrong_creation = managed_agent_fixture_frame(
        f,
        8,
        serde_json::json!({
            "type":"request","id":8,
            "address":{"scope":"project","project":{
                "machineId": f.host.identity().machine.id,
                "projectId":"other-native-agent-project"
            }},
            "operation":"create_space","params":{"name":"Wrong project","folder":"wrong-tool-space"}
        }),
    )
    .await;
    assert_eq!(
        wrong_creation["outcome"]["status"], "error",
        "{wrong_creation:?}"
    );
    assert_eq!(
        wrong_creation["outcome"]["error"]["class"],
        "address_denied"
    );
    assert!(!f.replacement.join("wrong-tool-space").exists());
}

#[tokio::test]
#[ignore = "requires native Unix compiler, same-account peer evidence and native Routine scope"]
async fn actual_prepared_native_routine_agent_tool_route() {
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, _, routine_id) = seed_current_fixture(&f).await;
    fs::write(
        f.project.join("bridge.md"),
        "---\ntitle: Bridge\n---\nBridge fixture\n",
    )
    .unwrap();
    let (mut listener, reply, end, _) = current_native_custody_fixture(&f, false).await;
    prepare_other_native_agent_source(&f).await;
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("original routine scope");
    };
    let early = accept_current_fixture_peer(&mut listener).await;
    drop(early);
    let CurrentRoutineTaskStart::Accepted { completion, .. } = f
        .placement
        .start_current_routine_task(handoff)
        .await
        .unwrap()
    else {
        panic!("actual prompt");
    };
    let late = accept_current_fixture_peer(&mut listener).await;
    let placement = f.placement.clone();
    let access = f.access.clone();
    let serving = tokio::spawn(async move { placement.serve_prepared_agent(late, access).await });
    assert_native_agent_tool_route(&f).await;

    // A same-account but unrelated actual peer must get the typed origin
    // refusal before any project resolution/ToolHost effect.
    let config = f.config.clone();
    let foreign = tokio::spawn(async move {
        svode_runtime::local::connect_agent(
            &config,
            svode_runtime::local::Placement::Standalone,
            "foreign-fixture",
        )
        .await
        .unwrap()
    });
    let foreign_peer = accept_current_fixture_peer(&mut listener).await;
    let placement = f.placement.clone();
    let access = f.access.clone();
    let foreign_serving =
        tokio::spawn(async move { placement.serve_prepared_agent(foreign_peer, access).await });
    let foreign = foreign.await.unwrap();
    assert!(foreign.hello().capabilities.is_empty());
    let denied = foreign
        .call(
            RequestAddress::Project {
                project: managed_agent_project(&f),
            },
            "read_page",
            serde_json::json!({"path":"bridge.md"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await;
    assert!(
        format!("{denied:?}").contains("AGENT_CALLER_ORIGIN_UNVERIFIED"),
        "{denied:?}"
    );
    let denied_host = foreign
        .call(
            RequestAddress::Host,
            "get_svode_guide",
            serde_json::Map::new(),
        )
        .await;
    assert!(
        format!("{denied_host:?}").contains("AGENT_CALLER_ORIGIN_UNVERIFIED"),
        "{denied_host:?}"
    );
    let unknown_target = f.project.parent().unwrap().join("unknown-agent-project");
    let denied_creation = foreign
        .call(
            RequestAddress::Host,
            "create_project",
            serde_json::json!({"path":unknown_target})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await;
    assert!(
        format!("{denied_creation:?}").contains("AGENT_CALLER_ORIGIN_UNVERIFIED"),
        "{denied_creation:?}"
    );
    assert!(!unknown_target.exists());
    drop(foreign);
    foreign_serving.await.unwrap().unwrap();
    fs::write(&end, "done").unwrap();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    fs::write(&reply, "done").unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), completion)
        .await
        .unwrap();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
#[ignore = "requires native Unix compiler and same-account peer evidence"]
async fn actual_prepared_native_ordinary_agent_tool_route() {
    use svode_agents::prompt::PromptPart;
    use svode_runtime::agent_sessions::operations_host::{
        AcceptedExclusiveManagedStart, start_provisional_managed_exclusive,
    };

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    seed_current_fixture(&f).await;
    fs::write(
        f.project.join("bridge.md"),
        "---\ntitle: Bridge\n---\nBridge fixture\n",
    )
    .unwrap();
    let (mut listener, reply, end, _) = current_native_custody_fixture(&f, false).await;
    prepare_other_native_agent_source(&f).await;
    open_clean_current_fixture(&f).await;
    let default = f.placement.setup().default_agent().unwrap().unwrap();
    let client = ClientPlacement::new(
        f.placement.clone(),
        None,
        f.lifecycle.clone(),
        None,
        CallerAuthority::Local,
        f.host.identity().owner().device_id.to_string(),
        f.host.identity().owner(),
    );
    let work = f
        .lifecycle
        .admit_in_project(
            Work::AgentTurn {
                agent: default.agent.to_string(),
                session: None,
                cwd: f.project.clone(),
            },
            Some(managed_agent_project(&f)),
        )
        .unwrap();
    let claim = f.listener.owner().claim_project(&f.project).unwrap();
    let original = f.placement.git_service().local_turn_work().unwrap();
    let AcceptedExclusiveManagedStart::Started(publication) = original
        .scope(start_provisional_managed_exclusive(
            &client,
            f.host.clone(),
            &f.lifecycle,
            f.listener.owner(),
            work,
            claim,
            &[],
            &[PromptPart::text("actual native bridge fixture")],
            None,
            None,
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("actual ordinary exclusive turn");
    };
    let early = accept_current_fixture_peer(&mut listener).await;
    drop(early);
    let late = accept_current_fixture_peer(&mut listener).await;
    let placement = f.placement.clone();
    let access = f.access.clone();
    let serving = tokio::spawn(async move { placement.serve_prepared_agent(late, access).await });
    assert_native_agent_tool_route(&f).await;
    let space = managed_agent_fixture_frame(
        &f,
        9,
        serde_json::json!({
            "type":"request", "id":9,
            "address":{"scope":"project","project":managed_agent_project(&f)},
            "operation":"create_space",
            "params":{"name":"Tool space","folder":"created-by-tool","gitType":"inline",
                "icon":"tool-icon","description":"Tool description"}
        }),
    )
    .await;
    assert_eq!(space["outcome"]["status"], "ok", "{space:?}");
    let created = &space["outcome"]["value"];
    assert!(
        !created["isError"].as_bool().unwrap_or(false),
        "{created:?}"
    );
    assert_eq!(
        created["structuredContent"]["space"]["description"],
        "Tool description"
    );
    assert!(database_path(&f.project.join("created-by-tool")).exists());
    assert!(
        svode_core::routines::authority::storage_was_created(&f.project.join("created-by-tool"))
            .unwrap()
    );
    let new_path = f.project.parent().unwrap().join("created-project-by-tool");
    let project = managed_agent_fixture_frame(
        &f,
        10,
        serde_json::json!({
            "type":"request", "id":10, "address":{"scope":"host"},
            "operation":"create_project",
            "params":{"path":new_path,"description":"New Project"}
        }),
    )
    .await;
    assert_eq!(project["outcome"]["status"], "ok", "{project:?}");
    let created = &project["outcome"]["value"];
    assert!(
        !created["isError"].as_bool().unwrap_or(false),
        "{created:?}"
    );
    assert_eq!(
        created["structuredContent"]["project"]["description"],
        "New Project"
    );
    assert_eq!(
        created["structuredContent"]["session"]["addressesCreatedProject"],
        false
    );
    assert_eq!(
        created["structuredContent"]["session"]["project"],
        f.project.to_str().unwrap()
    );
    assert!(database_path(&new_path).exists());
    assert!(registry::find_by_path(&f.config, &new_path).is_ok());
    // The session's exact Work must remain the only producer; the tool
    // request itself has completed and its temporary Work is gone.
    assert!(
        f.lifecycle
            .status()
            .work
            .iter()
            .any(|work| work.id == publication.canonical().work_id())
    );
    fs::write(&end, "done").unwrap();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    fs::write(reply, "done").unwrap();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
#[ignore = "requires native Unix compiler and exact built svode-mcp binary"]
async fn contextual_managed_mcp_reuses_connection_across_ordinary_turns() {
    use std::io::Write;
    use svode_agents::prompt::PromptPart;
    use svode_core::git::versions::turns::work_for_turn_at;
    use svode_runtime::agent_sessions::{AgentRuntimeOperations, StartedSession};

    let binary = PathBuf::from(
        std::env::var_os("SVODE_TEST_MCP_BIN").expect("exact built svode-mcp binary"),
    );
    #[cfg(target_os = "macos")]
    let config = Path::new("Library/Application Support/config");
    #[cfg(target_os = "linux")]
    let config = Path::new("config");
    let f = RecoveryClaimFixture::new_with_config_relative(
        Path::new("/tmp"),
        true,
        foreground_spec(vec![]).guarantees,
        config,
    )
    .await;
    seed_current_fixture(&f).await;
    fs::write(
        f.project.join("bridge.md"),
        "---\ntitle: Bridge\n---\nBridge fixture\n",
    )
    .unwrap();
    let fifo = f.config.join("native-r2.stdin");
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let (mut listener, reply, _end, trace) =
        current_native_custody_fixture_with_mcp(&f, false, Some(&binary)).await;
    open_clean_current_fixture(&f).await;
    let create_client = || {
        ClientPlacement::new(
            f.placement.clone(),
            None,
            f.lifecycle.clone(),
            None,
            CallerAuthority::Local,
            f.host.identity().owner().device_id.to_string(),
            f.host.identity().owner(),
        )
    };
    let owner = create_client();
    let agent = f.placement.setup().default_agent().unwrap().unwrap().agent;
    let turn = f.placement.git_service().local_turn_work().unwrap();
    let StartedSession::Started {
        session, turn_id, ..
    } = turn
        .scope(owner.agent_runtime_start_session(
            agent.to_string(),
            f.project.clone(),
            vec![],
            vec![PromptPart::text("first turn")],
            None,
            None,
            Some(f.project.to_string_lossy().into_owned()),
        ))
        .await
        .unwrap()
    else {
        panic!("ordinary first prompt");
    };
    let key = format!("acp:{}:{}", session.agent, turn_id);
    let first = f
        .lifecycle
        .accepted_exclusive_turns()
        .pop()
        .expect("actual tokenized first Work");
    assert_eq!(first.canonical().turn_id(), turn_id);
    drop(accept_current_fixture_peer(&mut listener).await);
    let mut input = tokio::time::timeout(Duration::from_secs(10), async {
        use std::os::unix::fs::OpenOptionsExt;
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&fifo)
            {
                Ok(file) => break file,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Err(error) => panic!("fixture FIFO open: {error}"),
            }
        }
    })
    .await
    .unwrap();
    let peer = accept_current_fixture_peer(&mut listener).await;
    let placement = f.placement.clone();
    let access = f.access.clone();
    let server = tokio::spawn(async move {
        placement
            .serve_contextual_prepared_agent(peer, access)
            .await
            .unwrap();
    });
    let output = f.config.join("native-r2.stdout");
    let request = |id: u64| {
        json!({
            "jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"read_page","arguments":{"path":"bridge.md"}}
        })
    };
    let read = |id: u64| {
        let output = output.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Ok(text) = fs::read_to_string(&output)
                        && let Some(response) = text
                            .lines()
                            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                            .find(|response| response["id"] == id)
                    {
                        break response;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    writeln!(input, "{}", request(1)).unwrap();
    let response = read(1).await;
    assert_eq!(
        response["result"]["structuredContent"]["page"]["body"], "Bridge fixture\n",
        "{response:?}"
    );
    let first_version = work_for_turn_at(&key, &f.project).expect("original Git Work");
    // Detach the original window while the turn's actual provider and MCP
    // connection continue, then repeat the read on the same pipe.
    drop(owner);
    writeln!(input, "{}", request(2)).unwrap();
    let response = read(2).await;
    assert_eq!(
        response["result"]["structuredContent"]["page"]["body"], "Bridge fixture\n",
        "{response:?}"
    );

    fs::write(&reply, "done").unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.lifecycle.accepted_exclusive_turns().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    writeln!(input, "{}", request(3)).unwrap();
    let response = read(3).await;
    assert_eq!(
        response["result"]["structuredContent"]["error"]["code"], "AGENT_CALLER_ORIGIN_UNVERIFIED",
        "{response:?}"
    );

    let owner = create_client();
    let turn = f.placement.git_service().local_turn_work().unwrap();
    let next_id = turn
        .scope(owner.agent_runtime_prompt(
            session.clone(),
            vec![PromptPart::text("second turn")],
            None,
            Some(f.project.to_string_lossy().into_owned()),
        ))
        .await
        .unwrap();
    let next = f
        .lifecycle
        .accepted_exclusive_turns()
        .pop()
        .expect("rebound Work");
    assert_ne!(first.canonical().work_id(), next.canonical().work_id());
    let next_key = format!("acp:{}:{}", session.agent, next_id);
    let next_version = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(work) = work_for_turn_at(&next_key, &f.project) {
                break work;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!first_version.same_work(&next_version));
    writeln!(input, "{}", request(4)).unwrap();
    let response = read(4).await;
    assert_eq!(
        response["result"]["structuredContent"]["page"]["body"], "Bridge fixture\n",
        "{response:?}"
    );
    let wire = fs::read_to_string(trace).unwrap();
    assert_eq!(wire.lines().filter(|line| *line == "initialize").count(), 1);
    drop(input);
    fs::write(f.config.join("native-reply.2"), "done").unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
#[ignore = "requires native Unix compiler, exact built svode-mcp binary and same-account peer evidence"]
async fn actual_prepared_native_managed_mcp_stdio_and_refusal() {
    use svode_agents::prompt::PromptPart;
    use svode_runtime::agent_sessions::operations_host::{
        AcceptedExclusiveManagedStart, start_provisional_managed_exclusive,
    };

    let binary = PathBuf::from(
        std::env::var_os("SVODE_TEST_MCP_BIN").expect("exact built svode-mcp binary"),
    );
    assert!(binary.is_absolute() && binary.is_file());
    #[cfg(target_os = "macos")]
    let config = Path::new("Library/Application Support/config");
    #[cfg(target_os = "linux")]
    let config = Path::new("config");
    let f = RecoveryClaimFixture::new_with_config_relative(
        Path::new("/tmp"),
        true,
        foreground_spec(vec![]).guarantees,
        config,
    )
    .await;
    let home = f.project.parent().unwrap();
    seed_current_fixture(&f).await;
    fs::write(
        f.project.join("bridge.md"),
        "---\ntitle: Bridge\n---\nBridge fixture\n",
    )
    .unwrap();
    let method =
        |id: u64, name: &str| serde_json::json!({"jsonrpc": "2.0", "id":id, "method":name});
    let call = |id: u64, name: &str, arguments: Value| {
        serde_json::json!({
            "jsonrpc":"2.0","id":id,"method":"tools/call","params": {"name":name,"arguments":arguments}
        })
    };
    let requests = [
        method(1, "initialize"),
        method(2, "tools/list"),
        call(3, "read_page", serde_json::json!({"path":"bridge.md"})),
        call(
            4,
            "create_page",
            serde_json::json!({"parentPath":"","title":"Native MCP proof","content":"Written by native stdio"}),
        ),
        call(
            5,
            "run_routine",
            serde_json::json!({
                "spaceId": "root",
                "routineId": "missing-routine",
                "expectedFingerprint": "stale-fingerprint",
            }),
        ),
        call(
            6,
            "write_page",
            serde_json::json!({"path":"bridge.md","content":"Must not write","sourceVersion":"stale"}),
        ),
        call(7, "get_svode_guide", serde_json::json!({})),
    ];
    let input = f.config.join("native-r2.stdin");
    fs::write(
        &input,
        requests
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let (mut listener, reply, _end, _) =
        current_native_custody_fixture_with_mcp(&f, false, Some(&binary)).await;
    open_clean_current_fixture(&f).await;
    let default = f.placement.setup().default_agent().unwrap().unwrap();
    let client = ClientPlacement::new(
        f.placement.clone(),
        None,
        f.lifecycle.clone(),
        None,
        CallerAuthority::Local,
        f.host.identity().owner().device_id.to_string(),
        f.host.identity().owner(),
    );
    let work = f
        .lifecycle
        .admit_in_project(
            Work::AgentTurn {
                agent: default.agent.to_string(),
                session: None,
                cwd: f.project.clone(),
            },
            Some(managed_agent_project(&f)),
        )
        .unwrap();
    let claim = f.listener.owner().claim_project(&f.project).unwrap();
    let turn = f.placement.git_service().local_turn_work().unwrap();
    let AcceptedExclusiveManagedStart::Started(publication) = turn
        .scope(start_provisional_managed_exclusive(
            &client,
            f.host.clone(),
            &f.lifecycle,
            f.listener.owner(),
            work,
            claim,
            &[],
            &[PromptPart::text("actual MCP stdio fixture")],
            None,
            None,
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("actual exclusive turn")
    };
    drop(accept_current_fixture_peer(&mut listener).await);
    let placement = f.placement.clone();
    let actual_mcp = accept_current_fixture_peer(&mut listener).await;
    tokio::time::timeout(
        Duration::from_secs(30),
        placement.serve_contextual_prepared_agent(actual_mcp, f.access.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    let responses = |raw: &str| {
        raw.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let stdout = fs::read_to_string(f.config.join("native-r2.stdout")).unwrap();
    let stderr = fs::read_to_string(f.config.join("native-r2.stderr")).unwrap();
    let responses_mcp = responses(&stdout);
    assert_eq!(responses_mcp.len(), requests.len(), "{stdout}\n{stderr}");
    assert_eq!(
        responses_mcp[0]["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    let expected = svode_tools::catalog::definitions();
    assert_eq!(
        responses_mcp[1]["result"]["tools"],
        serde_json::to_value(expected).unwrap()
    );
    assert_eq!(
        responses_mcp[2]["result"]["structuredContent"]["page"]["body"],
        "Bridge fixture\n"
    );
    assert!(
        !responses_mcp[3]["result"]["isError"]
            .as_bool()
            .unwrap_or(false),
        "{responses_mcp:?}"
    );
    let created_paths = responses_mcp[3]["result"]["structuredContent"]["changedPaths"]
        .as_array()
        .unwrap();
    assert!(created_paths.iter().any(|path| {
        fs::read_to_string(f.project.join(path.as_str().unwrap()))
            .is_ok_and(|text| text.contains("Written by native stdio"))
    }));
    assert!(
        !responses_mcp[4]["result"]["isError"]
            .as_bool()
            .unwrap_or(false),
        "{responses_mcp:?}"
    );
    assert_eq!(
        responses_mcp[4]["result"]["structuredContent"]["status"],
        "blocked"
    );
    assert_eq!(
        responses_mcp[4]["result"]["structuredContent"]["code"],
        "ROUTINE_NOT_FOUND"
    );
    assert_eq!(
        responses_mcp[5]["result"]["structuredContent"]["error"]["code"],
        "SOURCE_STALE"
    );
    assert_eq!(
        fs::read_to_string(f.project.join("bridge.md")).unwrap(),
        "---\ntitle: Bridge\n---\nBridge fixture\n"
    );
    assert!(
        !responses_mcp[6]["result"]["isError"]
            .as_bool()
            .unwrap_or(false),
        "{responses_mcp:?}"
    );
    assert!(
        f.lifecycle
            .status()
            .work
            .iter()
            .any(|work| work.id == publication.canonical().work_id())
    );

    // Same actual binary, same native OS account and reachable endpoint,
    // but not the original managed producer. Env/cwd cannot grant origin.
    let run = |args: &[&str], managed: bool| {
        let mut command = std::process::Command::new(&binary);
        command
            .args(args)
            .current_dir(&f.project)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .env("SVODE_PRODUCT_IDENTIFIER", "config")
            .env("SVODE_MCP_PROJECT_PATH", &f.project)
            .env_remove("SVODE_MCP_MANAGED_AGENT_TOKEN")
            .env_remove("SVODE_MCP_ROUTINE_CALLER_TOKEN")
            .env("SVODE_MCP_DISCOVERY", f.config.join("missing-old-wire"))
            .env("PATH", "")
            .stdin(fs::File::open(&input).unwrap())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if managed {
            command.env("SVODE_MCP_MANAGED_AGENT_TOKEN", "unverified");
        }
        let child = command.spawn().unwrap();
        tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
    };
    let foreign = run(&["--app", "server"], true);
    let peer = accept_current_fixture_peer(&mut listener).await;
    f.placement
        .serve_contextual_prepared_agent(peer, f.access.clone())
        .await
        .unwrap();
    let foreign = foreign.await.unwrap();
    let denied = responses(std::str::from_utf8(&foreign.stdout).unwrap());
    assert_eq!(
        denied[0]["error"]["data"]["code"],
        "AGENT_CALLER_ORIGIN_UNVERIFIED"
    );
    assert_eq!(
        denied[1]["error"]["data"]["code"],
        "AGENT_CALLER_ORIGIN_UNVERIFIED"
    );
    assert_eq!(
        denied[3]["result"]["structuredContent"]["error"]["code"],
        "AGENT_CALLER_ORIGIN_UNVERIFIED"
    );

    let doctor = run(&["doctor", "--app", "server"], true);
    let peer = accept_current_fixture_peer(&mut listener).await;
    f.placement
        .serve_contextual_prepared_agent(peer, f.access.clone())
        .await
        .unwrap();
    let doctor = doctor.await.unwrap();
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(doctor["agent"]["endpointReachable"], true);
    assert_eq!(
        doctor["agent"]["errorCode"],
        "AGENT_CALLER_ORIGIN_UNVERIFIED"
    );
    assert_eq!(doctor["desktopReachable"], false);
    assert!(!doctor["messages"].to_string().contains("headless"));

    let external = run(&["--app", "server"], false);
    let peer = accept_current_fixture_peer(&mut listener).await;
    f.placement
        .serve_contextual_prepared_agent(peer, f.access.clone())
        .await
        .unwrap();
    let external = external.await.unwrap();
    let external = responses(std::str::from_utf8(&external.stdout).unwrap());
    assert_eq!(
        external[0]["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        external[2]["result"]["structuredContent"]["page"]["body"],
        "Bridge fixture\n"
    );

    fs::write(reply, "done").unwrap();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
#[ignore = "requires native Unix compiler, same-account peer evidence and a PTY"]
async fn actual_prepared_native_terminal_agent_tool_route() {
    use svode_runtime::terminal::{PreparedTerminalHost, TerminalPlacement};
    let case = "SVODE_NATIVE_AGENT_BRIDGE_TERMINAL_FIXTURE";
    // Isolate shell startup in a child test process; do not change the
    // working user's HOME or other concurrent tests' environment.
    if std::env::var(case).as_deref() != Ok("1") {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join(".bash_profile"),
            "printf ready > \"$SVODE_BRIDGE_SHELL_READY\"\n",
        )
        .unwrap();
        let test = "server::project_host::tests::current_routine::actual_prepared_native_terminal_agent_tool_route";
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--ignored", "--nocapture"])
            .env(case, "1")
            .env("HOME", home.path())
            .env("SHELL", "/bin/bash")
            .env("SVODE_BRIDGE_SHELL_READY", home.path().join("ready"))
            .env_remove("ENV")
            .env_remove("BASH_ENV")
            .env_remove("ZDOTDIR")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    seed_current_fixture(&f).await;
    fs::write(
        f.project.join("bridge.md"),
        "---\ntitle: Bridge\n---\nBridge fixture\n",
    )
    .unwrap();
    prepare_other_native_agent_source(&f).await;
    open_clean_current_fixture(&f).await;
    let program = f.config.join("native-terminal");
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../svode-runtime/tests/fixtures/exclusive_first_host.c");
    let compiler = if cfg!(target_os = "macos") {
        "/usr/bin/clang"
    } else {
        "/usr/bin/cc"
    };
    assert!(
        std::process::Command::new(compiler)
            .args(["-O2", "-DNATIVE_TERMINAL_BRIDGE"])
            .arg(source)
            .arg("-o")
            .arg(&program)
            .status()
            .unwrap()
            .success()
    );
    #[cfg(target_os = "macos")]
    assert!(
        std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--timestamp=none"])
            .arg(&program)
            .status()
            .unwrap()
            .success()
    );

    let mut listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let client = ClientPlacement::new(
        f.placement.clone(),
        None,
        f.lifecycle.clone(),
        None,
        CallerAuthority::Local,
        f.host.identity().owner().device_id.to_string(),
        f.host.identity().owner(),
    );
    let hold = f.placement.projects().hold_project(&f.project).unwrap();
    let work = f
        .lifecycle
        .admit(Work::Operation {
            operation: "terminal".into(),
            address: RequestAddress::Project {
                project: managed_agent_project(&f),
            },
        })
        .unwrap();
    let end = f.config.join("native-terminal-end");
    let gate = f.config.join("native-terminal-gate");
    let args = [
        f.config.join(".rt/as"),
        f.config.join("native-r2"),
        end.clone(),
        gate.clone(),
    ]
    .into_iter()
    .map(|p| p.to_string_lossy().into_owned())
    .collect();
    let (session, spawn) = f
        .placement
        .terminals()
        .prepare_native_agent_bridge_fixture(
            client.terminal_host(),
            &f.host,
            &f.project,
            hold,
            work,
            program.to_string_lossy().into_owned(),
            args,
        )
        .unwrap();
    let ready = PathBuf::from(std::env::var_os("SVODE_BRIDGE_SHELL_READY").unwrap());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let version = f.placement.git_service().local_turn_work().unwrap();
    version
        .scope(f.placement.git_service().begin_terminal_resume(
            &f.project,
            &session.pty_id,
            "2000-01-01T00:00:00Z",
        ))
        .await
        .unwrap();
    f.placement
        .terminals()
        .start_agent_command_observed_with_host(
            session.clone(),
            spawn,
            PreparedTerminalHost::new(
                &f.host,
                f.listener.owner(),
                f.placement.projects(),
                &f.lifecycle,
            ),
            |_| Ok(()),
        )
        .unwrap();
    f.placement
        .git_service()
        .terminal_resume_command_delivered(&session.pty_id);
    fs::write(gate, "connect").unwrap();
    let peer = accept_current_fixture_peer(&mut listener).await;
    assert_eq!(peer.terminal_publications().unwrap().len(), 1);
    let placement = f.placement.clone();
    let access = f.access.clone();
    let serving = tokio::spawn(async move { placement.serve_prepared_agent(peer, access).await });
    assert_native_agent_tool_route(&f).await;
    fs::write(end, "done").unwrap();
    tokio::time::timeout(Duration::from_secs(10), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    f.placement.terminals().kill(&session.pty_id).unwrap();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
#[ignore = "requires native Unix compiler, same-account peer evidence and native Routine scope"]
async fn actual_prepared_native_agent_detach_preserves_admitted_source_custody() {
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, _, routine_id) = seed_current_fixture(&f).await;
    let (mut listener, reply, end, _) = current_native_custody_fixture(&f, false).await;
    open_clean_current_fixture(&f).await;
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("original routine scope");
    };
    drop(accept_current_fixture_peer(&mut listener).await);
    let CurrentRoutineTaskStart::Accepted {
        completion,
        publication,
        ..
    } = f
        .placement
        .start_current_routine_task(handoff)
        .await
        .unwrap()
    else {
        panic!("actual prompt");
    };
    let peer = accept_current_fixture_peer(&mut listener).await;
    let (send, receive) = tokio::sync::oneshot::channel();
    let placement = f.placement.clone();
    let lifecycle = f.lifecycle.clone();
    let binding = tokio::spawn(async move {
        // Exercise the same pre-effect admission directly so the fixture
        // can hold the actual accepted task's custody across reader EOF.
        peer.serve_prepared("native-detach-fixture", move |accepted| async move {
            let origin = placement
                .projects()
                .bind_managed_agent_origin(
                    accepted,
                    &lifecycle,
                    placement.agents().runtime(),
                    placement.terminals(),
                )
                .await
                .unwrap();
            let claim = placement
                .projects()
                .prepare_local_mcp_claim(origin.target())
                .await
                .unwrap();
            let prepared = placement.prepare_local_mcp_request(claim).await.unwrap();
            let mut request = placement.admit_local_mcp_request(prepared).await.unwrap();
            let work = placement
                .projects()
                .bind_admitted_managed_agent(&lifecycle, &mut request, origin)
                .await
                .unwrap();
            assert!(send.send((request, work)).is_ok());
            (
                svode_runtime::ChannelRegistry::new([]),
                |_: &svode_runtime::Connection,
                 _: &RequestAddress,
                 _: &svode_core::project::registry::RegistryEntry| false,
            )
        })
        .await
    });
    let (request, _work) = tokio::time::timeout(Duration::from_secs(10), receive)
        .await
        .unwrap()
        .unwrap();
    assert!(f.lifecycle.status().work.iter().any(|work| matches!(
        &work.work, Work::Operation { operation, .. } if operation == "local_mcp_request"
    )));
    f.placement
        .projects()
        .recheck_admitted_managed_invocation(&f.lifecycle, &request)
        .await
        .unwrap();
    let _hello = managed_agent_fixture_frame(
        &f,
        1,
        serde_json::json!({
            "type":"hello", "generations":{"min":1,"max":1},
            "clientClass":"agent_bridge","build":"native-detach-fixture"
        }),
    )
    .await;
    fs::write(&end, "disconnect").unwrap();
    tokio::time::timeout(Duration::from_secs(10), binding)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        f.placement.projects().recheck_admitted_managed_invocation(&f.lifecycle, &request).await,
        Err(svode_runtime::project_sessions::ProtectedSessionError::Work(
            svode_runtime::RuntimeError::Operation { code, .. }
        )) if code == "AGENT_CALLER_ORIGIN_UNVERIFIED"
    ));
    // No pre-effect authority, but the actual source/Work remains
    // available to finish an already accepted source phase or rollback.
    f.placement
        .projects()
        .recheck_admitted_local_mcp_request(&f.lifecycle, &request)
        .await
        .unwrap();
    assert!(
        f.lifecycle
            .status()
            .work
            .iter()
            .any(|work| work.id == publication.work_id())
    );
    drop(request);
    assert!(!f.lifecycle.status().work.iter().any(|work| matches!(
        &work.work, Work::Operation { operation, .. } if operation == "local_mcp_request"
    )));
    fs::write(reply, "done").unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), completion)
        .await
        .unwrap();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "requires a native Linux user scope and local socket"
)]
async fn actual_protected_serve_local_routine_detach_rejoin_and_idle_stop() {
    use svode_runtime::lifecycle::StopOutcome;
    use svode_runtime::local::control::{request_stop, status};
    use svode_runtime::routine_execution::Operation;

    const CHILD: &str = "SVODE_PROTECTED_SERVE_FIXTURE_HOME";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let name = format!(
            "{}::actual_protected_serve_local_routine_detach_rejoin_and_idle_stop",
            module_path!().split_once("::").unwrap().1
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--include-ignored", "--nocapture"])
            .env(CHILD, home.path())
            .env("HOME", home.path())
            .env("CFFIXED_USER_HOME", home.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, provider, routine_id) = seed_current_fixture(&f).await;
    fs::write(provider.with_extension("hold-prompt"), "").unwrap();
    let RecoveryClaimFixture {
        _fixture,
        config,
        project,
        listener,
        host,
        placement,
        lifecycle,
        access,
        ..
    } = f;
    // The strict fixture supplied one prior anchor and real local config;
    // serving must select and recover a new composition using the actual
    // listener owner, not reuse this fixture's inactive prepared handles.
    drop((placement, lifecycle, access));
    let instance = host.identity().instance_id;
    let address = host.local_project_address("unopened".into());
    let data = _fixture.path().join("data");
    let target = RequestAddress::Space {
        project: address,
        space_id: None,
    };
    let mut restart = None;
    let serving = crate::server::serve(
        listener,
        host,
        data,
        foreground_spec(vec![project.clone()]),
        false,
        true,
        &mut restart,
    );

    let smoke = async {
        let io = local::connect(&config).await.unwrap();
        let client = ChannelClient::connect(io, hello()).await.unwrap();
        // Both projections are served by this exact protected owner.
        let agent = svode_runtime::local::connect_agent_with_context(
            &config,
            svode_runtime::local::Placement::Standalone,
            "common-protected-agent-fixture",
            svode_runtime::channel::AgentHelloContext {
                project_path: Some(project.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(agent.hello().instance_id, instance);
        assert_eq!(agent.hello().projection, svode_runtime::Projection::Agent);
        let tools = agent.agent_catalogue().await.unwrap();
        let list_spaces = tools
            .iter()
            .find(|tool| tool.definition["name"] == "list_spaces")
            .unwrap();
        let result = agent
            .call(
                list_spaces.address.clone(),
                "list_spaces",
                serde_json::Map::new(),
            )
            .await
            .unwrap();
        assert!(!result["isError"].as_bool().unwrap_or(false), "{result:?}");
        assert!(result["structuredContent"].is_object());
        agent.close().await.unwrap();
        let key = client.operation_key();
        let operation = Operation::DispatchManual.name();
        let mut params = object(json!({
            "spaceId": "root", "ownerPath": ".", "ownerKind": "registered_space",
            "routineId": routine_id,
        }));
        let launched = client
            .call_keyed(target.clone(), operation, params.clone(), key)
            .await
            .unwrap();
        assert_eq!(launched["status"], "started");
        let live = status(&client).await.unwrap();
        assert_eq!(live.instance_id, instance);
        assert_eq!(live.work.len(), 1);
        assert!(matches!(
            request_stop(&client, None).await.unwrap(),
            StopOutcome::NeedsConfirmation { .. }
        ));
        assert!(
            request_stop(&client, Some(live.confirmation))
                .await
                .is_err()
        );
        client.close().await.unwrap();

        let io = local::connect(&config).await.unwrap();
        let second = ChannelClient::connect(io, hello()).await.unwrap();
        let rejoined = status(&second).await.unwrap();
        assert_eq!(rejoined.instance_id, instance);
        assert_eq!(rejoined.work, live.work);
        let outcome = second
            .operation_outcome(target.clone(), operation, key)
            .await
            .unwrap();
        assert!(
            matches!(outcome, svode_runtime::channel::OperationOutcome::Completed { value } if value == launched)
        );
        fs::remove_file(provider.with_extension("hold-prompt")).unwrap();
        loop {
            if status(&second).await.unwrap().work.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        params.insert("limit".into(), json!(10));
        let history: svode_core::routines::model::RoutineHistoryPage = serde_json::from_value(
            second
                .call(target, Operation::ReadHistory.name(), params)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            history.entries[0].routine_run_id,
            launched["routineRunId"].as_str().unwrap()
        );
        assert_eq!(
            history.entries[0].outcome,
            Some(svode_core::routines::model::RoutineRunTerminalStatus::Done)
        );
        assert_eq!(
            fs::read_to_string(provider.with_extension("prompted"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert!(matches!(
            request_stop(&second, None).await.unwrap(),
            StopOutcome::Stopping
        ));
        // The acknowledged server Stop owns transport closure; no
        // second client close handshake is required after that receipt.
        drop(second);
    };
    let (served, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(serving, smoke)
    })
    .await
    .unwrap();
    served.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn actual_prepared_server_4g1_live_group_member_retains_fence_until_confirmed_empty() {
    use svode_core::routines::{
        model::RoutineRunTerminalStatus,
        operational::{RoutineRunChangeResult, read_run_by_id},
    };
    use svode_runtime::project_runtime::{CurrentRoutineFence, PreparedCurrentManualDispatch};

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, provider, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;
    fs::write(provider.with_extension("hold-prompt"), "").unwrap();

    let operation = manual_operation(&f);
    let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &caller, operation, &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("actual original scope");
    };
    let record = handoff.record().clone();
    let CurrentRoutineTaskStart::Accepted { completion, .. } = f
        .placement
        .start_current_routine_task(handoff)
        .await
        .unwrap()
    else {
        panic!("actual original prompt");
    };

    // Wait for the scoped provider root to enter session/prompt and publish its pgid.
    let pid_file = provider.with_extension("pid");
    let prompted_file = provider.with_extension("prompted");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let pgid: libc::pid_t = loop {
        if prompted_file.exists()
            && let Ok(text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<libc::pid_t>()
        {
            break pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "scoped fixture provider did not publish pid/prompt"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    // Place a controlled helper process in the exact scoped process group and
    // keep it unreaped across follow_terminal()'s close_connection + cessation
    // check so kill(-pgid, 0) does not return ESRCH (macOS reports EPERM for a
    // group with an unreaped zombie), keeping the fence fail-closed.
    let mut member = tokio::process::Command::new("/bin/sleep");
    member.arg("30");
    // SAFETY: `setpgid` is async-signal-safe and touches no parent memory.
    unsafe {
        member.pre_exec(move || {
            if libc::setpgid(0, pgid) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut member = member.spawn().unwrap();
    let member_pid = libc::pid_t::try_from(member.id().unwrap()).unwrap();
    let join_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while unsafe { libc::getpgid(member_pid) } != pgid {
        assert!(
            tokio::time::Instant::now() < join_deadline,
            "helper did not join controlled process group"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Release the ACP turn so normal EndTurn settles and close_connection runs.
    fs::remove_file(provider.with_extension("hold-prompt")).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(15), completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Normal outcome is preserved, but close_connection alone did not release
    // the fence because the controlled process group remained non-empty.
    assert_eq!(outcome.ordinary, Some(RoutineRunChangeResult::Applied));
    assert!(matches!(
        outcome.cessation,
        Some(Ok(RoutineRunChangeResult::InvalidTransition))
    ));

    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let stored = read_run_by_id(&pool, &record.routine_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.terminal_status, Some(RoutineRunTerminalStatus::Done));
    assert!(stored.has_unreleased_execution_scope());
    assert!(f.lifecycle.has_pending_work());
    assert_eq!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(
        current_preflight(&f, current_manual(&routine_id, None))
            .await
            .unwrap(),
        CurrentRoutineDispatch::Fenced(CurrentRoutineFence::RetainedExecution(_))
    ));
    assert!(!f.lifecycle.stop_if_idle());
    assert_eq!(f.lifecycle.status().work.len(), 1);
    assert!(
        f.lifecycle
            .begin_project_retirement(f.host.local_project_address("unopened".into()), &f.project)
            .is_err()
    );

    // Reap the helper child cleanly and confirm the group is now gone.
    let _ = member.wait().await.unwrap();
    assert_ne!(unsafe { libc::kill(-pgid, 0) }, 0);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

fn spawn_contextual_agent_server(
    mut listener: svode_runtime::local::AgentListener,
    placement: ProjectPlacement,
    access: ProjectAccess,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        while let Ok(accepted) = listener.accept().await {
            let placement = placement.clone();
            let access = access.clone();
            tasks.spawn(async move {
                let _ = placement
                    .serve_contextual_prepared_agent(accepted, access)
                    .await;
            });
        }
        tasks.shutdown().await;
    })
}

#[tokio::test]
async fn short_topology_uses_the_elected_owner_and_preserves_git_head() {
    use svode_core::git::policy::{GitUserPolicy, write_user_policy};
    use svode_core::routines::storage::database_path;
    use svode_core::system_path::user_facing_path;
    use svode_runtime::channel::AgentHelloContext;
    use svode_runtime::local::{Placement, RoutineDiscoveryError, connect_agent_with_context};
    use svode_runtime::mcp::agent::{FrozenToolTarget, TopologyResult, call_short_topology};
    use svode_runtime::mcp::context::ActiveProjectContext;
    use svode_runtime::project_sessions::ProtectedSessionError;
    use svode_tools::host::RequestTarget;
    use svode_tools::standalone::StandaloneHost;

    const CHILD: &str = "SVODE_SHORT_TOPOLOGY_FIXTURE";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::Builder::new()
            .prefix("st-")
            .tempdir_in("/tmp")
            .unwrap();
        let name = format!(
            "{}::short_topology_uses_the_elected_owner_and_preserves_git_head",
            module_path!().split_once("::").unwrap().1
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1")
            .env("SVODE_PRODUCT_IDENTIFIER", "svode-fixture-topology")
            .env("HOME", home.path())
            .env("CFFIXED_USER_HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .env_remove(svode_tools::host::MANAGED_AGENT_TOKEN_ENV)
            .env_remove(svode_tools::host::ROUTINE_CALLER_TOKEN_ENV)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let config = svode_core::runtime::device::config_dir().unwrap();
    let f = RecoveryClaimFixture::new_with_config_relative(
        Path::new("/tmp"),
        true,
        foreground_spec(vec![]).guarantees,
        &config,
    )
    .await;
    seed_current_fixture(&f).await;
    let sibling = f.replacement.clone();
    registry::add(&config, "sibling", sibling.to_str().unwrap()).unwrap();
    let stores = RoutineStoreState::new();
    stores
        .get_or_create(&IndexKey::Root(sibling.clone()), &sibling)
        .await
        .unwrap();
    stores.close_all().await;
    open_clean_current_fixture(&f).await;
    let host = StandaloneHost::new("foreground-short-topology");
    let existing = f.project.parent().unwrap().join("existing");
    fs::create_dir(&existing).unwrap();
    fs::write(existing.join("Keep.md"), b"keep original bytes").unwrap();
    let git = f.placement.git_runtime().require_cli().unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "Keep.md"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Original",
        ],
    ] {
        let output = git.exec_redacted(&existing, &args).await.unwrap();
        assert_eq!(output.exit_code, 0, "{}", output.stderr);
    }
    let head = git
        .exec_redacted(&existing, &["rev-parse", "HEAD"])
        .await
        .unwrap()
        .stdout;
    let create_args = json!({"path": existing, "name": "Existing checkout"});
    let registry_file = registry::file(&config);
    let unchanged_registry = fs::read(&registry_file).unwrap();
    let error = call_short_topology(&host, None, "create_project", create_args.clone(), false)
        .await
        .err()
        .expect("an elected owner before Agent readiness must prevent direct creation");
    assert_eq!(error.code, "RUNTIME_UNAVAILABLE");
    assert_eq!(fs::read(&registry_file).unwrap(), unchanged_registry);
    assert!(!existing.join(".svode").exists());

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());
    let read_once = async |root: &Path| {
        let path = user_facing_path(root);
        let client = connect_agent_with_context(
            &config,
            Placement::Standalone,
            "short-topology-readback",
            AgentHelloContext {
                caller_cwd: Some(path.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let tool = client
            .agent_catalogue()
            .await
            .unwrap()
            .into_iter()
            .find(|tool| tool.definition["name"] == "get_project_info")
            .unwrap();
        let result = client
            .call(tool.address, "get_project_info", object(json!({})))
            .await
            .unwrap_or_else(|error| panic!("first read of {path}: {error:?}"));
        assert_eq!(result["structuredContent"]["projectPath"], path, "{result}");
        client.close().await.unwrap();
    };
    for root in [&f.project, &sibling] {
        read_once(root).await;
    }
    let prepare_read = async || {
        let project_path = user_facing_path(&f.project);
        let claim = f
            .placement
            .projects()
            .prepare_local_mcp_claim(&ActiveProjectContext {
                project_path: project_path.clone(),
                active_space_id: None,
                active_space_path: project_path,
            })
            .await
            .unwrap();
        f.placement.prepare_local_mcp_request(claim).await.unwrap()
    };
    let stale = prepare_read().await;
    assert!(f.lifecycle.status().work.is_empty());

    let TopologyResult::Owner(project) =
        call_short_topology(&host, None, "create_project", create_args, false)
            .await
            .unwrap()
    else {
        panic!("creation must use the elected owner")
    };
    assert!(!project.is_error, "{project:?}");
    let project = project.structured_content.unwrap();
    assert_eq!(project["session"]["addressing"], "per_command");
    assert_eq!(project["registration"]["registered"], true);
    assert!(database_path(&existing).is_file());
    for root in [&f.project, &sibling, &existing] {
        read_once(root).await;
    }
    assert!(matches!(
        f.placement.admit_local_mcp_request(stale).await,
        Err(ProtectedSessionError::Source(
            RoutineDiscoveryError::Unverified
        ))
    ));
    assert!(f.lifecycle.status().work.is_empty());

    write_user_policy(
        &existing,
        &GitUserPolicy {
            auto_commit_structural: true,
            ..Default::default()
        },
    )
    .unwrap();
    let path = svode_core::system_path::user_facing_path(&existing);
    let target = FrozenToolTarget::new(RequestTarget {
        project_path: path.clone(),
        default_space_id: None,
        default_space_path: path,
        routine_caller: None,
    })
    .unwrap();
    let in_flight = f
        .placement
        .admit_local_mcp_request(prepare_read().await)
        .await
        .unwrap();
    let held = f.lifecycle.status().work[0].id;
    let TopologyResult::Owner(space) = call_short_topology(
        &host,
        Some(&target),
        "create_space",
        json!({"name":"Short child","folder":"child"}),
        true,
    )
    .await
    .unwrap() else {
        panic!("Space creation must use the elected owner")
    };
    assert!(!space.is_error, "{space:?}");
    assert_eq!(
        space.structured_content.unwrap()["repositories"][0]["commit"]["by"],
        "manual"
    );
    assert!(database_path(&existing.join("child")).is_file());
    for root in [&f.project, &sibling, &existing] {
        read_once(root).await;
    }
    let work = f.lifecycle.status().work;
    assert_eq!(work.len(), 1);
    assert_eq!(work[0].id, held);
    assert!(matches!(
        f.placement
            .projects()
            .recheck_admitted_local_mcp_request(&f.lifecycle, &in_flight)
            .await,
        Err(ProtectedSessionError::Source(
            RoutineDiscoveryError::Unverified
        ))
    ));
    drop(in_flight);
    assert_eq!(
        git.exec_redacted(&existing, &["rev-parse", "HEAD"])
            .await
            .unwrap()
            .stdout,
        head
    );
    assert_eq!(
        fs::read(existing.join("Keep.md")).unwrap(),
        b"keep original bytes"
    );
    assert_eq!(registry::read(&config).unwrap().spaces.len(), 3);

    let smoke = f
        .lifecycle
        .admit(Work::Operation {
            operation: "fixture_readback".into(),
            address: RequestAddress::Project {
                project: f.host.local_project_address("unopened".into()),
            },
        })
        .unwrap();
    drop(smoke);
    assert!(f.lifecycle.status().work.is_empty());
    assert!(
        f.lifecycle.stop_if_idle(),
        "topology left the former owner fenced"
    );
    agent_server.abort();
}

async fn wait_for_nonempty_lines(path: &Path, expected: usize) -> Vec<String> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(text) = fs::read_to_string(path) {
                let lines: Vec<String> = text
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect();
                if lines.len() >= expected {
                    break lines;
                }
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap()
}

fn assert_agent_origin_unverified<T: std::fmt::Debug>(
    result: Result<T, svode_runtime::channel::ChannelError>,
) {
    assert!(
        matches!(
            result,
            Err(svode_runtime::channel::ChannelError::Operation(
                svode_runtime::RuntimeError::Operation { ref code, .. }
            )) if code == "AGENT_CALLER_ORIGIN_UNVERIFIED"
        ),
        "expected AGENT_CALLER_ORIGIN_UNVERIFIED, got {result:?}"
    );
}

#[tokio::test]
async fn contextual_managed_token_routine_acp_survives_detach_and_revokes_on_settlement() {
    use svode_runtime::channel::AgentHelloContext;
    use svode_runtime::local::{Placement, connect_agent_with_context};
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, provider, routine_id) = seed_current_fixture(&f).await;
    // Overwrite the seeded fixture script with one that also records its
    // runtime-issued SVODE_MCP_MANAGED_AGENT_TOKEN when prompt begins.
    svode_testkit::write_executable(
        &provider,
        r#"#!/bin/sh
printf 'entered\n' >> "$0.started"
printf '%s\n' "$$" > "$0.pid"
while IFS= read -r line; do
    id=${line#'{"id":'}; id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
        *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"routine-token-session"}}\n' "$id";;
        *'"method":"session/prompt"'*)
            printf '%s\n' "$SVODE_MCP_MANAGED_AGENT_TOKEN" >> "$0.tokens"
            printf '%s\n' "$line" >> "$0.prompted"
            i=0
            while [ -f "$0.hold-prompt" ] && [ "$i" -lt 750 ]; do
                sleep 0.02; i=$((i+1))
            done
            [ ! -f "$0.hold-prompt" ] || exit 73
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
    esac
done
"#,
    )
    .unwrap();
    fs::write(
        f.project.join("bridge.md"),
        "---\ntitle: Bridge\n---\nRoutine token fixture\n",
    )
    .unwrap();
    fs::write(provider.with_extension("hold-prompt"), "").unwrap();
    open_clean_current_fixture(&f).await;

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());

    let (manual_client, manual_server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("expected prepared Routine scope");
    };
    let CurrentRoutineTaskStart::Accepted { completion, .. } = f
        .placement
        .start_current_routine_task(handoff)
        .await
        .unwrap()
    else {
        panic!("expected accepted Routine prompt");
    };

    let tokens = wait_for_nonempty_lines(&provider.with_extension("tokens"), 1).await;
    let routine_token = tokens[0].clone();

    let agent = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "routine-token-fixture",
        AgentHelloContext {
            managed_token: Some(routine_token.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let catalogue = agent.agent_catalogue().await.unwrap();
    let read_page = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == "read_page")
        .unwrap();
    let first = agent
        .call(
            read_page.address.clone(),
            "read_page",
            object(json!({"path": "bridge.md"})),
        )
        .await
        .unwrap();
    assert_eq!(
        first["structuredContent"]["page"]["body"],
        "Routine token fixture\n"
    );

    // Detach the originating local Interface client while the Routine runs.
    // The Routine's runtime-bound token must remain valid across detach.
    drop(manual_client);
    drop(manual_server);
    drop(caller);
    let after_detach = agent
        .call(
            read_page.address.clone(),
            "read_page",
            object(json!({"path": "bridge.md"})),
        )
        .await
        .unwrap();
    assert_eq!(
        after_detach["structuredContent"]["page"]["body"],
        "Routine token fixture\n"
    );

    // Let the Routine settle and confirm permanent revocation.
    fs::remove_file(provider.with_extension("hold-prompt")).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(15), completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome.ordinary,
        Some(svode_core::routines::operational::RoutineRunChangeResult::Applied)
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.lifecycle.accepted_routine_prompts().is_empty() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    // Existing connection with the settled token refuses (never downgrades).
    assert_agent_origin_unverified(
        agent
            .call(
                read_page.address.clone(),
                "read_page",
                object(json!({"path": "bridge.md"})),
            )
            .await,
    );
    agent.close().await.unwrap();

    // A fresh connection presenting the settled token with unmanaged paths
    // still refuses with AGENT_CALLER_ORIGIN_UNVERIFIED (never downgrades).
    let stale = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "routine-token-stale",
        AgentHelloContext {
            managed_token: Some(routine_token),
            project_path: Some(f.project.to_string_lossy().into_owned()),
            caller_cwd: Some(f.project.to_string_lossy().into_owned()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_agent_origin_unverified(stale.agent_catalogue().await);
    stale.close().await.unwrap();

    agent_server.abort();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
async fn contextual_managed_token_pty_survives_detach_and_revokes_on_exit() {
    use svode_runtime::channel::AgentHelloContext;
    use svode_runtime::local::{Placement, connect_agent_with_context};
    use svode_runtime::terminal::TerminalPlacement;

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    seed_current_fixture(&f).await;
    fs::write(
        f.project.join("bridge.md"),
        "---\ntitle: Bridge\n---\nPTY token fixture\n",
    )
    .unwrap();
    open_clean_current_fixture(&f).await;

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());

    let token_file = f.config.join("pty-managed.token");
    let end_file = f.config.join("pty-managed.end");
    let program = f.config.join("pty-token-helper");
    svode_testkit::write_executable(
        &program,
        r#"#!/bin/sh
printf '%s\n' "$SVODE_MCP_MANAGED_AGENT_TOKEN" > "$1"
i=0
while [ ! -f "$2" ] && [ "$i" -lt 750 ]; do
    sleep 0.02
    i=$((i+1))
done
"#,
    )
    .unwrap();

    let client = ClientPlacement::new(
        f.placement.clone(),
        None,
        f.lifecycle.clone(),
        None,
        CallerAuthority::Local,
        f.host.identity().owner().device_id.to_string(),
        f.host.identity().owner(),
    );
    let hold = f.placement.projects().hold_project(&f.project).unwrap();
    let work = f
        .lifecycle
        .admit(Work::Operation {
            operation: "terminal".into(),
            address: RequestAddress::Project {
                project: managed_agent_project(&f),
            },
        })
        .unwrap();
    let (session, spawn) = f
        .placement
        .terminals()
        .prepare_native_agent_bridge_fixture(
            client.terminal_host(),
            &f.host,
            &f.project,
            hold,
            work,
            program.to_string_lossy().into_owned(),
            vec![
                token_file.to_string_lossy().into_owned(),
                end_file.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();
    let version = f.placement.git_service().local_turn_work().unwrap();
    version
        .scope(f.placement.git_service().begin_terminal_resume(
            &f.project,
            &session.pty_id,
            "2000-01-01T00:00:00Z",
        ))
        .await
        .unwrap();
    f.placement
        .terminals()
        .start_agent_command_observed(session.clone(), spawn, |_| Ok(()))
        .unwrap();
    f.placement
        .git_service()
        .terminal_resume_command_delivered(&session.pty_id);

    let tokens = wait_for_nonempty_lines(&token_file, 1).await;
    let pty_token = tokens[0].clone();

    let agent = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "pty-token-fixture",
        AgentHelloContext {
            managed_token: Some(pty_token.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let catalogue = agent.agent_catalogue().await.unwrap();
    let read_page = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == "read_page")
        .unwrap();
    let first = agent
        .call(
            read_page.address.clone(),
            "read_page",
            object(json!({"path": "bridge.md"})),
        )
        .await
        .unwrap();
    assert_eq!(
        first["structuredContent"]["page"]["body"],
        "PTY token fixture\n"
    );

    // Detach the client handle while the managed PTY continues on the server.
    drop(client);
    let after_detach = agent
        .call(
            read_page.address.clone(),
            "read_page",
            object(json!({"path": "bridge.md"})),
        )
        .await
        .unwrap();
    assert_eq!(
        after_detach["structuredContent"]["page"]["body"],
        "PTY token fixture\n"
    );

    // Terminate the managed PTY and wait for revocation.
    fs::write(&end_file, "done").unwrap();
    f.placement.terminals().kill(&session.pty_id).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.placement.projects().has_current_managed_pty_token(
            &f.lifecycle,
            f.placement.terminals(),
            &pty_token,
        ) {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    // Existing connection with the exited PTY token refuses (never downgrades).
    assert_agent_origin_unverified(
        agent
            .call(
                read_page.address.clone(),
                "read_page",
                object(json!({"path": "bridge.md"})),
            )
            .await,
    );
    agent.close().await.unwrap();

    // A fresh connection with the exited PTY token + unmanaged hints refuses.
    let stale = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "pty-token-stale",
        AgentHelloContext {
            managed_token: Some(pty_token),
            project_path: Some(f.project.to_string_lossy().into_owned()),
            caller_cwd: Some(f.project.to_string_lossy().into_owned()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_agent_origin_unverified(stale.agent_catalogue().await);
    stale.close().await.unwrap();

    agent_server.abort();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
async fn contextual_managed_token_exclusive_reconnection_revokes_previous_token_permanently() {
    use svode_agents::host::session_types::OpenIntent;
    use svode_agents::prompt::PromptPart;
    use svode_runtime::agent_sessions::AgentSessionsOperations;
    use svode_runtime::agent_sessions::operations_host::{
        AcceptedExclusiveManagedStart, prompt_canonical_managed_exclusive,
        start_provisional_managed_exclusive,
    };
    use svode_runtime::channel::AgentHelloContext;
    use svode_runtime::local::{Placement, connect_agent_with_context};

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, provider, _) = seed_current_fixture(&f).await;
    let cwd_json = serde_json::to_string(&f.project.to_string_lossy()).unwrap();
    svode_testkit::write_executable(
        &provider,
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
    id=${{line#'{{"id":'}}; id=${{id%%,*}}
    case "$line" in
        *'"method":"initialize"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"list":{{}}}}}},"agentInfo":{{"name":"exclusive-fixture","version":"1"}}}}}}\n' "$id";;
        *'"method":"session/list"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessions":[{{"sessionId":"exclusive-reconnect-session","cwd":{cwd_json},"title":"Exclusive reconnect","updatedAt":"2026-12-10T00:00:00Z"}}]}}}}\n' "$id"
            printf 'listed\n' >> "$0.listed";;
        *'"method":"session/new"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"exclusive-reconnect-session"}}}}\n' "$id";;
        *'"method":"session/load"'*)
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id";;
        *'"method":"session/prompt"'*)
            printf '%s\n' "$SVODE_MCP_MANAGED_AGENT_TOKEN" >> "$0.prompt-tokens"
            i=0
            while [ -f "$0.hold-prompt" ] && [ "$i" -lt 750 ]; do
                sleep 0.02; i=$((i+1))
            done
            [ ! -f "$0.hold-prompt" ] || exit 73
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id";;
    esac
done
"#
        ),
    )
    .unwrap();
    fs::write(
        f.project.join("bridge.md"),
        "---\ntitle: Bridge\n---\nExclusive reconnect fixture\n",
    )
    .unwrap();
    open_clean_current_fixture(&f).await;

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());

    let client = ClientPlacement::new(
        f.placement.clone(),
        None,
        f.lifecycle.clone(),
        None,
        CallerAuthority::Local,
        f.host.identity().owner().device_id.to_string(),
        f.host.identity().owner(),
    );
    let default = f.placement.setup().default_agent().unwrap().unwrap();
    let hold_prompt = provider.with_extension("hold-prompt");
    fs::write(&hold_prompt, "").unwrap();

    // First exclusive connection -> issues token_1 for Work #1.
    let work_1 = f
        .lifecycle
        .admit_in_project(
            Work::AgentTurn {
                agent: default.agent.to_string(),
                session: None,
                cwd: f.project.clone(),
            },
            Some(managed_agent_project(&f)),
        )
        .unwrap();
    let claim_1 = f.listener.owner().claim_project(&f.project).unwrap();
    let version_1 = f.placement.git_service().local_turn_work().unwrap();
    let AcceptedExclusiveManagedStart::Started(turn_1) = version_1
        .scope(start_provisional_managed_exclusive(
            &client,
            f.host.clone(),
            &f.lifecycle,
            f.listener.owner(),
            work_1,
            claim_1,
            &[],
            &[PromptPart::text("exclusive turn 1")],
            None,
            None,
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected exclusive turn 1");
    };
    let session = turn_1.canonical().session().clone();
    let tokens_1 = wait_for_nonempty_lines(&provider.with_extension("prompt-tokens"), 1).await;
    let token_1 = tokens_1[0].clone();

    let agent_1 = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "exclusive-turn-1",
        AgentHelloContext {
            managed_token: Some(token_1.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let catalogue_1 = agent_1.agent_catalogue().await.unwrap();
    let read_1 = catalogue_1
        .iter()
        .find(|tool| tool.definition["name"] == "read_page")
        .unwrap();
    let res_1 = agent_1
        .call(
            read_1.address.clone(),
            "read_page",
            object(json!({"path": "bridge.md"})),
        )
        .await
        .unwrap();
    assert_eq!(
        res_1["structuredContent"]["page"]["body"],
        "Exclusive reconnect fixture\n"
    );

    // End turn 1 -> idle refusal on token_1.
    fs::remove_file(&hold_prompt).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.lifecycle.accepted_exclusive_turns().is_empty() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert_agent_origin_unverified(
        agent_1
            .call(
                read_1.address.clone(),
                "read_page",
                object(json!({"path": "bridge.md"})),
            )
            .await,
    );

    // Refresh catalog via a real catalog connection so exclusive reconnection
    // resolves the canonical session from session/list (excluding live writer).
    let _catalog = f
        .placement
        .agents()
        .hold_catalog(
            svode_runtime::agent_sessions::operations_host::AgentHost::agent_client(&client),
        )
        .unwrap();
    assert!(
        f.placement
            .agents()
            .raise_catalog_agent(&default.agent.to_string())
            .await
            .unwrap()
    );
    let _ = client
        .agent_sessions_list(f.project.to_string_lossy().into_owned())
        .await
        .unwrap();
    wait_for_nonempty_lines(&provider.with_extension("listed"), 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let listed = client
        .agent_sessions_list(f.project.to_string_lossy().into_owned())
        .await
        .unwrap();
    assert!(
        listed
            .sessions
            .iter()
            .any(|row| row.source_session_id == session.session_id),
        "expected listed canonical session, got {:?}",
        listed.sessions
    );

    // Second exclusive reconnection on the same canonical session -> retires
    // connection #1 permanently and spawns connection #2 with a new token_2.
    fs::write(&hold_prompt, "").unwrap();
    let work_2 = f
        .lifecycle
        .admit_in_project(
            Work::AgentTurn {
                agent: default.agent.to_string(),
                session: Some(session.clone()),
                cwd: f.project.clone(),
            },
            Some(managed_agent_project(&f)),
        )
        .unwrap();
    let claim_2 = f.listener.owner().claim_project(&f.project).unwrap();
    let version_2 = f.placement.git_service().local_turn_work().unwrap();
    let AcceptedExclusiveManagedStart::Started(turn_2) = version_2
        .scope(prompt_canonical_managed_exclusive(
            &client,
            &f.lifecycle,
            f.listener.owner(),
            work_2,
            claim_2,
            OpenIntent::Send,
            &[],
            &[PromptPart::text("exclusive turn 2")],
            None,
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected exclusive reconnection turn 2");
    };
    assert_ne!(turn_1.canonical().work_id(), turn_2.canonical().work_id());
    assert_eq!(turn_2.canonical().session(), &session);

    let tokens_2 = wait_for_nonempty_lines(&provider.with_extension("prompt-tokens"), 2).await;
    let token_2 = tokens_2[1].clone();
    assert_ne!(token_1, token_2);

    // Previous connection's token_1 is permanently revoked while Work #2 is live:
    // both on the already-open connection and on a fresh connection with paths.
    assert_agent_origin_unverified(
        agent_1
            .call(
                read_1.address.clone(),
                "read_page",
                object(json!({"path": "bridge.md"})),
            )
            .await,
    );
    agent_1.close().await.unwrap();

    let stale_1 = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "exclusive-stale-token-1",
        AgentHelloContext {
            managed_token: Some(token_1),
            project_path: Some(f.project.to_string_lossy().into_owned()),
            caller_cwd: Some(f.project.to_string_lossy().into_owned()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_agent_origin_unverified(stale_1.agent_catalogue().await);
    stale_1.close().await.unwrap();

    // New connection's token_2 binds to the new connection's active Work #2.
    let agent_2 = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "exclusive-turn-2",
        AgentHelloContext {
            managed_token: Some(token_2),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let catalogue_2 = agent_2.agent_catalogue().await.unwrap();
    let read_2 = catalogue_2
        .iter()
        .find(|tool| tool.definition["name"] == "read_page")
        .unwrap();
    let res_2 = agent_2
        .call(
            read_2.address.clone(),
            "read_page",
            object(json!({"path": "bridge.md"})),
        )
        .await
        .unwrap();
    assert_eq!(
        res_2["structuredContent"]["page"]["body"],
        "Exclusive reconnect fixture\n"
    );

    // Finish turn 2 -> token_2 also refuses once idle.
    fs::remove_file(&hold_prompt).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.lifecycle.accepted_exclusive_turns().is_empty() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert_agent_origin_unverified(
        agent_2
            .call(
                read_2.address.clone(),
                "read_page",
                object(json!({"path": "bridge.md"})),
            )
            .await,
    );
    agent_2.close().await.unwrap();

    agent_server.abort();
    f.placement.agents().shutdown().await;
}

async fn wait_for_work_empty(lifecycle: &svode_runtime::lifecycle::Lifecycle) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while !lifecycle.status().work.is_empty() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
}

async fn agent_routine_fingerprint(
    agent: &svode_runtime::channel::ChannelClient,
    space_id: &str,
    routine_id: &str,
) -> String {
    let catalogue = agent.agent_catalogue().await.unwrap();
    let list_routines = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == "list_routines")
        .expect("list_routines in agent catalogue");
    let listed = agent
        .call(
            list_routines.address.clone(),
            "list_routines",
            object(json!({"spaceId": space_id})),
        )
        .await
        .unwrap();
    assert!(
        !listed["isError"].as_bool().unwrap_or(false),
        "list_routines failed: {listed:?}"
    );
    listed["structuredContent"]["routines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["routineId"].as_str() == Some(routine_id))
        .expect("routine present in list_routines")
        .get("fingerprint")
        .and_then(Value::as_str)
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn contextual_external_agent_run_routine_parity_and_settlement() {
    use svode_core::routines::{
        model::{RoutineManualProjection, RoutineRunTerminalStatus},
        operational::read_run_by_id,
    };
    use svode_runtime::channel::AgentHelloContext;
    use svode_runtime::local::{Placement, connect_agent_with_context};

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, provider, routine_id) = seed_current_fixture(&f).await;
    let hold_prompt = provider.with_extension("hold-prompt");
    fs::write(&hold_prompt, "").unwrap();
    open_clean_current_fixture(&f).await;

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());

    let external = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "external-run-routine-fixture",
        AgentHelloContext {
            project_path: Some(svode_core::system_path::user_facing_path(&f.project)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let catalogue = external.agent_catalogue().await.unwrap();
    let run_routine = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == "run_routine")
        .expect("run_routine served in Agent catalogue");
    let fingerprint = agent_routine_fingerprint(&external, "root", &routine_id).await;

    // 1. Launch via external OS-local unmanaged MCP.
    let started = external
        .call(
            run_routine.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": routine_id,
                "expectedFingerprint": fingerprint,
            })),
        )
        .await
        .unwrap();
    assert!(
        !started["isError"].as_bool().unwrap_or(false),
        "{started:?}"
    );
    let body = &started["structuredContent"];
    assert_eq!(body["status"], "started", "{started:?}");
    assert_eq!(body["routineId"], routine_id);
    let run_id_1 = body["routineRunId"].as_str().unwrap().to_owned();
    let launch_id_1 = body["launchId"].as_str().unwrap().to_owned();
    let agent_session_1 = body["agentSessionId"].as_str().unwrap().to_owned();
    assert!(!run_id_1.is_empty());
    assert!(!launch_id_1.is_empty());
    assert!(!agent_session_1.is_empty());
    assert_eq!(body["sourceSessionId"], "current-fixture-session");

    // 2. Second run_routine while active returns already_running with no duplicate launch.
    let already = external
        .call(
            run_routine.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": routine_id,
                "expectedFingerprint": fingerprint,
            })),
        )
        .await
        .unwrap();
    assert!(
        !already["isError"].as_bool().unwrap_or(false),
        "{already:?}"
    );
    assert_eq!(already["structuredContent"]["status"], "already_running");
    assert_eq!(already["structuredContent"]["routineRunId"], run_id_1);
    assert_eq!(already["structuredContent"]["launchId"], launch_id_1);
    assert_eq!(
        already["structuredContent"]["agentSessionId"],
        agent_session_1
    );
    assert_eq!(
        already["structuredContent"]["sourceSessionId"],
        "current-fixture-session"
    );
    assert_eq!(
        fs::read_to_string(provider.with_extension("started"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // 3. Release and verify normal 4.G1 settlement + fence release + Agent projection metadata.
    fs::remove_file(&hold_prompt).unwrap();
    wait_for_work_empty(&f.lifecycle).await;
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let stored = read_run_by_id(&pool, &run_id_1).await.unwrap().unwrap();
    assert_eq!(stored.terminal_status, Some(RoutineRunTerminalStatus::Done));
    assert!(!stored.has_unreleased_execution_scope());
    assert_eq!(
        stored
            .admission
            .as_ref()
            .and_then(|admission| admission.manual_request.as_ref())
            .map(|request| request.projection),
        Some(RoutineManualProjection::Agent)
    );

    // 4. After fence release, a fresh manual run succeeds with a distinct run id.
    let second = external
        .call(
            run_routine.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": routine_id,
                "expectedFingerprint": fingerprint,
            })),
        )
        .await
        .unwrap();
    assert!(!second["isError"].as_bool().unwrap_or(false), "{second:?}");
    assert_eq!(second["structuredContent"]["status"], "started");
    let run_id_2 = second["structuredContent"]["routineRunId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(run_id_2, run_id_1);
    wait_for_work_empty(&f.lifecycle).await;

    external.close().await.unwrap();
    agent_server.abort();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
async fn contextual_agent_run_routine_stale_fingerprint_missing_and_fenced_refusal() {
    use svode_core::routines::{
        model::RoutineRunTerminalStatus,
        operational::{RoutineRunChangeResult, read_run_by_id},
    };
    use svode_runtime::channel::AgentHelloContext;
    use svode_runtime::local::{Placement, connect_agent_with_context};

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, provider, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());

    let external = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "external-refusals-fixture",
        AgentHelloContext {
            project_path: Some(svode_core::system_path::user_facing_path(&f.project)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let catalogue = external.agent_catalogue().await.unwrap();
    let run_routine = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == "run_routine")
        .unwrap();
    let actual_fp = agent_routine_fingerprint(&external, "root", &routine_id).await;

    // 1. Stale fingerprint returns ROUTINE_FINGERPRINT_CONFLICT with currentFingerprint, no run/Work.
    let stale = external
        .call(
            run_routine.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": routine_id,
                "expectedFingerprint": "stale-fingerprint",
            })),
        )
        .await
        .unwrap();
    assert!(!stale["isError"].as_bool().unwrap_or(false), "{stale:?}");
    assert_eq!(stale["structuredContent"]["status"], "blocked");
    assert_eq!(
        stale["structuredContent"]["code"],
        "ROUTINE_FINGERPRINT_CONFLICT"
    );
    assert_eq!(stale["structuredContent"]["currentFingerprint"], actual_fp);
    assert!(!provider.with_extension("started").exists());
    assert!(f.lifecycle.status().work.is_empty());

    // 2. Missing routine returns ROUTINE_NOT_FOUND, no run/Work.
    let missing = external
        .call(
            run_routine.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": "01arz3ndektsv4rrffq69g9999",
                "expectedFingerprint": actual_fp,
            })),
        )
        .await
        .unwrap();
    assert!(
        !missing["isError"].as_bool().unwrap_or(false),
        "{missing:?}"
    );
    assert_eq!(missing["structuredContent"]["status"], "blocked");
    assert_eq!(missing["structuredContent"]["code"], "ROUTINE_NOT_FOUND");
    assert!(!provider.with_extension("started").exists());

    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM routine_runs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);

    // 3. Retained execution fence (macOS live group member) refuses with ROUTINE_EXECUTION_FENCED
    //    and starts no second dispatch.
    #[cfg(target_os = "macos")]
    {
        use svode_runtime::project_runtime::PreparedCurrentManualDispatch;

        fs::write(provider.with_extension("hold-prompt"), "").unwrap();
        let (_client, _server, caller) = accepted_manual_fixture_caller(&f).await;
        let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
            actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
                .await
                .unwrap()
        else {
            panic!("expected prepared scope for fenced test");
        };
        let fenced_run_id = handoff.record().routine_run_id.clone();
        let CurrentRoutineTaskStart::Accepted { completion, .. } = f
            .placement
            .start_current_routine_task(handoff)
            .await
            .unwrap()
        else {
            panic!("expected accepted prompt for fenced test");
        };
        let pid_file = provider.with_extension("pid");
        let prompted_file = provider.with_extension("prompted");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let pgid: libc::pid_t = loop {
            if prompted_file.exists()
                && let Ok(text) = fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<libc::pid_t>()
            {
                break pid;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let mut member = tokio::process::Command::new("/bin/sleep");
        member.arg("30");
        // SAFETY: `setpgid` is async-signal-safe and touches no parent memory.
        unsafe {
            member.pre_exec(move || {
                if libc::setpgid(0, pgid) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut member = member.spawn().unwrap();
        let member_pid = libc::pid_t::try_from(member.id().unwrap()).unwrap();
        let join_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while unsafe { libc::getpgid(member_pid) } != pgid {
            assert!(tokio::time::Instant::now() < join_deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        fs::remove_file(provider.with_extension("hold-prompt")).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(15), completion)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(outcome.ordinary, Some(RoutineRunChangeResult::Applied));
        let stored = read_run_by_id(&pool, &fenced_run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.terminal_status, Some(RoutineRunTerminalStatus::Done));
        assert!(stored.has_unreleased_execution_scope());

        let fenced = external
            .call(
                run_routine.address.clone(),
                "run_routine",
                object(json!({
                    "spaceId": "root",
                    "routineId": routine_id,
                    "expectedFingerprint": actual_fp,
                })),
            )
            .await
            .unwrap();
        assert_eq!(fenced["isError"], true, "{fenced:?}");
        assert_eq!(
            fenced["structuredContent"]["error"]["code"],
            "ROUTINE_EXECUTION_FENCED"
        );
        let count_after: i64 = sqlx::query_scalar("SELECT count(*) FROM routine_runs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count_after, 1);

        let _ = member.kill().await;
        let _ = member.wait().await;
    }

    external.close().await.unwrap();
    agent_server.abort();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
async fn contextual_managed_ordinary_acp_pty_and_alias_space_run_routine() {
    use svode_agents::prompt::PromptPart;
    use svode_core::routines::model::RoutineRunTerminalStatus;
    use svode_core::routines::operational::read_run_by_id;
    use svode_runtime::agent_sessions::operations_host::{
        AcceptedExclusiveManagedStart, start_provisional_managed_exclusive,
    };
    use svode_runtime::channel::AgentHelloContext;
    use svode_runtime::local::{Placement, connect_agent_with_context};
    use svode_runtime::terminal::TerminalPlacement;

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (root_def, provider, routine_id) = seed_current_fixture(&f).await;

    // Add a registered child Space with its own Routine and store before opening.
    let child_dir = f.project.join("child");
    fs::create_dir_all(child_dir.join(".svode")).unwrap();
    fs::write(
        child_dir.join(".svode/config.json"),
        r#"{"name":"Child Space"}"#,
    )
    .unwrap();
    fs::write(
        f.project.join(".svode/config.json"),
        r#"{"name":"Root","spaces":[{"id":"child-space","path":"child"}]}"#,
    )
    .unwrap();
    let child_routine_id = "01arz3ndektsv4rrffq69g5fb1";
    fs::create_dir_all(child_dir.join(".routines")).unwrap();
    fs::write(
        child_dir.join(".routines/child-review.md"),
        parser::serialize_definition(&root_def, child_routine_id).unwrap(),
    )
    .unwrap();
    let child_store = RoutineStoreState::new();
    child_store
        .get_or_create(
            &IndexKey::Space {
                project: f.project.clone(),
                space_id: "child-space".into(),
            },
            &child_dir,
        )
        .await
        .unwrap();
    child_store.close_all().await;

    // Script captures ordinary ACP token on turn hold while letting Routine prompts finish.
    svode_testkit::write_executable(
        &provider,
        r#"#!/bin/sh
printf 'entered\n' >> "$0.started"
while IFS= read -r line; do
    id=${line#'{"id":'}; id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
        *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"managed-run-session-%s"}}\n' "$id" "$$";;
        *'"method":"session/prompt"'*)
            case "$line" in
                *"ordinary-acp-caller"*)
                    printf '%s\n' "$SVODE_MCP_MANAGED_AGENT_TOKEN" >> "$0.ordinary-tokens"
                    i=0
                    while [ -f "$0.hold-ordinary" ] && [ "$i" -lt 750 ]; do
                        sleep 0.02; i=$((i+1))
                    done;;
            esac
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
    esac
done
"#,
    )
    .unwrap();
    open_clean_current_fixture(&f).await;

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());

    // 1. Managed ordinary ACP token calls run_routine on its admitted project.
    let hold_ordinary = provider.with_extension("hold-ordinary");
    fs::write(&hold_ordinary, "").unwrap();
    let default = f.placement.setup().default_agent().unwrap().unwrap();
    let client = ClientPlacement::new(
        f.placement.clone(),
        None,
        f.lifecycle.clone(),
        None,
        CallerAuthority::Local,
        f.host.identity().owner().device_id.to_string(),
        f.host.identity().owner(),
    );
    let acp_work = f
        .lifecycle
        .admit_in_project(
            Work::AgentTurn {
                agent: default.agent.to_string(),
                session: None,
                cwd: f.project.clone(),
            },
            Some(managed_agent_project(&f)),
        )
        .unwrap();
    let acp_claim = f.listener.owner().claim_project(&f.project).unwrap();
    let acp_version = f.placement.git_service().local_turn_work().unwrap();
    let AcceptedExclusiveManagedStart::Started(_) = acp_version
        .scope(start_provisional_managed_exclusive(
            &client,
            f.host.clone(),
            &f.lifecycle,
            f.listener.owner(),
            acp_work,
            acp_claim,
            &[],
            &[PromptPart::text("ordinary-acp-caller")],
            None,
            None,
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("expected exclusive ordinary ACP turn");
    };
    let acp_token = wait_for_nonempty_lines(&provider.with_extension("ordinary-tokens"), 1)
        .await
        .remove(0);

    let acp_agent = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "managed-acp-run-routine",
        AgentHelloContext {
            managed_token: Some(acp_token),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let acp_cat = acp_agent.agent_catalogue().await.unwrap();
    let acp_run = acp_cat
        .iter()
        .find(|tool| tool.definition["name"] == "run_routine")
        .unwrap();
    let root_fp = agent_routine_fingerprint(&acp_agent, "root", &routine_id).await;
    let acp_started = acp_agent
        .call(
            acp_run.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": routine_id,
                "expectedFingerprint": root_fp,
            })),
        )
        .await
        .unwrap();
    assert!(
        !acp_started["isError"].as_bool().unwrap_or(false),
        "{acp_started:?}"
    );
    assert_eq!(acp_started["structuredContent"]["status"], "started");
    let acp_run_id = acp_started["structuredContent"]["routineRunId"]
        .as_str()
        .unwrap()
        .to_owned();
    fs::remove_file(&hold_ordinary).unwrap();
    wait_for_work_empty(&f.lifecycle).await;
    acp_agent.close().await.unwrap();

    // 2. Managed PTY token calls run_routine on its admitted project.
    let token_file = f.config.join("pty-run.token");
    let end_file = f.config.join("pty-run.end");
    let pty_helper = f.config.join("pty-run-helper");
    svode_testkit::write_executable(
        &pty_helper,
        r#"#!/bin/sh
printf '%s\n' "$SVODE_MCP_MANAGED_AGENT_TOKEN" > "$1"
i=0
while [ ! -f "$2" ] && [ "$i" -lt 750 ]; do
    sleep 0.02
    i=$((i+1))
done
"#,
    )
    .unwrap();
    let hold = f.placement.projects().hold_project(&f.project).unwrap();
    let pty_work = f
        .lifecycle
        .admit(Work::Operation {
            operation: "terminal".into(),
            address: RequestAddress::Project {
                project: managed_agent_project(&f),
            },
        })
        .unwrap();
    let (pty_session, spawn) = f
        .placement
        .terminals()
        .prepare_native_agent_bridge_fixture(
            client.terminal_host(),
            &f.host,
            &f.project,
            hold,
            pty_work,
            pty_helper.to_string_lossy().into_owned(),
            vec![
                token_file.to_string_lossy().into_owned(),
                end_file.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();
    let pty_version = f.placement.git_service().local_turn_work().unwrap();
    pty_version
        .scope(f.placement.git_service().begin_terminal_resume(
            &f.project,
            &pty_session.pty_id,
            "2000-01-01T00:00:00Z",
        ))
        .await
        .unwrap();
    f.placement
        .terminals()
        .start_agent_command_observed(pty_session.clone(), spawn, |_| Ok(()))
        .unwrap();
    f.placement
        .git_service()
        .terminal_resume_command_delivered(&pty_session.pty_id);
    let pty_token = wait_for_nonempty_lines(&token_file, 1).await.remove(0);

    let pty_agent = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "managed-pty-run-routine",
        AgentHelloContext {
            managed_token: Some(pty_token),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let pty_cat = pty_agent.agent_catalogue().await.unwrap();
    let pty_run = pty_cat
        .iter()
        .find(|tool| tool.definition["name"] == "run_routine")
        .unwrap();
    let pty_started = pty_agent
        .call(
            pty_run.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": routine_id,
                "expectedFingerprint": root_fp,
            })),
        )
        .await
        .unwrap();
    assert!(
        !pty_started["isError"].as_bool().unwrap_or(false),
        "{pty_started:?}"
    );
    assert_eq!(pty_started["structuredContent"]["status"], "started");
    let pty_run_id = pty_started["structuredContent"]["routineRunId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(pty_run_id, acp_run_id);
    fs::write(&end_file, "done").unwrap();
    f.placement.terminals().kill(&pty_session.pty_id).unwrap();
    wait_for_work_empty(&f.lifecycle).await;
    pty_agent.close().await.unwrap();

    // 3. Child-as-root alias maps public spaceId="root" to physical child-space
    //    and refuses to escape to the parent root's Routine.
    let alias = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "alias-child-run-routine",
        AgentHelloContext {
            project_path: Some(svode_core::system_path::user_facing_path(&child_dir)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let alias_cat = alias.agent_catalogue().await.unwrap();
    let alias_list = alias_cat
        .iter()
        .find(|tool| tool.definition["name"] == "list_routines")
        .unwrap();
    let alias_run = alias_cat
        .iter()
        .find(|tool| tool.definition["name"] == "run_routine")
        .unwrap();
    let alias_listed = alias
        .call(
            alias_list.address.clone(),
            "list_routines",
            object(json!({"spaceId": "root"})),
        )
        .await
        .unwrap();
    assert!(
        !alias_listed["isError"].as_bool().unwrap_or(false),
        "{alias_listed:?}"
    );
    let alias_routines = alias_listed["structuredContent"]["routines"]
        .as_array()
        .unwrap();
    assert_eq!(alias_routines.len(), 1, "{alias_listed:?}");
    assert_eq!(alias_routines[0]["filename"], "child-review.md");
    let child_routine_id = alias_routines[0]["routineId"].as_str().unwrap().to_owned();
    let child_fp = alias_routines[0]["fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    let alias_started = alias
        .call(
            alias_run.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": child_routine_id,
                "expectedFingerprint": child_fp,
            })),
        )
        .await
        .unwrap();
    assert!(
        !alias_started["isError"].as_bool().unwrap_or(false),
        "{alias_started:?}"
    );
    assert_eq!(alias_started["structuredContent"]["status"], "started");
    let child_run_id = alias_started["structuredContent"]["routineRunId"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_for_work_empty(&f.lifecycle).await;

    let child_pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(
            &IndexKey::Space {
                project: f.project.clone(),
                space_id: "child-space".into(),
            },
            &child_dir,
        )
        .await
        .unwrap();
    let child_stored = read_run_by_id(&child_pool, &child_run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        child_stored.terminal_status,
        Some(RoutineRunTerminalStatus::Done)
    );
    assert_eq!(
        child_stored
            .admission
            .as_ref()
            .map(|admission| admission.owner.space_id.as_str()),
        Some("child-space")
    );

    // Alias cannot address parent's Routine or parent's space id.
    let parent_escape = alias
        .call(
            alias_run.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": routine_id,
                "expectedFingerprint": root_fp,
            })),
        )
        .await
        .unwrap();
    assert_eq!(parent_escape["structuredContent"]["status"], "blocked");
    assert_eq!(
        parent_escape["structuredContent"]["code"],
        "ROUTINE_NOT_FOUND"
    );

    alias.close().await.unwrap();
    agent_server.abort();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
async fn contextual_routine_token_recursion_guard_blocks_nested_run_routine() {
    use svode_runtime::channel::AgentHelloContext;
    use svode_runtime::local::{Placement, connect_agent_with_context};
    use svode_runtime::project_runtime::PreparedCurrentManualDispatch;

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (_, provider, routine_id) = seed_current_fixture(&f).await;
    svode_testkit::write_executable(
        &provider,
        r#"#!/bin/sh
printf 'entered\n' >> "$0.started"
while IFS= read -r line; do
    id=${line#'{"id":'}; id=${id%%,*}
    case "$line" in
        *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
        *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"routine-recursion-session"}}\n' "$id";;
        *'"method":"session/prompt"'*)
            printf '%s\n' "$SVODE_MCP_MANAGED_AGENT_TOKEN" >> "$0.tokens"
            i=0
            while [ -f "$0.hold-prompt" ] && [ "$i" -lt 750 ]; do
                sleep 0.02; i=$((i+1))
            done
            [ ! -f "$0.hold-prompt" ] || exit 73
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
    esac
done
"#,
    )
    .unwrap();
    let hold_prompt = provider.with_extension("hold-prompt");
    fs::write(&hold_prompt, "").unwrap();
    open_clean_current_fixture(&f).await;

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());

    let (_manual_client, _manual_server, caller) = accepted_manual_fixture_caller(&f).await;
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        actual_manual_dispatch(&f, &caller, manual_operation(&f), &routine_id, None)
            .await
            .unwrap()
    else {
        panic!("expected prepared Routine scope");
    };
    let CurrentRoutineTaskStart::Accepted { completion, .. } = f
        .placement
        .start_current_routine_task(handoff)
        .await
        .unwrap()
    else {
        panic!("expected accepted Routine prompt");
    };

    let routine_token = wait_for_nonempty_lines(&provider.with_extension("tokens"), 1)
        .await
        .remove(0);

    let agent = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "routine-recursion-guard-fixture",
        AgentHelloContext {
            managed_token: Some(routine_token),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let catalogue = agent.agent_catalogue().await.unwrap();
    let run_routine = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == "run_routine")
        .expect("run_routine in catalogue");
    let create_routine = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == "create_routine")
        .expect("create_routine in catalogue");
    let fingerprint = agent_routine_fingerprint(&agent, "root", &routine_id).await;

    // 1. Nested run_routine is blocked with ROUTINE_RECURSION_GUARD before any dispatch.
    let nested = agent
        .call(
            run_routine.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": routine_id,
                "expectedFingerprint": fingerprint,
            })),
        )
        .await
        .unwrap();
    assert!(!nested["isError"].as_bool().unwrap_or(false), "{nested:?}");
    assert_eq!(nested["structuredContent"]["status"], "blocked");
    assert_eq!(
        nested["structuredContent"]["code"],
        "ROUTINE_RECURSION_GUARD"
    );

    // 2. Enabling automatic execution from a Routine caller is also blocked with ROUTINE_RECURSION_GUARD.
    let auto_enable = agent
        .call(
            create_routine.address.clone(),
            "create_routine",
            object(json!({
                "spaceId": "root",
                "confirmAutomaticExecution": true,
                "definition": {
                    "name": "Nested Auto",
                    "enabled": true,
                    "trigger": {
                        "type": "schedule",
                        "cron": "0 9 * * *",
                        "timeBasis": { "mode": "local" },
                        "missedRuns": "skip",
                    },
                    "action": {
                        "type": "run_agent",
                        "executor": format!("agent:{CURRENT_ACTOR_ID}"),
                    },
                    "body": "Must be refused",
                },
            })),
        )
        .await
        .unwrap();
    assert_eq!(auto_enable["isError"], true, "{auto_enable:?}");
    assert_eq!(
        auto_enable["structuredContent"]["error"]["code"],
        "ROUTINE_RECURSION_GUARD"
    );

    // Verify no second run row or process was created.
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM routine_runs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(runs, 1);
    assert_eq!(
        fs::read_to_string(provider.with_extension("started"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    fs::remove_file(&hold_prompt).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(15), completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome.ordinary,
        Some(svode_core::routines::operational::RoutineRunChangeResult::Applied)
    );
    agent.close().await.unwrap();
    agent_server.abort();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
async fn contextual_unregistered_short_project_run_routine_refuses_without_store() {
    use svode_runtime::channel::AgentHelloContext;
    use svode_runtime::local::{Placement, connect_agent_with_context};

    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let (def, _, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;

    let outside = f.project.parent().unwrap().join("unregistered-outside");
    scaffold::scaffold(&outside, "Outside", "", "", scaffold::Storage::Own).unwrap();
    let outside = outside.canonicalize().unwrap();
    let cli = f.placement.git_runtime().require_cli().unwrap();
    assert_eq!(
        cli.exec_redacted(&outside, &["init"])
            .await
            .unwrap()
            .exit_code,
        0
    );
    fs::create_dir_all(outside.join(".routines")).unwrap();
    fs::write(
        outside.join(".routines/review.md"),
        parser::serialize_definition(&def, &routine_id).unwrap(),
    )
    .unwrap();
    assert!(!outside.join(".svode/index.db").exists());
    assert!(!outside.join(".svode/routines.db").exists());

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());

    let external = connect_agent_with_context(
        &f.config,
        Placement::Standalone,
        "unregistered-run-routine-fixture",
        AgentHelloContext {
            project_path: Some(svode_core::system_path::user_facing_path(&outside)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let catalogue = external.agent_catalogue().await.unwrap();
    let run_routine = catalogue
        .iter()
        .find(|tool| tool.definition["name"] == "run_routine")
        .expect("run_routine in catalogue");

    let refused = external
        .call(
            run_routine.address.clone(),
            "run_routine",
            object(json!({
                "spaceId": "root",
                "routineId": routine_id,
                "expectedFingerprint": "any-fingerprint",
            })),
        )
        .await
        .unwrap();
    assert_eq!(refused["isError"], true, "{refused:?}");
    assert_eq!(
        refused["structuredContent"]["error"]["code"],
        "PROJECT_UNAVAILABLE"
    );
    assert!(!outside.join(".svode/index.db").exists());
    assert!(!outside.join(".svode/routines.db").exists());
    assert!(registry::find_by_path(&f.config, &outside).is_err());
    assert!(f.lifecycle.status().work.is_empty());
    assert!(
        f.listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );

    external.close().await.unwrap();
    agent_server.abort();
    f.placement.agents().shutdown().await;
}

#[tokio::test]
#[ignore = "requires exact built svode-mcp binary"]
async fn actual_prepared_mcp_stdio_run_routine_end_to_end() {
    use svode_core::routines::{
        model::{RoutineManualProjection, RoutineRunTerminalStatus},
        operational::read_run_by_id,
    };

    let binary = PathBuf::from(
        std::env::var_os("SVODE_TEST_MCP_BIN").expect("exact built svode-mcp binary"),
    );
    assert!(binary.is_absolute() && binary.is_file());
    #[cfg(target_os = "macos")]
    let config = Path::new("Library/Application Support/config");
    #[cfg(target_os = "linux")]
    let config = Path::new("config");
    let f = RecoveryClaimFixture::new_with_config_relative(
        Path::new("/tmp"),
        true,
        foreground_spec(vec![]).guarantees,
        config,
    )
    .await;
    let home = f.project.parent().unwrap();
    let (_, _, routine_id) = seed_current_fixture(&f).await;
    open_clean_current_fixture(&f).await;

    let owner = service::resolve_owner(
        &f.project,
        &f.project,
        "root",
        ".",
        RoutineOwnerInputKind::RegisteredSpace,
    )
    .unwrap();
    let fingerprint = service::discover_owner(&owner)
        .await
        .unwrap()
        .routines
        .remove(0)
        .fingerprint;

    let listener = f
        .placement
        .projects()
        .bind_prepared_agent_listener(&f.lifecycle)
        .await
        .unwrap();
    let agent_server =
        spawn_contextual_agent_server(listener, f.placement.clone(), f.access.clone());

    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "run_routine",
                "arguments": {
                    "spaceId": "root",
                    "routineId": routine_id,
                    "expectedFingerprint": fingerprint,
                }
            }
        }),
    ];
    let input = f.config.join("stdio-run-routine.stdin");
    fs::write(
        &input,
        requests
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    let mut command = std::process::Command::new(&binary);
    command
        .args(["--app", "server"])
        .current_dir(&f.project)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("SVODE_PRODUCT_IDENTIFIER", "config")
        .env("SVODE_MCP_PROJECT_PATH", &f.project)
        .env_remove("SVODE_MCP_MANAGED_AGENT_TOKEN")
        .env_remove("SVODE_MCP_ROUTINE_CALLER_TOKEN")
        .env("SVODE_MCP_DISCOVERY", f.config.join("missing-old-wire"))
        .env("PATH", "")
        .stdin(fs::File::open(&input).unwrap())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    let responses: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect();
    assert_eq!(responses.len(), requests.len(), "{stdout}\n{stderr}");
    assert_eq!(
        responses[1]["result"]["tools"],
        serde_json::to_value(svode_tools::catalog::definitions()).unwrap()
    );
    assert!(
        !responses[2]["result"]["isError"].as_bool().unwrap_or(false),
        "{responses:?}"
    );
    let launched = &responses[2]["result"]["structuredContent"];
    assert_eq!(launched["status"], "started", "{launched:?}");
    assert_eq!(launched["routineId"], routine_id);
    assert_eq!(launched["sourceSessionId"], "current-fixture-session");
    let run_id = launched["routineRunId"].as_str().unwrap().to_owned();

    wait_for_work_empty(&f.lifecycle).await;
    let pool = f
        .placement
        .projects()
        .routines()
        .reopen_current_verified(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    let stored = read_run_by_id(&pool, &run_id).await.unwrap().unwrap();
    assert_eq!(stored.terminal_status, Some(RoutineRunTerminalStatus::Done));
    assert!(!stored.has_unreleased_execution_scope());
    assert_eq!(
        stored
            .admission
            .as_ref()
            .and_then(|admission| admission.manual_request.as_ref())
            .map(|request| request.projection),
        Some(RoutineManualProjection::Agent)
    );

    agent_server.abort();
    f.placement.agents().shutdown().await;
}
