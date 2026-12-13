//! An explicitly isolated Windows service fixture. The Task Scheduler action
//! is the verified fixture launcher, not another serving runtime. The actual
//! server remains the one common placement and uses its normal work fence.
//! Production installed source selection and legacy transition are gated.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use serde_json::json;
use svode_core::runtime::device;
use svode_install::windows_fixture::FixtureInstall;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, Lifecycle, LoginSurvival, OwnerAction, RuntimeMode,
    StopOutcome, Supervisor,
};
use svode_runtime::local::control::{LocalControl, request_stop};
use svode_runtime::local::{LocalError, lock_startup, server_lease_held, try_lock_startup};
use tokio::process::Command;

use super::{BUILD, LaunchSpec, Result, START_TIMEOUT, run_placement};

const MANAGER: &str = "--fixture-permanent-launcher";
const SERVE: &str = "--fixture-permanent-instance";
const CONTROL: &str = "--fixture-service";

fn stage<T, E: std::fmt::Display>(
    result: std::result::Result<T, E>,
    operation: impl std::fmt::Display,
) -> Result<T> {
    result.map_err(|error| format!("{operation}: {error}").into())
}

/// Private, fixture-only progress evidence. Write each phase as one record
/// to distinguish an actual error from a missing error file on timeout.
pub(super) fn receipt(config: &Path, phase: impl std::fmt::Display) {
    let private = config.join(".rt");
    if FixtureInstall::at(&private).is_err() {
        return;
    }
    if let Ok(mut log) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(private.join("fixture-manager-trace.log"))
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |value| value.as_millis());
        let _ = log.write_all(format!("{now} pid={} {phase}\n", std::process::id()).as_bytes());
    }
}

pub(super) fn valid_identifier(id: &str) -> bool {
    id.starts_with("svode-fixture-")
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn install(config: &Path) -> Result<FixtureInstall> {
    Ok(FixtureInstall::at(&config.join(".rt"))?)
}

fn control(config: &Path) -> LocalControl {
    LocalControl::new(config, BUILD)
}

fn guarantees() -> Guarantees {
    // E3b proved the interactive user task, not a machine service or boot
    // before an OS interactive session exists.
    Guarantees {
        mode: RuntimeMode::Permanent,
        supervisor: Supervisor::TaskScheduler,
        last_logout: LoginSurvival::No,
        boot_start: BootStart::AfterLogin,
        condition: HostCondition::InteractiveSession,
        action: OwnerAction::KeepInteractiveSession,
    }
}

pub(super) fn is_command(command: &str) -> bool {
    matches!(command, CONTROL | MANAGER | SERVE)
}

pub(super) fn run(command: &str, mut args: impl Iterator<Item = OsString>) -> Result<ExitCode> {
    let identifier = args
        .next()
        .and_then(|value| value.into_string().ok())
        .filter(|id| valid_identifier(id))
        .ok_or("Windows service requires an explicit svode-fixture-* installation")?;
    // Task Scheduler does not inherit the launching client's fixture env.
    // The checked identifier is a single segment; this is the only setting
    // selected here, before any runtime or worker thread is created.
    // SAFETY: this is the single-threaded fixture entry point before creating the executor.
    unsafe { std::env::set_var(device::PRODUCT_IDENTIFIER_ENV, &identifier) };
    if command == SERVE {
        let executable = stage(std::env::current_exe(), "read serving package image")?;
        let config = stage(
            FixtureInstall::configuration_for_active_binary(&executable, &identifier),
            format_args!("validate selected image {}", executable.display()),
        )?;
        stage(
            device::bind_windows_fixture_directory(config),
            "bind serving fixture directory",
        )?;
    }
    let config = device::config_dir().ok_or("No Svode configuration directory is available")?;
    if matches!(command, MANAGER | SERVE) {
        receipt(&config, format_args!("{command} bound fixture directory"));
    }
    let executor = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = executor.block_on(async {
        match command {
            CONTROL => service_control(&config, &identifier, args).await,
            MANAGER if args.next().is_none() => launcher(&config, &identifier).await,
            SERVE if args.next().is_none() => {
                let data = device::data_dir().ok_or("No Svode data directory is available")?;
                let spec = LaunchSpec {
                    paths: Vec::new(),
                    guarantees: guarantees(),
                };
                receipt(&config, "serving entry before common composition");
                let mut no_restart = None;
                stage(
                    run_placement(&config, data, spec, true, true, &mut no_restart).await,
                    "common serving placement",
                )?;
                receipt(&config, "serving entry clean exit");
                Ok(ExitCode::SUCCESS)
            }
            _ => Err("Invalid isolated service command".into()),
        }
    });
    if matches!(command, MANAGER | SERVE) {
        if let Err(error) = &result {
            // Scheduler actions have no attached console. Keep only a
            // bounded diagnostic in the existing isolated runtime root,
            // never in the actual installation or a shared temp directory.
            let _ = executor.block_on(async {
                let lock = lock_startup(&config).await?;
                let mut log = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(lock.directory().join("fixture-manager-errors.log"))?;
                log.write_all(format!("{command}: {error}\n").as_bytes())?;
                Ok::<_, Box<dyn std::error::Error>>(())
            });
        }
    }
    result
}

// No task mutates real system service configuration. The exact app-specific
// fixture identifier and verified launcher path are data, not script text. A
// collision with a foreign definition is an error; no replacement or task
// stop owns another process. The bounded definition is expressly for QA.
const TASK_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if ([Diagnostics.Process]::GetCurrentProcess().SessionId -eq 0 -or ([Security.Principal.WindowsPrincipal]::new($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'The fixture manager requires a normal interactive account' }
$name = $env:SVODE_FIXTURE_TASK
$bin = $env:SVODE_FIXTURE_LAUNCHER
$arg = '--fixture-permanent-launcher ' + $env:SVODE_FIXTURE_ID
$action = $env:SVODE_FIXTURE_OPERATION
function Sid([string]$account) {
  if ($account.StartsWith('S-1-')) { return $account }
  return ([Security.Principal.NTAccount]::new($account)).Translate([Security.Principal.SecurityIdentifier]).Value
}
function Verify($task) {
  if ($task.TaskPath -ne '\' -or $task.TaskName -ne $name -or @($task.Actions).Count -ne 1 -or $task.Actions[0].Execute -ine $bin -or $task.Actions[0].Arguments -ne $arg -or $task.Principal.RunLevel -ne 'Limited' -or $task.Principal.LogonType -ne 'Interactive' -or (Sid $task.Principal.UserId) -ne $identity.User.Value -or @($task.Triggers).Count -ne 1 -or $task.Triggers[0].CimClass.CimClassName -ne 'MSFT_TaskLogonTrigger' -or (Sid $task.Triggers[0].UserId) -ne $identity.User.Value) { throw 'A different task occupies the fixture address' }
}
${taskErrors} = @()
$task = Get-ScheduledTask -TaskName $name -TaskPath '\' -ErrorAction SilentlyContinue -ErrorVariable taskErrors
foreach ($failure in $taskErrors) { if ($failure.CategoryInfo.Category -ne 'ObjectNotFound') { throw $failure } }
if ($null -eq $task -and $action -eq 'register') {
  $launch = New-ScheduledTaskAction -Execute $bin -Argument $arg
  $principal = New-ScheduledTaskPrincipal -UserId $identity.Name -LogonType Interactive -RunLevel Limited
  $trigger = New-ScheduledTaskTrigger -AtLogOn -User $identity.Name
  $trigger.EndBoundary = (Get-Date).AddMinutes(15).ToString('s')
  $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Minutes 15) -DeleteExpiredTaskAfter (New-TimeSpan -Minutes 5) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -MultipleInstances IgnoreNew -RestartCount 1 -RestartInterval (New-TimeSpan -Minutes 1)
  Register-ScheduledTask -TaskName $name -TaskPath '\' -Action $launch -Principal $principal -Trigger $trigger -Settings $settings -Description 'Svode isolated service fixture (expires automatically)' | Out-Null
  $task = Get-ScheduledTask -TaskName $name -TaskPath '\'
}
if ($null -eq $task) { Write-Output 'absent'; exit 0 }
Verify $task
switch ($action) {
  'register' { Write-Output 'registered' }
  'start' { if ($task.State -ne 'Running') { Start-ScheduledTask -TaskName $name -TaskPath '\' }; Write-Output 'started' }
  'status' { if ($task.State -eq 'Running') { Write-Output 'running' } elseif ($task.State -eq 'Ready') { Write-Output 'ready' } else { throw 'Fixture service is not available' } }
  'remove' { if ($task.State -eq 'Running') { throw 'Wait for the fixture service to stop' }; Unregister-ScheduledTask -TaskName $name -TaskPath '\' -Confirm:$false; Write-Output 'removed' }
  default { throw 'Unknown fixture manager operation' }
}
"#;

struct Manager<'a> {
    identifier: &'a str,
    launcher: PathBuf,
}

impl<'a> Manager<'a> {
    fn new(identifier: &'a str, install: &FixtureInstall) -> Result<Self> {
        if !valid_identifier(identifier) {
            return Err("Invalid isolated task identifier".into());
        }
        Ok(Self {
            identifier,
            launcher: install.launcher_binary()?,
        })
    }

    async fn invoke(&self, operation: &'static str) -> Result<String> {
        let system =
            std::env::var_os("SystemRoot").ok_or("Windows system directory unavailable")?;
        let powershell_home = PathBuf::from(system).join("System32/WindowsPowerShell/v1.0");
        let powershell = powershell_home.join("powershell.exe");
        let output = tokio::time::timeout(
            Duration::from_secs(15),
            Command::new(powershell)
                .args(["-NoProfile", "-NonInteractive", "-Command", TASK_SCRIPT])
                .env("PSModulePath", powershell_home.join("Modules"))
                .env("SVODE_FIXTURE_TASK", format!("Svode-{}", self.identifier))
                .env("SVODE_FIXTURE_ID", self.identifier)
                .env(
                    "SVODE_FIXTURE_LAUNCHER",
                    svode_core::system_path::user_facing_path(&self.launcher),
                )
                .env("SVODE_FIXTURE_OPERATION", operation)
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        if !output.status.success() {
            return Err(format!(
                "Isolated user task {operation} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }
}

async fn ensure_no_owner(config: &Path) -> Result<()> {
    if server_lease_held(config).await? {
        return Err("A runtime still holds this installation; no package switch is allowed".into());
    }
    Ok(())
}

async fn service_control(
    config: &Path,
    identifier: &str,
    mut args: impl Iterator<Item = OsString>,
) -> Result<ExitCode> {
    let action = args
        .next()
        .and_then(|value| value.into_string().ok())
        .ok_or("Missing fixture service action")?;
    let args = args.collect::<Vec<_>>();
    match (action.as_str(), args.as_slice()) {
        ("enable", [slot]) => {
            let slot = slot.to_str().ok_or("Invalid package slot")?;
            let lock = lock_startup(config).await?;
            ensure_no_owner(config).await?;
            let install = FixtureInstall::at(&lock.directory())?;
            if install.exists()? {
                return Err("Use the existing isolated fixture selection".into());
            }
            install.initialize(slot)?;
            // Initialization can take time copying the immutable image. A
            // direct fixture contender may have elected itself in that
            // interval; fail closed instead of claiming it is permanent.
            if let Err(error) = ensure_no_owner(config).await {
                install.set_enabled(false)?;
                return Err(error);
            }
            let manager = Manager::new(identifier, &install)?;
            if let Err(error) = manager.invoke("register").await {
                install.set_enabled(false)?;
                return Err(error);
            }
            drop(lock);
            if manager.invoke("start").await? != "started" {
                return Err("Registered fixture task is missing".into());
            }
        }
        ("start", []) => {
            let lock = lock_startup(config).await?;
            let install = FixtureInstall::at(&lock.directory())?;
            if !install.enabled()? {
                return Err("Fixture service was disabled".into());
            }
            let manager = Manager::new(identifier, &install)?;
            drop(lock);
            if manager.invoke("start").await? != "started" {
                return Err("Registered fixture task is missing".into());
            }
        }
        ("status", []) => {
            let install = install(config)?;
            if !install.exists()? {
                println!("{}", json!({"enabled":false}));
                return Ok(ExitCode::SUCCESS);
            }
            let manager = Manager::new(identifier, &install)?;
            let installation = serde_json::to_value(install.status()?)?;
            let registration = manager.invoke("status").await?;
            let runtime = control(config).status().await?;
            println!(
                "{}",
                json!({"installation":installation,"registration":registration,"runtime":runtime})
            );
        }
        ("stage", [slot]) => {
            let lock = lock_startup(config).await?;
            let install = FixtureInstall::at(&lock.directory())?;
            if control(config).join_only().await?.is_none() {
                return Err("Start the existing fixture before staging a live handoff".into());
            }
            install.stage(slot.to_str().ok_or("Invalid package slot")?)?;
        }
        ("confirm", [slot, token]) => {
            let lock = lock_startup(config).await?;
            FixtureInstall::at(&lock.directory())?.confirm(
                slot.to_str().ok_or("Invalid package slot")?,
                token.to_str().ok_or("Invalid confirmation")?.to_owned(),
            )?;
        }
        ("disable", []) | ("disable", [_, _]) => {
            let confirmation = match args.as_slice() {
                [] => None,
                [flag, token] if flag == "--confirm" => {
                    Some(token.to_str().ok_or("Invalid confirmation")?.to_owned())
                }
                _ => return Err("Invalid disable confirmation".into()),
            };
            let lock = lock_startup(config).await?;
            let install = FixtureInstall::at(&lock.directory())?;
            if !install.exists()? {
                return Ok(ExitCode::SUCCESS);
            }
            let manager = Manager::new(identifier, &install)?;
            // Refuse a transition in progress before stopping the owner.
            let report = install.status()?;
            if report.candidate.is_some() && report.error.is_none() {
                return Err("An installation update is pending".into());
            }
            if let Some(client) = control(config).join_only().await? {
                if let StopOutcome::NeedsConfirmation { .. } =
                    request_stop(&client, confirmation).await?
                {
                    return Ok(ExitCode::from(2));
                }
            }
            install.set_enabled(false)?;
            drop(lock);
            tokio::time::timeout(START_TIMEOUT, async {
                loop {
                    if !server_lease_held(config).await?
                        && manager.invoke("status").await? != "running"
                    {
                        return Ok::<_, Box<dyn std::error::Error>>(());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await??;
            manager.invoke("remove").await?;
        }
        _ => {
            return Err(
                "Use the isolated service enable/start/status/stage/confirm/disable actions".into(),
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// A Task Scheduler action does not inherit the QA caller's HOME or PATH.
/// The fixture child must not discover the actual account's Git config,
/// profile, application credentials or shell/user executable directories.
pub(super) fn isolate_fixture_child(command: &mut Command, private: &Path) -> Result<()> {
    let system = PathBuf::from(
        std::env::var_os("SystemRoot").ok_or("Windows system directory unavailable")?,
    );
    let programs = PathBuf::from(
        std::env::var_os("ProgramFiles").ok_or("Windows program directory unavailable")?,
    );
    let system32 = system.join("System32");
    let git = programs.join("Git");
    let path = std::env::join_paths([system32.clone(), git.join("cmd"), git.join("mingw64/bin")])?;
    let home = private.join("fixture-home");
    let temp = home.join("temp");
    let roaming = home.join("AppData/Roaming");
    let local = home.join("AppData/Local");
    for directory in [&temp, &roaming, &local] {
        fs::create_dir_all(directory)?;
    }
    command
        .env_clear()
        .env("SystemRoot", &system)
        .env("WINDIR", &system)
        .env("ProgramFiles", &programs)
        .env("COMSPEC", system32.join("cmd.exe"))
        .env("PATH", path)
        .env("PATHEXT", ".COM;.EXE;.BAT;.CMD")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", roaming)
        .env("LOCALAPPDATA", local)
        .env("TEMP", &temp)
        .env("TMP", temp)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"));
    Ok(())
}

async fn launcher(config: &Path, identifier: &str) -> Result<ExitCode> {
    let executable = stage(
        std::env::current_exe().and_then(|path| path.canonicalize()),
        "resolve running manager image",
    )?;
    let lock = stage(lock_startup(config).await, "acquire fixture startup lock")?;
    receipt(config, "launcher acquired startup lock");
    let install = FixtureInstall::at(&lock.directory())?;
    if !stage(install.enabled(), "read fixture enablement")? {
        return Ok(ExitCode::SUCCESS);
    }
    let manager = stage(
        Manager::new(identifier, &install),
        "validate registered manager image",
    )?;
    if executable
        != stage(
            manager.launcher.canonicalize(),
            "resolve registered manager image",
        )?
        || stage(
            manager.invoke("status").await,
            "inspect registered manager task",
        )? != "running"
    {
        return Err("The registered, verified interactive launcher is required".into());
    }
    receipt(config, "launcher verified registered task");
    stage(ensure_no_owner(config).await, "initial owner absence")?;
    receipt(config, "launcher verified no owner");
    // A prior interrupted launch must not silently accept an unproved active
    // candidate. The previous process is gone, so it is safe to restore it.
    stage(
        install.rollback_boot("Interrupted fixture candidate initialization"),
        "restore interrupted candidate selection",
    )?;
    stage(
        install.cancel_retirement("Former owner did not prove clean retirement"),
        "cancel interrupted retirement",
    )?;
    receipt(config, "launcher recovered pending state");
    drop(lock);
    loop {
        let lock = stage(lock_startup(config).await, "acquire launch transaction")?;
        if !stage(install.enabled(), "read current fixture enablement")? {
            return Ok(ExitCode::SUCCESS);
        }
        stage(
            ensure_no_owner(config).await,
            "verify owner absent before launch",
        )?;
        let binary = stage(install.active_binary(), "validate selected fixture server")?;
        receipt(
            config,
            format_args!("launcher verified selected image {}", binary.display()),
        );
        let mut command = Command::new(&binary);
        stage(
            isolate_fixture_child(&mut command, lock.directory()),
            "prepare isolated server environment",
        )?;
        let log_path = lock.directory().join("fixture-server.log");
        let log = stage(
            fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&log_path),
            format_args!("open fixture server log {}", log_path.display()),
        )?;
        let child = stage(
            command
                .args([SERVE, identifier])
                .stdin(Stdio::null())
                .stderr(Stdio::from(stage(
                    log.try_clone(),
                    "duplicate fixture server log handle",
                )?))
                .stdout(Stdio::from(log))
                .kill_on_drop(true)
                .spawn(),
            format_args!("start selected fixture server {}", binary.display()),
        );
        match &child {
            Ok(child) => receipt(
                config,
                format_args!("launcher spawned selected child {:?}", child.id()),
            ),
            Err(error) => receipt(
                config,
                format_args!("launcher could not spawn selected child: {error}"),
            ),
        }
        drop(lock);
        let result = match child {
            Ok(mut child) => stage(child.wait().await, "wait for selected fixture server"),
            Err(error) => Err(error),
        };
        receipt(
            config,
            format_args!("launcher observed selected child result {result:?}"),
        );
        let lock = stage(lock_startup(config).await, "acquire post-exit transaction")?;
        stage(
            ensure_no_owner(config).await,
            "verify former owner absent after child exit",
        )?;
        if !stage(install.enabled(), "read post-exit enablement")? {
            return Ok(ExitCode::SUCCESS);
        }
        if stage(
            install.rollback_boot("Fixture candidate did not complete startup"),
            "restore failed candidate",
        )? {
            drop(lock);
            continue;
        }
        if result.as_ref().is_ok_and(|exit| exit.success()) {
            if stage(install.begin_boot(), "publish retired candidate selection")? {
                // Only a clean exit after the common fence may publish the
                // pending selection. A vanished lease alone is insufficient.
                drop(lock);
                continue;
            }
            return Ok(ExitCode::SUCCESS);
        }
        stage(
            install.cancel_retirement("Former owner did not prove clean retirement"),
            "cancel unproved retirement",
        )?;
        let exit = result?;
        return Err(format!(
            "The fixture runtime failed ({exit}); the registered manager may restart it"
        )
        .into());
    }
}

/// Called only by the elected common server before accepting any client.
pub(super) async fn enroll(config: &Path) -> Result<()> {
    receipt(config, "serving entry before enrollment lock");
    let lock = stage(
        lock_startup(config).await,
        "acquire fixture enrollment lock",
    )?;
    receipt(config, "serving entry acquired enrollment lock");
    let install = FixtureInstall::at(&lock.directory())?;
    let identifier = std::env::var(device::PRODUCT_IDENTIFIER_ENV)?;
    let manager = stage(
        Manager::new(&identifier, &install),
        "validate fixture manager on enrollment",
    )?;
    if stage(
        manager.invoke("status").await,
        "inspect fixture task on enrollment",
    )? != "running"
    {
        return Err("Interactive fixture manager is not running".into());
    }
    receipt(config, "serving entry verified manager task");
    let binary = stage(
        std::env::current_exe().and_then(|path| path.canonicalize()),
        "resolve enrolled package image",
    )?;
    stage(
        install.finish_boot(&binary),
        "complete fixture package startup",
    )?;
    receipt(config, "serving entry completed enrollment");
    Ok(())
}

/// The common server, not a controller or cached inventory, retires itself.
pub(super) async fn reserve(config: &Path, lifecycle: &Lifecycle) -> Result<bool> {
    let lock = match try_lock_startup(config).await {
        Ok(lock) => lock,
        Err(LocalError::OwnershipBusy) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let install = FixtureInstall::at(&lock.directory())?;
    if !install.enabled()? {
        return Ok(lifecycle.stop_if_idle());
    }
    Ok(install
        .reserve(
            |confirmation| lifecycle.stop_for_update(confirmation),
            || !lifecycle.status().work.is_empty(),
        )?
        .is_some())
}

pub(super) fn on_demand_allowed(config: &Path) -> Result<bool> {
    Ok(!install(config)?.enabled()?)
}
