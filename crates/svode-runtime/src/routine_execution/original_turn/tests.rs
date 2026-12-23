use super::*;
use crate::lifecycle::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use svode_core::{
    routines::{
        model::*,
        operational::{NewAdmittedRoutineRun, RoutineRunAdmitResult, admit_run},
        storage,
    },
    runtime::identity::CallerIdentity,
};
use uuid::Uuid;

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

fn lifecycle() -> Lifecycle {
    Lifecycle::new(
        Uuid::new_v4(),
        Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Detached,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::NoUserManager,
            action: OwnerAction::ConfigureSupervisor,
        },
    )
}

async fn admitted(pool: &SqlitePool, life: &Lifecycle, closed: Arc<AtomicUsize>) -> OriginalTurn {
    let mut admission = metadata();
    admission.runtime.instance_id = life.status().instance_id;
    let run = NewAdmittedRoutineRun {
        routine_run_id: "attempt",
        routine_id: "routine",
        definition_fingerprint: "fingerprint",
        definition: &definition(),
        admission: &admission,
        operation_key: Some(Uuid::new_v4()),
        launch_id: Some("launch"),
        accepted_at: Utc::now(),
    };
    let RoutineRunAdmitResult::Admitted(row) = admit_run(pool, run).await.unwrap() else {
        panic!()
    };
    let work = life
        .admit(Work::AgentTurn {
            agent: "codex".into(),
            session: None,
            cwd: "/project".into(),
        })
        .unwrap();
    OriginalTurn::new(&row, work, move || {
        closed.fetch_add(1, Ordering::SeqCst);
    })
    .unwrap()
}

#[tokio::test]
async fn launch_refusal_with_or_without_a_remaining_session_is_retained_once() {
    let agents = AgentRuntime::default();
    for left in [None, Some(SessionKey::from_acp("codex", "left", true))] {
        let tmp = tempfile::tempdir().unwrap();
        let db = storage::open_pool(&tmp.path().join("runs.db"), false)
            .await
            .unwrap()
            .pool;
        let life = lifecycle();
        let closes = Arc::new(AtomicUsize::new(0));
        let mut turn = admitted(&db, &life, closes.clone()).await;
        assert_eq!(turn.evidence(&agents), ExecutionEvidence::Work);
        let refusal = RoutineLaunchRefusal::new(
            RoutineLaunchRefusalReason::SettingRefused,
            None,
            Some("codex".into()),
        );
        turn.refused(left.clone(), refusal.clone()).unwrap();
        assert_eq!(turn.evidence(&agents), ExecutionEvidence::Finalizing);
        turn.settle(&db).await.unwrap();
        assert!(turn.refused(None, refusal.clone()).is_err());
        assert!(turn.settle(&db).await.is_err());
        let row = read_run_by_id(&db, "attempt").await.unwrap().unwrap();
        assert_eq!(row.launch_refusal, Some(refusal));
        assert_eq!(row.terminal_status, Some(Status::Failed));
        assert!(row.first_prompt_at.is_none());
        assert_eq!(row.source_session_id, left.map(|s| s.session_id));
        assert_eq!(closes.load(Ordering::SeqCst), 1);
        assert!(life.status().work.is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn original_receipt_survives_write_failure_and_releases_work_once() {
    let tmp = tempfile::tempdir().unwrap();
    let db = storage::open_pool(&tmp.path().join("runs.db"), false)
        .await
        .unwrap()
        .pool;
    let life = lifecycle();
    let closes = Arc::new(AtomicUsize::new(0));
    let mut turn = admitted(&db, &life, closes.clone()).await;
    let agents = AgentRuntime::default();
    let connection=agents.connect(svode_agents::AcpLaunch{
        agent:"codex".into(),program:"/bin/sh".into(),
        args:vec!["-c".into(),r#"
while IFS= read -r line; do
  id=${line#'{"id":'}; id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"scripted","version":"1"}}}\n' "$id";;
    *'"method":"session/new"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"original"}}\n' "$id";;
    *'"method":"session/prompt"'*) echo sent >> prompts; printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id";;
  esac
done
"#.into()],
        cwd:tmp.path().to_owned(), environment:None, env:Default::default(), acp_id_is_native:true,
        lists_catalog:false, read_only_open:false,reads_during_external_turn:false,writer_refusal:None,
        session_per_connection:false,keeps_loaded_sessions:false,draft_session:Default::default(),
    }).await.unwrap();
    let key = agents
        .new_session(connection, tmp.path(), &[])
        .await
        .unwrap();
    let client = agents.subscribe(&key).unwrap();
    let mut witness = None;
    turn.dispatch(
        &db,
        &agents,
        connection,
        key.clone(),
        &[PromptPart::text("run")],
        Arc::new(()),
        async || Ok(()),
        |bound| {
            assert_eq!(bound.session(), &key);
            witness = Some(bound);
            Ok(())
        },
    )
    .await
    .unwrap();
    drop(client);
    turn.observe().await.unwrap();
    assert!(!agents.is_current_session_turn(&witness.unwrap()));
    assert_eq!(turn.evidence(&agents), ExecutionEvidence::Finalizing);
    sqlx::query("CREATE TRIGGER delayed BEFORE UPDATE OF terminal_status ON routine_runs BEGIN SELECT RAISE(ABORT,'delay'); END").execute(&db).await.unwrap();
    assert!(turn.settle(&db).await.is_err());
    assert_eq!(life.status().work.len(), 1);
    assert_eq!(closes.load(Ordering::SeqCst), 0);
    assert!(turn.observe().await.is_err());
    assert!(
        turn.dispatch(
            &db,
            &agents,
            connection,
            key,
            &[PromptPart::text("duplicate")],
            Arc::new(()),
            async || Ok(()),
            |_| panic!()
        )
        .await
        .is_err()
    );
    sqlx::query("DROP TRIGGER delayed")
        .execute(&db)
        .await
        .unwrap();
    turn.settle(&db).await.unwrap();
    assert!(turn.settle(&db).await.is_err());
    let row = read_run_by_id(&db, "attempt").await.unwrap().unwrap();
    assert_eq!(row.terminal_status, Some(Status::Done));
    assert_eq!(row.source_session_id.as_deref(), Some("original"));
    assert!(row.first_prompt_at.is_some());
    assert_eq!(closes.load(Ordering::SeqCst), 1);
    assert!(life.status().work.is_empty());
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("prompts")).unwrap(),
        "sent\n"
    );
    agents.close_connection(connection).await.unwrap();
}
