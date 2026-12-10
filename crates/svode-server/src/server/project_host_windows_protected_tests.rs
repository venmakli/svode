use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_agents::custom::CustomAgentDefinition;
use svode_core::agent_actors::{ActorBinding, AgentActor};
use svode_core::default_agent::DefaultAgent;
use svode_core::index::IndexKey;
use svode_core::project::{registry, scaffold};
use svode_core::routines::model::{
    RoutineAction, RoutineAutomaticConsent, RoutineDefinition, RoutineHistoryPage,
    RoutineOwnerDescriptor, RoutineOwnerInputKind, RoutineOwnerKind, RoutineRunTerminalStatus,
    RoutineTrigger,
};
use svode_core::routines::operational::RoutineRunChangeResult;
use svode_core::routines::{parser, service, store_state::RoutineStoreState};
use svode_core::system_path::user_facing_path;
use svode_runtime::actors::agent_catalog::{
    CatalogMutation, CompoundCatalogMutation, mutate_catalog_compound,
};
use svode_runtime::channel::{ChannelClient, OperationOutcome, RequestAddress};
use svode_runtime::identity::RuntimeHost;
use svode_runtime::lifecycle::StopOutcome;
use svode_runtime::local::{
    self, LocalStart,
    control::{request_stop, status},
};
use svode_runtime::project_runtime::{PreparedCurrentManualDispatch, StartupRecoveryState};
use svode_runtime::routine_execution::Operation;

use super::{CurrentRoutineTaskStart, ProjectPlacement};
use crate::server::{access::ProjectAccess, foreground_spec, hello};

const WINDOWS_ACTOR_ID: &str = "windows-routine-actor";
const WINDOWS_ROUTINE_PORTABLE_ID: &str = "windows-routine-fixture";

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn powershell_exe() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let full = PathBuf::from(root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if full.is_file() {
        full.to_string_lossy().into_owned()
    } else {
        "powershell.exe".into()
    }
}

fn write_windows_acp_script(path: &Path) {
    // Runs inside the Windows Job Object created by ProcessTree. Spawns a
    // long-lived child ping process in the same Job so normal settlement
    // must terminate the Job and observe ActiveProcesses == 0 before
    // releasing the execution fence, live Work, and discovery marker.
    let script = r#"$ErrorActionPreference = 'Stop'
[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$base = $PSCommandPath
$holdPrompt = "$base.hold-prompt"
$prompted = "$base.prompted"
$modeFile = "$base.terminal-mode"
$child = $null
$pendingRead = $null
while ($true) {
    if ($null -ne $pendingRead) {
        $line = $pendingRead.GetAwaiter().GetResult()
        $pendingRead = $null
    } else {
        $line = [Console]::In.ReadLine()
    }
    if ($null -eq $line) { break }
    if ($line -match '"method"\s*:\s*"initialize"') {
        if ($line -match '"id"\s*:\s*([^,}]+)') { $id = $Matches[1] } else { $id = '1' }
        [Console]::Out.WriteLine("{`"jsonrpc`":`"2.0`",`"id`":$id,`"result`":{`"protocolVersion`":1,`"agentCapabilities`":{},`"agentInfo`":{`"name`":`"windows-fixture`",`"version`":`"1`"}}}")
        [Console]::Out.Flush()
    } elseif ($line -match '"method"\s*:\s*"session/new"') {
        if ($line -match '"id"\s*:\s*([^,}]+)') { $id = $Matches[1] } else { $id = '2' }
        [Console]::Out.WriteLine("{`"jsonrpc`":`"2.0`",`"id`":$id,`"result`":{`"sessionId`":`"windows-fixture-session`"}}")
        [Console]::Out.Flush()
    } elseif ($line -match '"method"\s*:\s*"session/prompt"') {
        if ($line -match '"id"\s*:\s*([^,}]+)') { $id = $Matches[1] } else { $id = '3' }
        if ($null -eq $child) {
            $child = Start-Process -FilePath 'cmd.exe' -ArgumentList '/d','/c','ping -n 60 127.0.0.1 >nul' -WindowStyle Hidden -PassThru
        }
        Add-Content -Path $prompted -Value $line -Encoding UTF8
        $pendingRead = [Console]::In.ReadLineAsync()
        $i = 0
        while ((Test-Path $holdPrompt) -and ($i -lt 500)) {
            if ($pendingRead.IsCompleted) {
                $nextLine = $pendingRead.GetAwaiter().GetResult()
                $pendingRead = $null
                if ($null -eq $nextLine) { exit 0 }
                if ($nextLine -match '"method"\s*:\s*"session/cancel"') {
                    Set-Content -Path $modeFile -Value 'cancelled' -NoNewline -Encoding UTF8
                    if (Test-Path $holdPrompt) { Remove-Item -Path $holdPrompt -Force -ErrorAction SilentlyContinue }
                    break
                }
                $pendingRead = [Console]::In.ReadLineAsync()
            }
            Start-Sleep -Milliseconds 20
            $i++
        }
        if (Test-Path $holdPrompt) { exit 73 }
        $mode = 'end'
        if (Test-Path $modeFile) { $mode = (Get-Content -Path $modeFile -Raw).Trim() }
        if ($mode -eq 'cancelled') {
            [Console]::Out.WriteLine("{`"jsonrpc`":`"2.0`",`"id`":$id,`"result`":{`"stopReason`":`"cancelled`"}}")
        } else {
            [Console]::Out.WriteLine("{`"jsonrpc`":`"2.0`",`"id`":$id,`"result`":{`"stopReason`":`"end_turn`"}}")
        }
        [Console]::Out.Flush()
    } elseif ($line -match '"method"\s*:\s*"session/cancel"') {
        Set-Content -Path $modeFile -Value 'cancelled' -NoNewline -Encoding UTF8
        if (Test-Path $holdPrompt) { Remove-Item -Path $holdPrompt -Force -ErrorAction SilentlyContinue }
    }
}
"#;
    fs::write(path, script).unwrap();
}

struct WindowsProtectedFixture {
    _root: tempfile::TempDir,
    config: PathBuf,
    data: PathBuf,
    project: PathBuf,
    project_id: String,
    script: PathBuf,
    routine_id: String,
    host: Arc<RuntimeHost>,
    listener: Box<local::LocalListener>,
}

impl WindowsProtectedFixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let config = base.join("config");
        let data = base.join("data");
        let project = base.join("project");
        svode_core::runtime::device::create_config_dir(&config).unwrap();
        fs::create_dir(&data).unwrap();
        scaffold::scaffold(
            &project,
            "Windows Protected",
            "",
            "",
            scaffold::Storage::Own,
        )
        .unwrap();
        let project = project.canonicalize().unwrap();
        let git_dir = PathBuf::from(user_facing_path(&project));

        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let project_id = registry::register(&config, &project).unwrap();
        let LocalStart::Serve(listener) = local::start_or_connect(host.clone()).await.unwrap()
        else {
            panic!("isolated Windows fixture must elect its own LocalListener");
        };

        let (setup_placement, setup_lifecycle) = ProjectPlacement::prepared_startup_recovery(
            &listener,
            host.clone(),
            &data,
            foreground_spec(vec![]).guarantees,
        )
        .unwrap();

        let cli = setup_placement.git_runtime().require_cli().unwrap();
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Fixture"],
            vec!["config", "user.email", "fixture@example.test"],
            vec!["config", "commit.gpgsign", "false"],
        ] {
            assert_eq!(
                cli.exec_redacted(&git_dir, &args).await.unwrap().exit_code,
                0
            );
        }

        let script = base.join("windows-routine-acp.ps1");
        write_windows_acp_script(&script);
        let script_arg = user_facing_path(&script);
        let (custom, _) = setup_placement
            .setup()
            .add_custom_agent(
                CustomAgentDefinition {
                    name: "Windows fixture agent".into(),
                    command: powershell_exe(),
                    args: vec![
                        "-NoProfile".into(),
                        "-NonInteractive".into(),
                        "-ExecutionPolicy".into(),
                        "Bypass".into(),
                        "-File".into(),
                        script_arg,
                    ],
                    env: Default::default(),
                },
                false,
            )
            .unwrap();
        setup_placement
            .setup()
            .set_default_agent(Some(&DefaultAgent {
                agent: custom.id.agent_id().clone(),
                settings: vec![],
            }))
            .unwrap();

        mutate_catalog_compound(
            &project,
            None,
            CompoundCatalogMutation {
                mutation: CatalogMutation::Create(AgentActor {
                    id: WINDOWS_ACTOR_ID.into(),
                    name: "Windows Review".into(),
                    description: None,
                    binding: ActorBinding::Participant,
                }),
                mode: None,
            },
        )
        .unwrap();

        let definition = RoutineDefinition {
            name: Some("Windows Review".into()),
            description: None,
            enabled: Some(true),
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: format!("agent:{WINDOWS_ACTOR_ID}"),
            },
            body: "Review current Windows project".into(),
        };
        let routine_file = project.join(".routines/review.md");
        fs::create_dir_all(routine_file.parent().unwrap()).unwrap();
        fs::write(
            &routine_file,
            parser::serialize_definition(&definition, WINDOWS_ROUTINE_PORTABLE_ID).unwrap(),
        )
        .unwrap();

        let store = RoutineStoreState::new();
        let pool = store
            .get_or_create(&IndexKey::Root(project.clone()), &project)
            .await
            .unwrap();
        drop(pool);
        store.close_all().await;

        let owner = service::resolve_owner(
            &project,
            &project,
            "root",
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )
        .unwrap();
        let routine_id = service::discover_owner(&owner)
            .await
            .unwrap()
            .routines
            .remove(0)
            .routine_id
            .unwrap();

        // Initialize the real Windows discovery anchor under the startup lock
        // with exact registered sources and existing DB, then close setup handles.
        let startup = local::lock_startup(&config).await.unwrap();
        setup_placement
            .projects()
            .initialize_fresh_routine_discovery_for_test(&setup_lifecycle, &startup)
            .await
            .unwrap();
        drop(startup);
        setup_placement.shutdown().await;
        drop((setup_placement, setup_lifecycle));

        Self {
            _root: root,
            config,
            data,
            project,
            project_id,
            script,
            routine_id,
            host,
            listener,
        }
    }
}

#[tokio::test]
async fn actual_windows_protected_serve_local_routine_r2_detach_rejoin_and_job_cessation() {
    let f = Box::pin(WindowsProtectedFixture::new()).await;
    let hold_prompt = f.script.with_extension("ps1.hold-prompt");
    let prompted = f.script.with_extension("ps1.prompted");
    fs::write(&hold_prompt, "").unwrap();

    let WindowsProtectedFixture {
        _root,
        config,
        data,
        project,
        project_id,
        routine_id,
        host,
        listener,
        ..
    } = f;
    let instance = host.identity().instance_id;
    let address = host.local_project_address(project_id);
    let target = RequestAddress::Space {
        project: address,
        space_id: None,
    };

    let serving = Box::pin(crate::server::serve(
        listener,
        host,
        data,
        foreground_spec(vec![project.clone()]),
        false,
        true,
    ));

    let smoke = async {
        let io = local::connect(&config).await.unwrap();
        let client = ChannelClient::connect(io, hello()).await.unwrap();
        assert_eq!(client.hello().instance_id, instance);

        // Verify local R2 consent operations on the protected Windows server.
        let consent_params = object(json!({
            "spaceId": "root",
            "ownerPath": ".",
            "ownerKind": "registered_space",
        }));
        let initial_consent: RoutineAutomaticConsent = serde_json::from_value(
            client
                .call(
                    target.clone(),
                    Operation::GetAutomaticConsent.name(),
                    consent_params.clone(),
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!initial_consent.enabled);

        let mut set_consent_params = consent_params;
        set_consent_params.insert("enabled".into(), json!(true));
        let updated_consent: RoutineAutomaticConsent = serde_json::from_value(
            client
                .call(
                    target.clone(),
                    Operation::SetAutomaticConsent.name(),
                    set_consent_params,
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(updated_consent.enabled);

        let key = client.operation_key();
        let operation = Operation::DispatchManual.name();
        let mut params = object(json!({
            "spaceId": "root",
            "ownerPath": ".",
            "ownerKind": "registered_space",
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
        // Live fenced Work refuses even confirmed Stop.
        assert!(
            request_stop(&client, Some(live.confirmation))
                .await
                .is_err()
        );
        // Client detach preserves the live server Work.
        client.close().await.unwrap();

        let io = local::connect(&config).await.unwrap();
        let second = ChannelClient::connect(io, hello()).await.unwrap();
        let rejoined = status(&second).await.unwrap();
        assert_eq!(rejoined.instance_id, instance);
        assert_eq!(rejoined.work, live.work);

        // Keyed readback recovers the exact outcome without duplicating dispatch.
        let outcome = second
            .operation_outcome(target.clone(), operation, key)
            .await
            .unwrap();
        assert!(matches!(outcome, OperationOutcome::Completed { value } if value == launched));

        // Release the ACP turn; Windows Job Object termination and confirmed
        // ActiveProcesses == 0 must clear Work, fence, and discovery marker.
        fs::remove_file(&hold_prompt).unwrap();
        let release_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if status(&second).await.unwrap().work.is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < release_deadline,
                "Windows Job cessation did not clear live Routine Work"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        params.insert("limit".into(), json!(10));
        let history: RoutineHistoryPage = serde_json::from_value(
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
            Some(RoutineRunTerminalStatus::Done)
        );
        assert_eq!(fs::read_to_string(&prompted).unwrap().lines().count(), 1);

        assert!(matches!(
            request_stop(&second, None).await.unwrap(),
            StopOutcome::Stopping
        ));
        drop(second);
    };

    let (served, ()) = tokio::time::timeout(Duration::from_secs(45), async {
        tokio::join!(serving, smoke)
    })
    .await
    .unwrap();
    served.unwrap();
}

#[tokio::test]
async fn actual_windows_protected_task_stop_by_run_and_scheduler_tick() {
    let f = Box::pin(WindowsProtectedFixture::new()).await;
    let hold_prompt = f.script.with_extension("ps1.hold-prompt");
    fs::write(&hold_prompt, "").unwrap();

    let (placement, lifecycle) = ProjectPlacement::prepared_startup_recovery(
        &f.listener,
        f.host.clone(),
        &f.data,
        foreground_spec(vec![]).guarantees,
    )
    .unwrap();
    let report = Box::pin(placement.recover_prepared_startup())
        .await
        .unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean);
    let access = ProjectAccess::new(placement.clone(), f.listener.owner().clone());
    let claim = f.listener.owner().claim_project(&f.project).unwrap();
    access
        .open_startup_project(&f.project, claim)
        .await
        .unwrap();

    // Exercise the single Windows scheduler tick on a clean protected placement.
    placement.tick_current_automation(&access).await;

    let mut listener = f.listener;
    let (client_io, accepted) = tokio::join!(
        async {
            use tokio::io::AsyncWriteExt;
            let mut client = local::connect(&f.config).await.unwrap();
            client.write_u8(b'h').await.unwrap();
            client
        },
        listener.accept()
    );
    let _client_io = client_io;
    let (_server_io, caller) = accepted.unwrap();

    let address = f.host.local_project_address(f.project_id.clone());
    let descriptor = RoutineOwnerDescriptor {
        kind: RoutineOwnerKind::Project,
        space_id: "root".into(),
        owner_path: ".".into(),
    };
    let op = svode_runtime::channel::OperationKey {
        instance_id: f.host.identity().instance_id,
        key: "38c358b7-2fc5-4b1f-9a48-e60ae0d1b510".parse().unwrap(),
    };
    let PreparedCurrentManualDispatch::ScopePrepared(handoff) =
        Box::pin(placement.prepare_current_manual_dispatch(
            &caller,
            op,
            &address,
            &descriptor,
            &f.routine_id,
            None,
        ))
        .await
        .unwrap()
    else {
        panic!("Windows manual dispatch must prepare a scoped execution");
    };
    let run_id = handoff.record().routine_run_id.clone();

    let CurrentRoutineTaskStart::Accepted {
        publication,
        git_key,
        completion,
    } = Box::pin(placement.start_current_routine_task(handoff))
        .await
        .unwrap()
    else {
        panic!("Windows manual dispatch must accept prompt");
    };
    assert!(!git_key.is_empty());
    assert_eq!(publication.scope().routine_run_id, run_id);

    // Cancel the exact active scoped turn via stop_current_routine_run.
    placement
        .projects()
        .stop_current_routine_run(&lifecycle, &caller, &address, &run_id)
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(20), completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome.ordinary, Some(RoutineRunChangeResult::Applied));
    assert!(matches!(
        outcome.cessation,
        Some(Ok(RoutineRunChangeResult::Applied))
    ));
    assert!(!lifecycle.has_pending_work());
    assert!(
        listener
            .owner()
            .routine_discovery_inventory(&f.host)
            .unwrap()
            .is_empty()
    );
    placement.shutdown().await;
}
