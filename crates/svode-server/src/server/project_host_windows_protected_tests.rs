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
    RoutineAction, RoutineDefinition, RoutineHistoryPage, RoutineOwnerDescriptor,
    RoutineOwnerInputKind, RoutineOwnerKind, RoutineRunTerminalStatus, RoutineTrigger,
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

const WINDOWS_ACTOR_ID: &str = "01arz3ndektsv4rrffq69g5fav";
const WINDOWS_ROUTINE_PORTABLE_ID: &str = "01arz3ndektsv4rrffq69g5faw";
// These tests include real NTFS flushes, Git, and PowerShell startup.
// One protected dispatch alone can take over 45s on a loaded Windows host.
const FIXTURE_TRANSITION: Duration = Duration::from_secs(60);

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
# Console.In is a synchronized TextReader. Its ReadLineAsync blocks until
# the next request, so it cannot watch both cancellation and hold removal.
$reader = [System.IO.StreamReader]::new([Console]::OpenStandardInput(), [System.Text.UTF8Encoding]::new($false))
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$base = $PSCommandPath
$holdPrompt = "$base.hold-prompt"
$prompted = "$base.prompted"
$tokenFile = "$base.token"
$modeFile = "$base.terminal-mode"
$child = $null
$pendingRead = $null
while ($true) {
    if ($null -ne $pendingRead) {
        $line = $pendingRead.GetAwaiter().GetResult()
        $pendingRead = $null
    } else {
        $line = $reader.ReadLine()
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
        if ($env:SVODE_MCP_MANAGED_AGENT_TOKEN) {
            [System.IO.File]::WriteAllText($tokenFile, $env:SVODE_MCP_MANAGED_AGENT_TOKEN, [System.Text.UTF8Encoding]::new($false))
        }
        Add-Content -Path $prompted -Value $line -Encoding UTF8
        $pendingRead = $reader.ReadLineAsync()
        $wait = [Diagnostics.Stopwatch]::StartNew()
        while ((Test-Path $holdPrompt) -and ($wait.Elapsed.TotalSeconds -lt 60)) {
            if ($pendingRead.IsCompleted) {
                $nextLine = $pendingRead.GetAwaiter().GetResult()
                $pendingRead = $null
                if ($null -eq $nextLine) { exit 0 }
                if ($nextLine -match '"method"\s*:\s*"session/cancel"') {
                    Set-Content -Path $modeFile -Value 'cancelled' -NoNewline -Encoding UTF8
                    if (Test-Path $holdPrompt) { Remove-Item -Path $holdPrompt -Force -ErrorAction SilentlyContinue }
                    break
                }
                $pendingRead = $reader.ReadLineAsync()
            }
            Start-Sleep -Milliseconds 20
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
            enabled: None,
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

// Even an external server checks the installed bundle under a per-profile
// lock. Keep that transaction outside the caller's installation.
async fn run_in_private_profile(test: &str) -> bool {
    const CHILD: &str = "SVODE_PROTECTED_SERVE_FIXTURE_HOME";
    if let Some(home) = std::env::var_os(CHILD) {
        assert_eq!(std::env::var_os("USERPROFILE"), Some(home));
        return false;
    }
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("fixture-home");
    let name = format!("{}::{test}", module_path!().split_once("::").unwrap().1);
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    crate::server::windows_service::isolate_fixture_child(&mut command, root.path()).unwrap();
    let output = command
        .args(["--exact", &name, "--nocapture"])
        .env(CHILD, &home)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success() && home.join(".svode-locks/install.lock").is_file(),
        "{}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

#[tokio::test]
async fn actual_windows_protected_serve_local_routine_r2_detach_rejoin_and_job_cessation() {
    if run_in_private_profile(
        "actual_windows_protected_serve_local_routine_r2_detach_rejoin_and_job_cessation",
    )
    .await
    {
        return;
    }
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

    let mut no_restart = None;
    let serving = Box::pin(crate::server::serve(
        listener,
        host,
        data,
        foreground_spec(vec![project.clone()]),
        false,
        true,
        &mut no_restart,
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
        let initial_consent = client
            .call(
                target.clone(),
                Operation::GetAutomaticConsent.name(),
                consent_params.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            initial_consent,
            json!({"enabled": false, "storageResetPending": false})
        );

        let mut set_consent_params = consent_params;
        set_consent_params.insert("enabled".into(), json!(true));
        let updated_consent = client
            .call(
                target.clone(),
                Operation::SetAutomaticConsent.name(),
                set_consent_params,
            )
            .await
            .unwrap();
        assert_eq!(
            updated_consent,
            json!({"enabled": true, "storageResetPending": false})
        );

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
        let release_deadline = tokio::time::Instant::now() + FIXTURE_TRANSITION;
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

    tokio::time::timeout(FIXTURE_TRANSITION * 3, async {
        tokio::join!(async { serving.await.unwrap() }, smoke)
    })
    .await
    .expect("Windows protected R2 lifecycle timed out");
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
    let outcome = tokio::time::timeout(FIXTURE_TRANSITION, completion)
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

#[tokio::test]
async fn actual_windows_protected_contextual_agent_external_active_and_routine_token() {
    use svode_runtime::Capability;
    use svode_runtime::channel::{AgentHelloContext, ChannelError};
    use svode_runtime::local::{Placement, connect_agent_with_context};
    use svode_runtime::project_runtime::{
        LocalMcpActiveContextUpdate, PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT,
    };

    if run_in_private_profile(
        "actual_windows_protected_contextual_agent_external_active_and_routine_token",
    )
    .await
    {
        return;
    }
    let f = Box::pin(WindowsProtectedFixture::new()).await;
    let outside = f._root.path().canonicalize().unwrap().join("outside");
    scaffold::scaffold(&outside, "Outside Home", "", "", scaffold::Storage::Own).unwrap();
    let outside = outside.canonicalize().unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(&outside)
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(
        outside.join("external.md"),
        "---\ntitle: External\n---\nWindows outside Home\n",
    )
    .unwrap();
    fs::write(
        f.project.join("active.md"),
        "---\ntitle: Active\n---\nWindows active window\n",
    )
    .unwrap();
    let hold_prompt = f.script.with_extension("ps1.hold-prompt");
    let token_file = f.script.with_extension("ps1.token");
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
        project: address.clone(),
        space_id: None,
    };
    let mut no_restart = None;
    let serving = Box::pin(crate::server::serve(
        listener,
        host,
        data,
        foreground_spec(vec![project.clone()]),
        false,
        true,
        &mut no_restart,
    ));

    let smoke = async {
        // The Agent pipe is bound after protected recovery. Wait for the
        // Interface handshake, without publishing any active window yet.
        let io = local::connect(&config).await.unwrap();
        let client = ChannelClient::connect(io, hello()).await.unwrap();
        assert_eq!(client.hello().instance_id, instance);

        // 1. Tokenless external OS-local MCP on an unregistered explicit project outside Home.
        let external = connect_agent_with_context(
            &config,
            Placement::Standalone,
            "windows-external-fixture",
            AgentHelloContext {
                project_path: Some(user_facing_path(&outside)),
                caller_cwd: Some(user_facing_path(&project)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(external.hello().instance_id, instance);
        let tools = external.agent_catalogue().await.unwrap();
        let read_page = tools
            .iter()
            .find(|tool| tool.definition["name"] == "read_page")
            .unwrap();
        let ext_res = external
            .call(
                read_page.address.clone(),
                "read_page",
                object(json!({"path": "external.md"})),
            )
            .await
            .unwrap();
        assert_eq!(
            ext_res["structuredContent"]["page"]["body"],
            "Windows outside Home\n"
        );
        // Unregistered project refuses run_routine cleanly without creating any store.
        let ext_run_routine = tools
            .iter()
            .find(|tool| tool.definition["name"] == "run_routine")
            .expect("run_routine in Windows Agent catalogue");
        let ext_refused = external
            .call(
                ext_run_routine.address.clone(),
                "run_routine",
                object(json!({
                    "spaceId": "root",
                    "routineId": routine_id,
                    "expectedFingerprint": "any-fingerprint",
                })),
            )
            .await
            .unwrap();
        assert_eq!(ext_refused["isError"], true, "{ext_refused:?}");
        assert_eq!(
            ext_refused["structuredContent"]["error"]["code"],
            "PROJECT_UNAVAILABLE"
        );
        assert!(!outside.join(".svode/index.db").exists());
        assert!(!outside.join(".svode/routines.db").exists());
        assert!(registry::find_by_path(&config, &outside).is_err());
        external.close().await.unwrap();

        // 2. Publish active local window context over the Interface pipe; a tokenless
        //    Agent call with non-project cwd resolves via active window fallback.
        assert!(
            client
                .hello()
                .capabilities
                .contains(&Capability::LocalMcpActiveContext)
        );
        client
            .call(
                RequestAddress::Host,
                PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT,
                object(
                    serde_json::to_value(LocalMcpActiveContextUpdate::Set {
                        revision: 1,
                        project: address.clone(),
                        space_id: None,
                    })
                    .unwrap(),
                ),
            )
            .await
            .unwrap();
        let active_agent = connect_agent_with_context(
            &config,
            Placement::Standalone,
            "windows-active-fixture",
            AgentHelloContext {
                caller_cwd: Some(user_facing_path(&config)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let active_tools = active_agent.agent_catalogue().await.unwrap();
        let active_read = active_tools
            .iter()
            .find(|tool| tool.definition["name"] == "read_page")
            .unwrap();
        let active_res = active_agent
            .call(
                active_read.address.clone(),
                "read_page",
                object(json!({"path": "active.md"})),
            )
            .await
            .unwrap();
        assert_eq!(
            active_res["structuredContent"]["page"]["body"],
            "Windows active window\n"
        );
        active_agent.close().await.unwrap();

        // 3. Invalid non-empty managed token refuses with AGENT_CALLER_ORIGIN_UNVERIFIED
        //    and never downgrades to unmanaged even with an explicit project path.
        let bogus = connect_agent_with_context(
            &config,
            Placement::Standalone,
            "windows-bogus-token",
            AgentHelloContext {
                managed_token: Some("bogus-token".into()),
                project_path: Some(user_facing_path(&outside)),
                caller_cwd: Some(user_facing_path(&project)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            bogus.agent_catalogue().await,
            Err(ChannelError::Operation(svode_runtime::RuntimeError::Operation { ref code, .. }))
                if code == "AGENT_CALLER_ORIGIN_UNVERIFIED"
        ));
        bogus.close().await.unwrap();

        // 4. Actual Routine ACP run issues a runtime-bound token; survives Interface
        //    client detach and is permanently revoked on settlement.
        let key = client.operation_key();
        let mut params = object(json!({
            "spaceId": "root",
            "ownerPath": ".",
            "ownerKind": "registered_space",
            "routineId": routine_id,
        }));
        let launched = client
            .call_keyed(
                target.clone(),
                Operation::DispatchManual.name(),
                params.clone(),
                key,
            )
            .await
            .unwrap();
        assert_eq!(launched["status"], "started");

        let deadline = tokio::time::Instant::now() + FIXTURE_TRANSITION;
        let routine_token = loop {
            if let Ok(token) = fs::read_to_string(&token_file) {
                let token = token.trim().trim_start_matches('\u{feff}').to_owned();
                if !token.is_empty() {
                    break token;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Windows Routine did not publish managed token"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };

        let managed = connect_agent_with_context(
            &config,
            Placement::Standalone,
            "windows-routine-token",
            AgentHelloContext {
                managed_token: Some(routine_token.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let managed_tools = managed.agent_catalogue().await.unwrap();
        let managed_read = managed_tools
            .iter()
            .find(|tool| tool.definition["name"] == "read_page")
            .unwrap();
        let res = managed
            .call(
                managed_read.address.clone(),
                "read_page",
                object(json!({"path": "active.md"})),
            )
            .await
            .unwrap();
        assert_eq!(
            res["structuredContent"]["page"]["body"],
            "Windows active window\n"
        );

        // Detach the Interface client; Routine token still works.
        client.close().await.unwrap();
        let after_detach = managed
            .call(
                managed_read.address.clone(),
                "read_page",
                object(json!({"path": "active.md"})),
            )
            .await
            .unwrap();
        assert_eq!(
            after_detach["structuredContent"]["page"]["body"],
            "Windows active window\n"
        );
        // Live Routine token cannot recurse via run_routine.
        let managed_run_routine = managed_tools
            .iter()
            .find(|tool| tool.definition["name"] == "run_routine")
            .expect("run_routine in Windows managed Agent catalogue");
        let recursive = managed
            .call(
                managed_run_routine.address.clone(),
                "run_routine",
                object(json!({
                    "spaceId": "root",
                    "routineId": routine_id,
                    "expectedFingerprint": "any-fingerprint",
                })),
            )
            .await
            .unwrap();
        assert!(
            !recursive["isError"].as_bool().unwrap_or(false),
            "{recursive:?}"
        );
        assert_eq!(recursive["structuredContent"]["status"], "blocked");
        assert_eq!(
            recursive["structuredContent"]["code"],
            "ROUTINE_RECURSION_GUARD"
        );

        // Release the Routine and wait for settlement + Work clearance.
        fs::remove_file(&hold_prompt).unwrap();
        let io = local::connect(&config).await.unwrap();
        let second = ChannelClient::connect(io, hello()).await.unwrap();
        let settle_deadline = tokio::time::Instant::now() + FIXTURE_TRANSITION;
        loop {
            if status(&second).await.unwrap().work.is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < settle_deadline,
                "Windows Routine Work did not settle"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(matches!(
            managed
                .call(
                    managed_read.address.clone(),
                    "read_page",
                    object(json!({"path": "active.md"})),
                )
                .await,
            Err(ChannelError::Operation(svode_runtime::RuntimeError::Operation { ref code, .. }))
                if code == "AGENT_CALLER_ORIGIN_UNVERIFIED"
        ));
        managed.close().await.unwrap();

        let stale = connect_agent_with_context(
            &config,
            Placement::Standalone,
            "windows-routine-token-stale",
            AgentHelloContext {
                managed_token: Some(routine_token),
                project_path: Some(user_facing_path(&outside)),
                caller_cwd: Some(user_facing_path(&project)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            stale.agent_catalogue().await,
            Err(ChannelError::Operation(svode_runtime::RuntimeError::Operation { ref code, .. }))
                if code == "AGENT_CALLER_ORIGIN_UNVERIFIED"
        ));
        stale.close().await.unwrap();

        // 5. External OS-local MCP on the served project launches run_routine and settles cleanly.
        let served_external = connect_agent_with_context(
            &config,
            Placement::Standalone,
            "windows-served-run-routine",
            AgentHelloContext {
                project_path: Some(user_facing_path(&project)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let served_tools = served_external.agent_catalogue().await.unwrap();
        let list_routines = served_tools
            .iter()
            .find(|tool| tool.definition["name"] == "list_routines")
            .unwrap();
        let run_routine = served_tools
            .iter()
            .find(|tool| tool.definition["name"] == "run_routine")
            .unwrap();
        let listed = served_external
            .call(
                list_routines.address.clone(),
                "list_routines",
                object(json!({"spaceId": "root"})),
            )
            .await
            .unwrap();
        let fp = listed["structuredContent"]["routines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["routineId"].as_str() == Some(routine_id.as_str()))
            .unwrap()["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();
        let mcp_started = served_external
            .call(
                run_routine.address.clone(),
                "run_routine",
                object(json!({
                    "spaceId": "root",
                    "routineId": routine_id,
                    "expectedFingerprint": fp,
                })),
            )
            .await
            .unwrap();
        assert!(
            !mcp_started["isError"].as_bool().unwrap_or(false),
            "{mcp_started:?}"
        );
        assert_eq!(mcp_started["structuredContent"]["status"], "started");
        let settle_deadline_2 = tokio::time::Instant::now() + FIXTURE_TRANSITION;
        loop {
            if status(&second).await.unwrap().work.is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < settle_deadline_2,
                "Windows MCP run_routine Work did not settle"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        served_external.close().await.unwrap();

        params.insert("limit".into(), json!(10));
        let history: RoutineHistoryPage = serde_json::from_value(
            second
                .call(target, Operation::ReadHistory.name(), params)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(history.entries.len(), 2);
        assert_eq!(
            history.entries[0].outcome,
            Some(RoutineRunTerminalStatus::Done)
        );
        assert_eq!(
            history.entries[1].outcome,
            Some(RoutineRunTerminalStatus::Done)
        );
        assert!(matches!(
            request_stop(&second, None).await.unwrap(),
            StopOutcome::Stopping
        ));
        drop(second);
    };

    tokio::time::timeout(FIXTURE_TRANSITION * 5, async {
        tokio::join!(async { serving.await.unwrap() }, smoke)
    })
    .await
    .expect("Windows protected Agent and two Routine dispatches timed out");
}
