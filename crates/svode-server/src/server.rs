mod access;
#[cfg(unix)]
mod bridge;
mod connection;
#[cfg(target_os = "macos")]
mod descriptor_limit;
mod indicator;
#[cfg(unix)]
mod launch;
mod menu;
mod project_host;
#[cfg(unix)]
mod service;
#[cfg(all(unix, test))]
mod startup_tests;
mod update;
#[cfg(windows)]
mod windows_service;

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use svode_core::project::registry;
use svode_core::runtime::device;
use svode_install::Layout;
use svode_protocol::{
    ClientClass, ClientHello, ProjectAddress, RequestAddress, SUPPORTED_GENERATIONS,
};
use svode_runtime::channel::ChannelError;
use svode_runtime::channel::{ChannelClient, ChannelResources, serve_channel_with_registry};
use svode_runtime::identity::RuntimeHost;
#[cfg(unix)]
use svode_runtime::lifecycle::StopOutcome;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};
#[cfg(unix)]
use svode_runtime::local::control::request_stop;
use svode_runtime::local::control::{connect_existing, status};
#[cfg(unix)]
use svode_runtime::local::lock_startup;
use svode_runtime::local::{LocalError, LocalListener, LocalStart, ProjectLease, start_or_connect};
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;

use access::{CallerAuthority, ProjectAccess};
use connection::ClientPlacement;
use project_host::ProjectPlacement;

pub(crate) const JOIN_ONLY_STOPPED: &str =
    "Svode runtime is not running. Connect explicitly to start it.";
const BUILD: &str = env!("CARGO_PKG_VERSION");
const MAX_CLIENTS: usize = 64;
const IDLE_GRACE: Duration = Duration::from_secs(3);
const START_TIMEOUT: Duration = Duration::from_secs(12);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LaunchSpec {
    paths: Vec<PathBuf>,
    guarantees: Guarantees,
}

fn foreground_spec(paths: Vec<PathBuf>) -> LaunchSpec {
    LaunchSpec {
        paths,
        guarantees: Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Foreground,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::ForegroundProcess,
            action: OwnerAction::ConnectExplicitly,
        },
    }
}

#[cfg(unix)]
pub fn run(args: impl IntoIterator<Item = OsString>) -> Result<ExitCode> {
    let mut args = args.into_iter().peekable();
    let command = args.peek().and_then(|value| value.to_str());
    match command {
        #[cfg(target_os = "macos")]
        Some("--check-server") => return indicator::run(args),
        Some("--server-indicator") => return indicator::run(args),
        Some("--help" | "-h") => println!(
            "Usage:
  svode-server start [--project <folder> ...]
  svode-server status
  svode-server stop [--confirm <token>]
  svode-server update [--confirm <token>]
  svode-server stdio-bridge [--join-only]
  svode-server service enable [--project <folder> ...] [--confirm <token>]
  svode-server service status
  svode-server service disable [--confirm <token>]
  svode-server --project <folder> [--project <folder> ...]
  svode-server prepare-protected-startup [--confirm-offline-retirement]
  svode-server prepare-protected-generation --confirm-offline-retirement
  svode-server --version"
        ),
        Some("--version" | "-V") => println!("svode-server {BUILD}"),
        _ => {
            // All native routes (including passive status and join-only
            // stdio) must classify the account before socket, host or
            // installation effects. A refusal is not a failed ordinary
            // restart: return before entering the rollback-coupled handoff.
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if matches!(
                command,
                Some("prepare-protected-startup" | "prepare-protected-generation")
            ) {
                // A maintenance/fresh preparation is not part of restart
                // handoff, and must never trigger rollback or start serving.
                update::refuse_preparation_restart()?;
                let executor = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()?;
                return executor.block_on(prepare_protected_startup(args));
            }
            if matches!(command, Some("status" | "update")) {
                guard_installation_command()?;
            } else {
                svode_install::guard_effective_account_ingress().inspect_err(|error| {
                    if command == Some("stdio-bridge") && bridge::desktop() {
                        bridge::refused(error);
                    }
                })?;
            }
            let mut restart = update::Restart::from_environment()?;
            if command == Some("stdio-bridge") {
                bridge::run(args.skip(1))?;
                return Ok(ExitCode::SUCCESS);
            }
            let executor = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let result = executor.block_on(run_installation(args, &mut restart));
            if let (Err(error), Some(restart)) = (&result, restart) {
                restart.rollback(error.as_ref())?;
            }
            return result;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn prepare_protected_startup(args: impl Iterator<Item = OsString>) -> Result<ExitCode> {
    use svode_runtime::local::{
        FirstOpenMode, prepare_controlled_installed_generation, prepare_installed_first_open,
    };
    let args = args.collect::<Vec<_>>();
    let offline =
        |args: &[OsString]| matches!(args, [confirm] if confirm == "--confirm-offline-retirement");
    match args.split_first() {
        Some((command, rest)) if command == "prepare-protected-generation" && offline(rest) => {
            prepare_controlled_installed_generation().await?;
        }
        Some((command, rest)) if command == "prepare-protected-startup" => {
            let mode = match rest {
                [] => FirstOpenMode::Fresh,
                _ if offline(rest) => FirstOpenMode::ControlledLegacyAfterOfflineVerification,
                _ => return Err("Invalid first-open preparation arguments".into()),
            };
            prepare_installed_first_open(mode, foreground_spec(Vec::new()).guarantees).await?;
        }
        _ => return Err("Controlled legacy preparation requires separately verified offline retirement or reboot and --confirm-offline-retirement".into()),
    }
    print_json(&json!({"outcome": "prepared_not_serving"}))?;
    Ok(ExitCode::SUCCESS)
}

// Even while work keeps the candidate waiting, the serving process
// briefly holds the writer lock on each retirement check. Retry only
// contention, before opening a channel or applying any confirmation.
fn guard_installation_command() -> Result<()> {
    // Stay below a single 250 ms retirement poll. A persistent writer
    // remains a prehost refusal, including during first publication.
    let deadline = std::time::Instant::now() + Duration::from_millis(150);
    loop {
        match svode_install::guard_effective_account_ingress() {
            Err(error)
                if error.code == "INSTALL_UPDATE_IN_PROGRESS"
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(30));
            }
            result => return result.map_err(Into::into),
        }
    }
}

async fn installation_command(
    config: &Path,
    mut args: std::iter::Peekable<impl Iterator<Item = OsString>>,
) -> Result<ExitCode> {
    match args.peek().and_then(|value| value.to_str()) {
        Some("status") => {
            if args.count() != 1 {
                return Err("status takes no arguments".into());
            }
            let lifecycle = match join(config).await? {
                Some(client) => Some(status(&client).await?),
                None => None,
            };
            let report = update::inspect(lifecycle.as_ref())?;
            #[cfg(unix)]
            let mut report = report;
            #[cfg(unix)]
            if lifecycle.is_none() {
                let record = service::Config::read(config)?;
                if record.enabled() {
                    report["guarantees"] = json!(record.configured_guarantees().await?);
                }
            }
            print_json(&report)?;
        }
        Some("update") => {
            let args = args.skip(1).collect::<Vec<_>>();
            let confirmation = match args.as_slice() {
                [] => None,
                [option, token] if option == "--confirm" => {
                    Some(token.to_str().ok_or("Invalid update confirmation")?)
                }
                _ => return Err("Use update [--confirm <token>]".into()),
            };
            return update::apply(config, confirmation).await;
        }
        _ => return Err("Expected status or update".into()),
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(unix)]
async fn run_installation(
    mut args: std::iter::Peekable<impl Iterator<Item = OsString>>,
    restart: &mut Option<update::Restart>,
) -> Result<ExitCode> {
    let config = device::config_dir().ok_or("No Svode configuration directory is available")?;
    let command = args.peek().and_then(|value| value.to_str());
    match command {
        Some("service") => return service::control(&config, args.skip(1)).await,
        Some("status" | "update") => return installation_command(&config, args).await,
        Some("stop") => {
            let confirmation = match args.skip(1).collect::<Vec<_>>().as_slice() {
                [] => None,
                [option, token] if option == "--confirm" => Some(
                    token
                        .to_str()
                        .ok_or("Invalid stop confirmation")?
                        .to_owned(),
                ),
                _ => return Err("Use stop [--confirm <token>]".into()),
            };
            let Some(client) = join(&config).await? else {
                print_json(&json!({ "outcome": "not_running" }))?;
                return Ok(ExitCode::SUCCESS);
            };
            let outcome = request_stop(&client, confirmation).await?;
            print_json(&outcome)?;
            return Ok(match outcome {
                StopOutcome::Stopping => ExitCode::SUCCESS,
                StopOutcome::NeedsConfirmation { .. } => ExitCode::from(2),
            });
        }
        Some("start") => {
            let paths = parse_projects(args.skip(1))?;
            let (client, started) = start(&config, paths, None).await?;
            let report = status(&client).await?;
            // A connection accepted just before a stop might still answer
            // status while its instance closes admission. It is not a join.
            if report.stopping {
                return Err(
                    "The runtime is stopping. Retry the explicit start after it exits.".into(),
                );
            }
            print_json(
                &json!({ "outcome": if started { "started" } else { "joined" }, "status": report }),
            )?;
        }
        _ => {
            let data = device::data_dir().ok_or("No Svode data directory is available")?;
            let permanent = command == Some(launch::PERMANENT_ARGUMENT);
            let managed = command == Some(launch::MANAGED_ARGUMENT);
            let spec = if permanent {
                if args.count() != 1 {
                    return Err("Invalid permanent server arguments".into());
                }
                let record = service::Config::read(&config)?;
                if !record.enabled() {
                    service::refuse_disabled_handoff(restart.is_some())?;
                    return Ok(ExitCode::SUCCESS);
                }
                service::spec(&config, record).await?
            } else if managed {
                if args.count() != 1 {
                    return Err("Invalid managed server arguments".into());
                }
                launch::read_spec(&config)?
            } else {
                let paths = parse_projects(args)?;
                if paths.is_empty() {
                    return Err("Specify one or more existing projects with --project".into());
                }
                foreground_spec(paths)
            };
            run_placement(&config, data, spec, managed, permanent, restart).await?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

// Explicit isolated fixtures and guarded installed Desktop preparations share
// the single common protected placement without promoting FixtureInstall into production.
fn installed_config() -> Result<PathBuf> {
    let home = svode_install::effective_home()?;
    let layout = Layout::user()?;
    let config = device::installed_config_dir(&home)
        .filter(|path| Some(path) == device::config_dir().as_ref())
        .ok_or("No verified installed Svode configuration directory is available")?;
    if layout.root() != home.join(".svode") {
        return Err("Installed Svode layout does not match the effective account".into());
    }
    Ok(config)
}

#[cfg(windows)]
pub fn run(args: impl IntoIterator<Item = OsString>) -> Result<ExitCode> {
    let mut args = args.into_iter().peekable();
    let command = args.peek().and_then(|command| command.to_str());
    match command {
        Some("--check-server") => {
            // SAFETY: detach only this one-shot Start menu process before
            // checking installation state. The resident child uses pipes.
            unsafe { windows_sys::Win32::System::Console::FreeConsole() };
            return indicator::run(args);
        }
        Some("--server-indicator") => return indicator::run(args),
        Some("--help" | "-h") => println!(
            "Usage:\n  svode-server --fixture-foreground [--project <folder> ...]\n  svode-server --fixture-on-demand\n  svode-server --installed-on-demand\n  svode-server status\n  svode-server update [--confirm <token>]\n  svode-server prepare-protected-startup [--confirm-offline-retirement]\n  svode-server prepare-protected-generation --confirm-offline-retirement\n  svode-server --version"
        ),
        Some("--version" | "-V") => println!("svode-server {BUILD}"),
        Some("prepare-protected-startup" | "prepare-protected-generation") => {
            // The preparation owners guard ingress before opening any scope.
            update::refuse_preparation_restart()?;
            let executor = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            return executor.block_on(prepare_protected_startup(args));
        }
        Some("status" | "update") => {
            guard_installation_command()?;
            update::refuse_preparation_restart()?;
            let config = installed_config()?;
            return tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(installation_command(&config, args));
        }
        Some("--installed-on-demand") => {
            let _ = args.next();
            if args.next().is_some() {
                return Err("Windows installed on-demand bootstrap is host-only".into());
            }
            svode_install::guard_effective_account_ingress()?;
            let mut restart = update::Restart::from_environment()?;
            let config = installed_config()?;
            let layout = Layout::user()?;
            let current = std::env::current_exe()?.canonicalize()?;
            let selected = svode_install::select_installed_server(&layout)?.canonicalize()?;
            if current != selected {
                return Err("Only the verified active immutable generation may start".into());
            }
            svode_runtime::local::LocalOwner::verify_server_start(&config)?;
            let data = device::data_dir().ok_or("No Svode data directory is available")?;
            let spec = LaunchSpec {
                paths: Vec::new(),
                guarantees: Guarantees {
                    mode: RuntimeMode::OnDemand,
                    supervisor: Supervisor::Detached,
                    last_logout: LoginSurvival::Unknown,
                    boot_start: BootStart::NotStarted,
                    condition: HostCondition::NoUserManager,
                    action: OwnerAction::ConnectExplicitly,
                },
            };
            let executor = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let result = executor.block_on(run_placement(
                &config,
                data,
                spec,
                true,
                false,
                &mut restart,
            ));
            if let (Err(error), Some(restart)) = (&result, restart) {
                restart.rollback(error.as_ref())?;
            }
            result?;
        }
        Some(command) if windows_service::is_command(command) => {
            let command = args
                .next()
                .and_then(|value| value.into_string().ok())
                .expect("peeked command");
            return windows_service::run(&command, args);
        }
        Some("--fixture-foreground" | "--fixture-on-demand") => {
            let command = args
                .next()
                .and_then(|value| value.into_string().ok())
                .expect("peeked command");
            let managed = command == "--fixture-on-demand";
            let identifier = std::env::var(device::PRODUCT_IDENTIFIER_ENV)?;
            if !windows_service::valid_identifier(&identifier) {
                return Err(
                    "Windows startup requires an isolated svode-fixture-* installation".into(),
                );
            }
            let config =
                device::config_dir().ok_or("No Svode configuration directory is available")?;
            let data = device::data_dir().ok_or("No Svode data directory is available")?;
            if !windows_service::on_demand_allowed(&config)? {
                return Err(
                    "Use the registered fixture service; no second placement may start".into(),
                );
            }
            let spec = if managed {
                if args.next().is_some() {
                    return Err("Windows on-demand bootstrap is host-only".into());
                }
                LaunchSpec {
                    paths: Vec::new(),
                    guarantees: Guarantees {
                        mode: RuntimeMode::OnDemand,
                        supervisor: Supervisor::Detached,
                        last_logout: LoginSurvival::Unknown,
                        boot_start: BootStart::NotStarted,
                        // No persistent manager is configured by this isolated
                        // startup; never imply a login/boot survival guarantee.
                        condition: HostCondition::NoUserManager,
                        action: OwnerAction::ConnectExplicitly,
                    },
                }
            } else {
                foreground_spec(parse_projects(args)?)
            };
            let mut no_restart = None;
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(run_placement(
                    &config,
                    data,
                    spec,
                    managed,
                    false,
                    &mut no_restart,
                ))?;
        }
        _ => return Err("Windows local startup is not enabled outside an explicit fixture".into()),
    }
    Ok(ExitCode::SUCCESS)
}

async fn run_placement(
    config: &Path,
    data: PathBuf,
    spec: LaunchSpec,
    managed: bool,
    permanent: bool,
    restart: &mut Option<update::Restart>,
) -> Result<()> {
    let replacing = restart.is_some();
    #[cfg(target_os = "linux")]
    update::enter_selected_generation(replacing).await?;
    #[cfg(unix)]
    prepare_server_start(config, !managed && !permanent && !replacing).await?;
    let runtime = Arc::new(RuntimeHost::open(config)?);
    #[cfg(windows)]
    if permanent {
        windows_service::receipt(
            config,
            "common runtime identity opened; begin owner election",
        );
    }
    match local_start(runtime.clone(), replacing).await? {
        LocalStart::Serve(listener) => {
            #[cfg(target_os = "macos")]
            descriptor_limit::raise_for_owner();
            #[cfg(windows)]
            if permanent {
                windows_service::receipt(config, "common owner elected and Interface bound");
            }
            // A direct fixture contender may have read the policy before the
            // permanent manager was enabled. Recheck after election, before
            // admitting work. Registration also rechecks this same lease.
            #[cfg(windows)]
            if !permanent
                && std::env::var(device::PRODUCT_IDENTIFIER_ENV)
                    .is_ok_and(|id| windows_service::valid_identifier(&id))
                && !windows_service::on_demand_allowed(config)?
            {
                return Err(
                    "Use the registered fixture service; no second placement may start".into(),
                );
            }
            serve(listener, runtime, data, spec, managed, restart).await?
        }
        LocalStart::Connected(io) => {
            if replacing {
                return Err("Another Svode runtime claimed the replacement endpoint".into());
            }
            if permanent {
                return Err("A different runtime is already running".into());
            }
            let client = tokio::time::timeout(CONNECT_TIMEOUT, ChannelClient::connect(io, hello()))
                .await??;
            #[cfg(windows)]
            svode_runtime::local::control::LocalControl::new(config, BUILD)
                .verify(&client)
                .await?;
            verify_projects(&client, &runtime, &spec.paths).await?;
            println!("Connected to Svode runtime {}", client.hello().instance_id);
        }
    }
    Ok(())
}

async fn local_start(runtime: Arc<RuntimeHost>, replacing: bool) -> Result<LocalStart> {
    Ok(tokio::time::timeout(START_TIMEOUT, async move {
        loop {
            match start_or_connect(runtime.clone()).await? {
                placement @ LocalStart::Serve(_) => return Ok::<_, LocalError>(placement),
                placement @ LocalStart::Connected(_) if !replacing => return Ok(placement),
                LocalStart::Connected(_) => tokio::time::sleep(Duration::from_millis(30)).await,
            }
        }
    })
    .await??)
}

async fn join(config: &Path) -> Result<Option<ChannelClient>> {
    join_with_welcome_timeout(config, CONNECT_TIMEOUT, || {}).await
}

async fn join_with_welcome_timeout(
    config: &Path,
    welcome_timeout: Duration,
    connected: impl FnOnce(),
) -> Result<Option<ChannelClient>> {
    let Some(io) = connect_existing(config).await? else {
        return Ok(None);
    };

    connected();
    match tokio::time::timeout(welcome_timeout, ChannelClient::connect(io, hello())).await? {
        Ok(client) => {
            #[cfg(windows)]
            svode_runtime::local::control::LocalControl::new(config, BUILD)
                .verify(&client)
                .await?;
            Ok(Some(client))
        }
        Err(ChannelError::Closed) => Ok(None),
        Err(ChannelError::Frame(svode_runtime::framing::FrameError::Io(error)))
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
async fn join_after_launch(
    config: &Path,
    welcome_timeout: Duration,
    mut desktop: bool,
) -> Result<ChannelClient> {
    // The manager confirms exec before protected recovery can answer Hello.
    // The caller bounds this loop and verification by the same deadline.
    loop {
        if let Some(client) = join_with_welcome_timeout(config, welcome_timeout, || {
            if desktop {
                bridge::progress(bridge::Stage::Channel);
                desktop = false;
            }
        })
        .await?
        {
            return Ok(client);
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[cfg(unix)]
async fn prepare_server_start(config: &Path, explicit: bool) -> Result<()> {
    // Installed production scopes (`app.svode.desktop`) enforce strict
    // OwnedAppConfigDirectory + fresh standalone bootstrap before RuntimeHost
    // can touch the directory. Isolated dev/test product identifiers cannot
    // target `app.svode.desktop` and still run full protected StartupGate and
    // recovery in `serve()`.
    if config.file_name().and_then(|name| name.to_str()) == Some(device::PRODUCT_IDENTIFIER) {
        let fresh = explicit.then(|| foreground_spec(Vec::new()).guarantees);
        svode_runtime::local::LocalOwner::prepare_server_start(config, fresh).await?;
    } else if std::fs::symlink_metadata(config).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err("Refusing symlinked configuration directory".into());
    }
    Ok(())
}

#[cfg(unix)]
async fn start(
    config: &Path,
    paths: Vec<PathBuf>,
    desktop_deadline: Option<tokio::time::Instant>,
) -> Result<(ChannelClient, bool)> {
    prepare_server_start(config, true).await?;
    let runtime = RuntimeHost::open(config)?;
    let launch_lock = lock_startup(config).await?;
    if let Some(client) = join(config).await? {
        open_requested_projects(&client, &runtime, &paths).await?;
        service::record_opening(&launch_lock, &runtime, &paths)?;
        return Ok((client, false));
    }
    let layout = Layout::user()?;
    layout.apply_idle_update()?;
    if layout
        .install_status()?
        .pending
        .is_some_and(|pending| pending.restarting)
    {
        let client = tokio::time::timeout(START_TIMEOUT, async {
            loop {
                if let Some(client) = join(config).await?
                    && !status(&client).await?.stopping
                {
                    open_requested_projects(&client, &runtime, &paths).await?;
                    return Ok::<_, Box<dyn std::error::Error>>(client);
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .map_err(|_| "The installed runtime is still restarting. Read status before retrying.")??;
        service::record_opening(&launch_lock, &runtime, &paths)?;
        return Ok((client, false));
    }
    let registered_service = service::Config::read(config)?;
    if registered_service.enabled() {
        let client = service::start_registered(&launch_lock, &runtime, &registered_service).await?;
        service::open_projects(&client, &runtime, &paths).await?;
        service::record_opening(&launch_lock, &runtime, &paths)?;
        return Ok((client, true));
    }
    if desktop_deadline.is_some() {
        bridge::progress(bridge::Stage::Manager);
    }
    let deadline = launch::submit(
        desktop_deadline,
        launch::start(
            &launch_lock,
            &runtime.identity().machine.id.to_string(),
            paths.clone(),
        ),
    )
    .await?;
    if desktop_deadline.is_some() {
        bridge::progress(bridge::Stage::Submitted);
    }
    let client = tokio::time::timeout_at(deadline, async {
        let client = join_after_launch(
            config,
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            desktop_deadline.is_some(),
        )
        .await?;
        verify_projects(&client, &runtime, &paths).await?;
        Ok::<_, Box<dyn std::error::Error>>(client)
    })
    .await
    .map_err(|error| -> Box<dyn std::error::Error> {
        if desktop_deadline.is_some() {
            error.into()
        } else {
            "The user runtime did not become ready. Check the service logs.".into()
        }
    })??;
    service::record_opening(&launch_lock, &runtime, &paths)?;
    Ok((client, true))
}

#[cfg(unix)]
async fn open_requested_projects(
    client: &ChannelClient,
    runtime: &RuntimeHost,
    paths: &[PathBuf],
) -> Result<()> {
    let running = status(client).await?;
    if running.stopping {
        return Err("The runtime is stopping. Retry the explicit start after it exits.".into());
    }
    if running.guarantees.mode == RuntimeMode::Permanent {
        return service::open_projects(client, runtime, paths).await;
    }
    verify_projects(client, runtime, paths).await
}

async fn verify_projects(
    client: &ChannelClient,
    runtime: &RuntimeHost,
    paths: &[PathBuf],
) -> Result<()> {
    if client.hello().machine.id != runtime.identity().machine.id
        || client.caller_identity() != runtime.identity().owner()
    {
        return Err("The running runtime did not authenticate this installation".into());
    }
    for path in paths {
        let project = registry::find_by_path(runtime.config_dir(), path)?;
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            client.call(
                RequestAddress::Space {
                    project: ProjectAddress {
                        machine_id: client.hello().machine.id,
                        project_id: project.id,
                    },
                    space_id: None,
                },
                "get_space_config",
                Map::new(),
            ),
        )
        .await?
        .map_err(|error| format!("Running runtime did not serve {}: {error}", path.display()))?;
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn parse_projects(mut args: impl Iterator<Item = OsString>) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::<PathBuf>::new();
    while let Some(option) = args.next() {
        if option != "--project" {
            return Err(format!("Unknown option: {}", option.to_string_lossy()).into());
        }
        let path =
            PathBuf::from(args.next().ok_or("--project requires a folder")?).canonicalize()?;
        svode_core::space_config::read(&path)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn claim(listener: &LocalListener, paths: Vec<PathBuf>) -> Result<Vec<(PathBuf, ProjectLease)>> {
    // Acquire the whole requested selection before preparing a project.
    paths
        .into_iter()
        .map(|path| {
            let claim = listener.owner().claim_project(&path)?;
            Ok((path, claim))
        })
        .collect()
}

#[cfg(unix)]
const ACCEPT_RETRY: Duration = Duration::from_millis(250);

#[derive(Default)]
struct LocalAccept {
    retry_at: Option<tokio::time::Instant>,
}

impl LocalAccept {
    async fn next<T>(
        &mut self,
        accept: impl Future<Output = std::result::Result<T, LocalError>>,
    ) -> std::result::Result<Option<T>, LocalError> {
        // Other select branches cancel this future. Keep the deadline on
        // the affected listener until it actually expires.
        if let Some(deadline) = self.retry_at {
            tokio::time::sleep_until(deadline).await;
            self.retry_at = None;
        }
        let result = accept.await;
        #[cfg(all(unix, test))]
        let result = result.and_then(startup_tests::accept_result);
        match result {
            Ok(peer) => Ok(Some(peer)),
            Err(LocalError::WrongPeer) => Ok(None),
            #[cfg(unix)]
            Err(LocalError::Io(error)) if error.raw_os_error() == Some(libc::EMFILE) => {
                self.retry_at = Some(tokio::time::Instant::now() + ACCEPT_RETRY);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

async fn serve(
    listener: Box<LocalListener>,
    runtime: Arc<RuntimeHost>,
    data: PathBuf,
    spec: LaunchSpec,
    managed: bool,
    restart: &mut Option<update::Restart>,
) -> Result<()> {
    let permanent = spec.guarantees.mode == RuntimeMode::Permanent;
    let mut installed = if cfg!(windows) && permanent {
        None
    } else {
        match update::Installed::register(restart.as_ref())? {
            update::Registered::External => None,
            update::Registered::Installed(installed) => Some(installed),
            #[cfg(windows)]
            update::Registered::Replaced => return Ok(()),
        }
    };
    if let Some(handoff) = restart.as_mut() {
        if installed.is_none() {
            return Err("The replacement is not the active Svode bundle".into());
        }
        handoff.enrolled();
    }
    #[cfg(unix)]
    let mut terminated = signal(SignalKind::terminate())?;
    #[cfg(unix)]
    let mut interrupted = signal(SignalKind::interrupt())?;
    #[cfg(windows)]
    let mut interrupted = if managed {
        // The detached on-demand process has no client console. The common
        // lifecycle fence is its ordinary shutdown path.
        None
    } else {
        Some(tokio::signal::windows::ctrl_c()?)
    };
    let shutdown = async {
        #[cfg(unix)]
        tokio::select! {
            _ = terminated.recv() => {},
            _ = interrupted.recv() => {},
        }
        #[cfg(windows)]
        match interrupted.as_mut() {
            Some(interrupted) => {
                interrupted.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(shutdown);
    #[cfg(windows)]
    if permanent {
        windows_service::receipt(runtime.config_dir(), "construct common placement");
    }
    let (placement, lifecycle) = ProjectPlacement::prepared_startup_recovery(
        &listener,
        runtime.clone(),
        &data,
        spec.guarantees,
    )?;
    let report = Box::pin(placement.recover_prepared_startup()).await?;
    // A verified bare local owner can still publish the saved list
    // and accept an explicit rescan. Do not complete a handoff, admit
    // service or open a requested source on diagnostic evidence.
    if (report.state == svode_runtime::project_runtime::StartupRecoveryState::Unknown
        && (permanent
            || restart.is_some()
            || !spec.paths.is_empty()
            || !placement.projects().startup_catalogue_available()))
        || (restart.is_some() && lifecycle.has_pending_work())
    {
        return Err("Protected startup inventory could not be verified".into());
    }
    let access = ProjectAccess::new(placement.clone(), listener.owner().clone());
    if permanent {
        #[cfg(windows)]
        {
            windows_service::enroll(runtime.config_dir()).await?;
        }
        #[cfg(unix)]
        {
            let current = service::Config::read(runtime.config_dir())?;
            if !current.enabled() {
                return service::refuse_disabled_handoff(restart.is_some());
            }
            for path in spec.paths {
                let opened = async {
                    let claim = listener.owner().claim_project(&path)?;
                    // Recheck the registry. Approval came from an existing
                    // entry and must never be used to recreate a missing one.
                    let entry = registry::find_by_path(runtime.config_dir(), &path)?;
                    if !current.projects.contains(&entry.id) {
                        return Err("Project is not approved for service".into());
                    }
                    access.open_startup_project(&path, claim).await?;
                    Ok::<_, Box<dyn std::error::Error>>(())
                }
                .await;
                if let Err(error) = opened {
                    if restart.is_some() {
                        placement.shutdown().await?;
                        return Err(error);
                    }
                    tracing::warn!(path = %path.display(), %error, "Service project could not be opened");
                }
            }
        }
    } else {
        let claims = claim(&listener, spec.paths)?;
        // Validate all existing registrations before preparing stores or registering
        // a missing project. Ambiguous aliases must not create a second address.
        let missing = claims
            .iter()
            .filter_map(
                |(path, _)| match registry::find_by_path(runtime.config_dir(), path) {
                    Ok(_) => None,
                    Err(registry::RegistryError::NotRegistered) => Some(Ok(path)),
                    Err(error) => Some(Err(error)),
                },
            )
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !missing.is_empty() {
            return Err("Protected startup cannot create unverified project registrations".into());
        }
        for (path, claim) in claims {
            access.open_startup_project(&path, claim).await?;
        }
    }
    #[cfg(unix)]
    if permanent && !service::Config::read(runtime.config_dir())?.enabled() {
        placement.shutdown().await?;
        return service::refuse_disabled_handoff(restart.is_some());
    }
    // The protected composition owns both native projections.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let mut agent_listener = Some(
        placement
            .projects()
            .bind_prepared_agent_listener(&lifecycle)
            .await?,
    );
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let mut agent_listener: Option<svode_runtime::local::AgentListener> = None;
    let serve_agent = agent_listener.is_some();
    placement.follow_agents();
    // A single short observation of the installation catalogue, not a
    // project watcher. External CLI writes and committed registry changes
    // both invalidate the same Home snapshot.
    let _registry_watcher = {
        let signals = placement.signals().clone();
        match svode_runtime::project_catalogue::follow_registry(
            runtime.config_dir().to_owned(),
            move || {
                signals.publish(&svode_runtime::signals::Signal::Project(
                    svode_runtime::signals::ProjectSignal::RegistryChanged(()),
                ))
            },
        ) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                tracing::warn!(%error, "could not follow the host project catalogue");
                None
            }
        }
    };
    if let Some(handoff) = restart.as_ref() {
        handoff.finish()?;
        *restart = None;
    }

    #[cfg(windows)]
    if permanent {
        windows_service::receipt(
            runtime.config_dir(),
            "common placement enters Interface loop",
        );
    }
    let (stop_scheduler, stopped) = tokio::sync::oneshot::channel();
    let mut scheduler = Box::pin(async {
        let stop = async {
            let _ = stopped.await;
        };
        if cfg!(windows) {
            // A tick can synchronously revalidate every registered path. Windows
            // has to poll accept to replenish each connected pipe instance, even
            // before a peer sends Hello. Keep the one scheduler on the same
            // runtime but off the accept loop and its I/O workers. Dropping
            // the stop sender also closes intake if serving is cancelled.
            let placement = placement.clone();
            let access = access.clone();
            let executor = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                executor.block_on(Box::pin(placement.run_prepared_scheduler(&access, stop)))
            })
            .await
        } else {
            placement.run_prepared_scheduler(&access, stop).await;
            Ok(())
        }
    });
    let mut scheduler_done = false;
    let mut clients = JoinSet::new();
    let mut update_check = tokio::time::interval(Duration::from_millis(250));
    update_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut replacement = None;
    let installed_host = installed.is_some() || (cfg!(windows) && permanent);
    #[cfg(windows)]
    let mut listener = listener;

    let mut observers = if installed_host || cfg!(test) {
        svode_runtime::local::observation::ObservationServer::bind(&listener)
            .await
            .ok()
    } else {
        None
    };
    let mut indicator = JoinSet::new();
    if installed.is_some()
        && let Some(server) = &mut observers
        && installed_config().as_deref().ok() == Some(runtime.config_dir())
    {
        indicator.spawn(indicator::supervise(
            runtime.identity().instance_id.to_string(),
            spec.guarantees.supervisor,
            server.indicator_requests(),
        ));
    }
    let mut interface_accept = LocalAccept::default();
    let mut agent_accept = LocalAccept::default();
    let idle = tokio::time::sleep(IDLE_GRACE);
    tokio::pin!(idle);
    let mut result: Result<()> = loop {
        let connected = clients.len();
        tokio::select! {
            biased;
            _ = &mut shutdown => break Ok(()),
            _ = lifecycle.until_shutdown() => break Ok(()),
            outcome = &mut scheduler, if !scheduler_done => {
                scheduler_done = true;
                if let Err(error) = outcome {
                    break Err(error.into());
                }
            },
            _ = update_check.tick(), if installed_host => {
                #[cfg(windows)]
                if permanent {
                    match windows_service::reserve(runtime.config_dir(), &lifecycle).await {
                        Ok(true) => break Ok(()),
                        Ok(false) => {},
                        Err(error) => tracing::warn!(%error, "Could not prepare the fixture update"),
                    }
                    continue;
                }
                #[cfg(unix)]
                if permanent {
                    match service::Config::read(runtime.config_dir()) {
                        Ok(record) if !record.enabled() => {
                            // A concurrent disable may arrive between the handoff check
                            // and listener startup. Close only once the inventory is idle.
                            if lifecycle.stop_if_idle() {
                                break Ok(());
                            }
                            continue;
                        }
                        Ok(_) => {}
                        Err(error) => tracing::warn!(%error, "Could not check the service registration"),
                    }
                }
                if let Some(installed) = &installed {
                    match installed.reserve(&lifecycle) {
                        Ok(Some(id)) => {
                            replacement = Some(id);
                            break Ok(());
                        }
                        Ok(None) => {}
                        Err(error) => tracing::warn!(%error, "Could not prepare the installed update"),
                    }
                }
            }
            _ = clients.join_next(), if !clients.is_empty() => {
                if clients.is_empty() {
                    idle.as_mut().reset(tokio::time::Instant::now() + IDLE_GRACE);
                }
            },
            accepted = interface_accept.next(listener.accept()), if clients.len() < MAX_CLIENTS => {
                let (io, caller) = match accepted {
                    Ok(Some(accepted)) => accepted,
                    Ok(None) => continue,
                    Err(error) => break Err(error.into()),
                };
                let placement = placement.clone();
                let runtime = runtime.clone();
                let lifecycle = lifecycle.clone();
                let access = access.clone();
                clients.spawn(async move {
                    let result = serve_channel_with_registry(
                        io,
                        &runtime,
                        &caller,
                        |subscriber, owner_device| {
                            let registry = ClientPlacement::registry(
                                placement.clone(),
                                subscriber,
                                lifecycle,
                                // A bare Interface authenticates the local OS account.
                                // Explicit local opening doesn't depend on service mode.
                                owner_device.is_none().then(|| access.clone()),
                                Some(access.clone()),
                                if owner_device.is_some() { CallerAuthority::OwnerDevice } else { CallerAuthority::Local },
                                owner_device.unwrap_or_else(||caller.identity()).device_id.to_string(),
                                owner_device.unwrap_or_else(||caller.identity()),
                            );
                            match owner_device {
                                Some(caller) => registry
                                    .with_owner_profile(runtime.clone(), caller)
                                    .with_project_selection(runtime.clone(), move |selection| {
                                        let access = access.clone();
                                        async move {
                                            match access.select(selection, CallerAuthority::OwnerDevice, false, None).await? {
                                                svode_runtime::project_open::LocalSelectionOutcome::Opened { address } => Ok(address),
                                                svode_runtime::project_open::LocalSelectionOutcome::ConfigUnreadable { .. } => Err(svode_protocol::RuntimeError::AddressDenied),
                                            }
                                        }
                                    }),
                                None => {
                                    let registry = registry
                                        .with_project_catalogue(runtime.clone())
                                        .with_local_automation(runtime.clone());
                                    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                                    let registry = placement.with_local_mcp_active_context(registry, &caller);
                                    registry
                                },
                            }
                        },
                        BUILD,
                        |_, _, registration| placement.serves(Path::new(&registration.path)),
                        ChannelResources {
                            signals: Some(placement.signals()),
                            streams: Some(&placement),
                            allow_owner_devices: cfg!(unix),
                        },
                    )
                    .await;
                    if let Err(error) = result {
                        tracing::debug!("local runtime connection ended: {error}");
                    }
                });
            }
            accepted = agent_accept.next(async {
                agent_listener.as_mut().expect("enabled Agent listener").accept().await
            }), if serve_agent && clients.len() < MAX_CLIENTS => {
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                {
                    let accepted = match accepted {
                        Ok(Some(accepted)) => accepted,
                        Ok(None) => continue,
                        Err(error) => break Err(error.into()),
                    };
                    let placement = placement.clone();
                    let access = access.clone();
                    clients.spawn(async move {
                        if let Err(error) = Box::pin(placement.serve_contextual_prepared_agent(accepted, access)).await {
                            tracing::debug!("local Agent connection ended: {error}");
                        }
                    });
                }
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                {
                    let _ = accepted;
                    unreachable!("protected Agent serving is not prepared on this platform");
                }
            },
            _ = &mut idle, if (managed || permanent) && clients.is_empty() => {
                if permanent {
                    #[cfg(unix)]
                    if !lifecycle.has_pending_work() && let Err(error) = access.reap().await {
                        tracing::warn!(%error, "Could not release idle local projects");
                    }
                    idle.as_mut().reset(tokio::time::Instant::now() + IDLE_GRACE);
                } else {
                    let retired = match &mut installed {
                        Some(installed) => installed.idle_exit(&lifecycle),
                        None => Ok(lifecycle.stop_if_idle()),
                    };
                    match retired {
                        Ok(true) => break Ok(()),
                        Err(error) => break Err(error),
                        Ok(false) => idle.as_mut().reset(tokio::time::Instant::now() + IDLE_GRACE),
                    }
                }
            },
            _ = async {
                if let Some(observer) = &mut observers {
                    if observer.step(&lifecycle, connected).await.is_err() {
                        observers = None;
                    }
                    return;
                }
                std::future::pending::<()>().await;
            } => {}
        }
    };
    drop(observers);
    // Closing the request channel lets the host reap the indicator
    // before publication. A stuck indicator must not delay retirement.
    let _ = tokio::time::timeout(Duration::from_millis(250), indicator.join_next()).await;
    indicator.shutdown().await;
    drop(agent_listener);
    // Close scheduler intake before draining clients. On Windows the scheduler
    // can keep making progress independently of this loop.
    let _ = stop_scheduler.send(());
    clients.shutdown().await;
    lifecycle.drain_observations().await;
    if !scheduler_done && let Err(error) = scheduler.as_mut().await {
        result = Err(error.into());
    }
    drop(scheduler);
    placement.shutdown().await?;
    result?;
    if let (Some(installed), Some(id)) = (installed, replacement) {
        #[cfg(windows)]
        return installed.restart(&id, move || drop((listener, access, placement)));
        #[cfg(unix)]
        return installed.restart(&id);
    }
    Ok(())
}

fn hello() -> ClientHello {
    ClientHello {
        generations: SUPPORTED_GENERATIONS,
        client_class: ClientClass::Cli,
        build: BUILD.to_owned(),
    }
}
