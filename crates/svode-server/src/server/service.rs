//! Explicit registration and device-local approvals of the permanent placement.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use svode_core::project::registry;
use svode_core::runtime::identity::RuntimeIdentity;
use svode_install::host_inspection::HostInstallation;
use svode_install::{Layout, RuntimeKind};
use svode_runtime::channel::{ChannelClient, RequestAddress};
use svode_runtime::identity::RuntimeHost;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, StopOutcome,
    Supervisor,
};
use svode_runtime::local::{self, LocalError, LocalOwner, LocalStartup, Placement, lock_startup};
use svode_runtime::project_open::OPEN_OPERATION;

use super::LaunchSpec;
use super::launch::{Manager, launch_environment, replace_file};
use super::{CONNECT_TIMEOUT, Result, START_TIMEOUT, join, parse_projects};
use super::{print_json, request_stop, status, verify_projects};

const CONFIG_FILE: &str = "service.json";

#[derive(Default, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    enabled: bool,
    supervisor: Option<Supervisor>,
    pub projects: Vec<String>,
}

impl Config {
    pub(super) fn read(config: &Path) -> Result<Self> {
        match File::open(config.join(".rt").join(CONFIG_FILE)) {
            Ok(file) => Ok(serde_json::from_reader(file)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn write(&self, lock: &LocalStartup) -> Result<()> {
        replace_file(&lock.directory().join(CONFIG_FILE), |file| {
            serde_json::to_writer(file, self).map_err(io::Error::other)
        })?;
        Ok(())
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(super) async fn configured_guarantees(&self) -> Result<Guarantees> {
        match self.manager().await {
            Ok(manager) => Ok(manager.permanent_guarantees()),
            Err(error) => {
                tracing::warn!(%error, "Service manager is unavailable");
                Ok(Guarantees {
                    mode: RuntimeMode::Permanent,
                    supervisor: self
                        .supervisor
                        .ok_or("No service manager has been recorded")?,
                    last_logout: LoginSurvival::Unknown,
                    boot_start: BootStart::Unknown,
                    condition: HostCondition::UserManagerUnavailable,
                    action: OwnerAction::ConnectExplicitly,
                })
            }
        }
    }

    async fn manager(&self) -> Result<Manager> {
        Manager::from_registered(
            self.supervisor
                .ok_or("No service manager has been recorded")?,
        )
        .await
    }
}

pub(super) fn refuse_disabled_handoff(replacing: bool) -> Result<()> {
    if replacing {
        return Err("Service registration was disabled during the update".into());
    }
    Ok(())
}

pub(super) async fn control(
    config: &Path,
    args: impl Iterator<Item = OsString>,
) -> Result<ExitCode> {
    let mut args = args.peekable();
    // Desktop owner actions are bound to the saved identity even when the
    // runtime is stopped. This check is read-only and precedes any service
    // registration, initialization, update, launch or stop.
    let expected = if args
        .peek()
        .is_some_and(|argument| argument == "--expected-machine")
    {
        args.next();
        let value = args.next().ok_or("Missing expected machine identity")?;
        let expected = value
            .into_string()
            .map_err(|_| "Invalid expected machine identity")?;
        verify_machine(config, &expected)?;
        Some(expected)
    } else {
        None
    };
    match args.next().as_deref().and_then(|arg| arg.to_str()) {
        Some("status") if args.next().is_none() => {
            if let Some(expected) = expected {
                report_machine(config, &expected).await?;
            } else {
                report(config).await?;
            }
        }
        Some("enable") => {
            let (paths, confirmation) = enable_arguments(args.collect())?;
            return enable(config, paths, confirmation, expected.as_deref()).await;
        }
        Some("disable") => {
            let token = match args.collect::<Vec<_>>().as_slice() {
                [] => None,
                [flag, token] if flag == "--confirm" => Some(confirmation(token)?),
                _ => return Err("Use service disable [--confirm <token>]".into()),
            };
            return disable(config, token, expected.as_deref()).await;
        }
        _ => return Err("Use service enable, service status, or service disable".into()),
    }
    Ok(ExitCode::SUCCESS)
}

fn verify_machine(config: &Path, expected: &str) -> Result<()> {
    if RuntimeIdentity::read_machine(config)
        .map_err(|_| "The saved Svode machine identity could not be verified.")?
        .id
        .to_string()
        != expected
    {
        return Err("A different Svode machine answers this address.".into());
    }
    Ok(())
}

// The per-project service controls of a Desktop installation have a different
// owner. A remote machine-level mode switch only applies to standalone.
fn verify_mode_target(config: &Path, expected: Option<&str>) -> Result<()> {
    if let Some(expected) = expected {
        verify_machine(config, expected)?;
        if !matches!(Layout::user()?.inspect_installation()?,
            HostInstallation::Installed { active, .. } if active.kind == RuntimeKind::Standalone)
        {
            return Err("Machine-level mode changes require a standalone installation.".into());
        }
    }
    Ok(())
}

async fn report_machine(config: &Path, expected: &str) -> Result<()> {
    verify_machine(config, expected)?;
    let installation = Layout::user()?.inspect_installation()?;
    let record = Config::read(config)?;
    let client = join(config).await?;
    let running = match &client {
        Some(client) => Some(status(client).await?),
        None => None,
    };
    let guarantees = match &running {
        Some(running) => Some(running.guarantees),
        None if record.enabled => Some(record.configured_guarantees().await?),
        None => None,
    };
    // No install_status(): that command can recover an abandoned update.
    // Read-only observation must not start or mutate a host installation.
    verify_machine(config, expected)?;
    print_json(&json!({
        "machine": RuntimeIdentity::read_machine(config)?,
        "installation": installation,
        "enabled": record.enabled,
        "cleanupPending": !record.enabled && record.supervisor.is_some(),
        "runtime": running,
        "runtimeBuild": client.as_ref().map(|client| &client.hello().build),
        "guarantees": guarantees,
    }))
}

fn enable_arguments(mut options: Vec<OsString>) -> Result<(Vec<PathBuf>, Option<String>)> {
    let mut confirmation_token = None;
    if let Some(index) = options.iter().step_by(2).position(|arg| arg == "--confirm") {
        let index = index * 2;
        let token = options.get(index + 1).ok_or("--confirm requires a token")?;
        confirmation_token = Some(confirmation(token)?);
        options.drain(index..=index + 1);
    }
    Ok((parse_projects(options.into_iter())?, confirmation_token))
}

fn confirmation(token: &OsString) -> Result<String> {
    Ok(token
        .to_str()
        .ok_or("Invalid stop confirmation")?
        .to_owned())
}

pub(super) async fn report(config: &Path) -> Result<()> {
    let record = Config::read(config)?;
    let running = match join(config).await? {
        Some(client) => Some(status(&client).await?),
        None => None,
    };
    let guarantees = if record.enabled {
        if let Some(running) = running
            .as_ref()
            .filter(|running| running.guarantees.mode == RuntimeMode::Permanent)
        {
            Some(running.guarantees)
        } else {
            Some(record.configured_guarantees().await?)
        }
    } else {
        None
    };
    print_json(&json!({
        "enabled": record.enabled,
        "cleanupPending": !record.enabled && record.supervisor.is_some(),
        "projects": record.projects,
        "runtime": running,
        "guarantees": guarantees,
    }))
}

async fn enable(
    config: &Path,
    projects: Vec<PathBuf>,
    confirmation: Option<String>,
    expected: Option<&str>,
) -> Result<ExitCode> {
    verify_mode_target(config, expected)?;
    super::prepare_server_start(config, expected.is_none()).await?;
    let runtime = RuntimeHost::open(config)?;
    let lock = lock_startup(config).await?;
    verify_mode_target(config, expected)?;
    let before = Config::read(config)?;
    let layout = Layout::user()?;
    let binary = active_binary(&layout)?;
    let installation_id = runtime.identity().machine.id.to_string();
    let mut next = before.clone();
    let project_owner = LocalOwner::embedded(&runtime)?;
    for path in &projects {
        if let Some(owner) = project_owner.project_owner(path)?
            && owner.placement == Placement::Desktop
        {
            return Err(LocalError::ProjectOwned(owner).into());
        }
    }
    if installation_kind(&layout) == Some(RuntimeKind::Desktop)
        && next.projects.is_empty()
        && projects.is_empty()
    {
        return Err("Approve a project explicitly with service enable --project <folder>".into());
    }

    if let Some(client) = join(config).await? {
        let running = status(&client).await?;
        if before.enabled && running.guarantees.mode == RuntimeMode::Permanent && !running.stopping
        {
            open_projects(&client, &runtime, &projects).await?;
            save_approvals(&lock, config, next, &projects)?;
            report(config).await?;
            return Ok(ExitCode::SUCCESS);
        }
        if !stop_and_wait(config, client, confirmation).await? {
            return Ok(ExitCode::from(2));
        }
    }

    if !before.enabled && before.supervisor.is_some() {
        before
            .manager()
            .await?
            .remove_permanent(&installation_id)
            .await?;
    }
    let manager = if before.enabled {
        before.manager().await?
    } else {
        Manager::detect().await?
    };
    next.enabled = true;
    next.supervisor = Some(manager.permanent_guarantees().supervisor);
    if let Err(error) = async {
        next.write(&lock)?;
        let client = launch(&lock, &runtime, &next, &binary).await?;
        open_projects(&client, &runtime, &projects).await?;
        save_approvals(&lock, config, next, &projects)
    }
    .await
    {
        // Undo a new registration only after admission confirms there is no
        // work to interrupt. If a client won that race, leave it running and
        // report the startup error.
        let reverted = rollback(config, &lock, &before, &manager, &installation_id).await;
        return match reverted {
            Ok(()) => Err(error),
            Err(rollback) => {
                Err(format!("{error}. Service recovery also failed: {rollback}").into())
            }
        };
    }
    report(config).await?;
    Ok(ExitCode::SUCCESS)
}

async fn rollback(
    config: &Path,
    lock: &LocalStartup,
    before: &Config,
    manager: &Manager,
    installation_id: &str,
) -> Result<()> {
    if let Some(client) = join(config).await?
        && !stop_and_wait(config, client, None).await?
    {
        return Err("Runtime has admitted work; its service registration was retained".into());
    }
    if !before.enabled {
        let mut cleanup = Config::read(config)?;
        cleanup.enabled = false;
        cleanup.write(lock)?;
        manager.remove_permanent(installation_id).await?;
    }
    before.write(lock)
}

async fn disable(
    config: &Path,
    confirmation: Option<String>,
    expected: Option<&str>,
) -> Result<ExitCode> {
    verify_mode_target(config, expected)?;
    if Config::read(config)?.supervisor.is_none() {
        print_json(&json!({ "outcome": "disabled" }))?;
        return Ok(ExitCode::SUCCESS);
    }
    super::prepare_server_start(config, false).await?;
    let lock = lock_startup(config).await?;
    verify_mode_target(config, expected)?;
    let mut record = Config::read(config)?;
    if record.supervisor.is_none() {
        print_json(&json!({ "outcome": "disabled" }))?;
        return Ok(ExitCode::SUCCESS);
    }

    let runtime = RuntimeHost::open(config)?;
    let manager = record.manager().await?;
    let wait_for_service = match join_during_transition(config).await? {
        None => true,
        Some(client) if status(&client).await?.guarantees.mode == RuntimeMode::Permanent => {
            if !request_stopping(&client, confirmation).await? {
                return Ok(ExitCode::from(2));
            }
            true
        }
        Some(_) => false,
    };

    // Keep the manager address until removal succeeds so a failed operation
    // can be retried. A queued launch sees the disabled registration.
    record.enabled = false;
    record.write(&lock)?;
    if wait_for_service {
        wait_stopped(config).await?;
    }
    manager
        .remove_permanent(&runtime.identity().machine.id.to_string())
        .await?;
    record.supervisor = None;
    if installation_kind(&Layout::user()?) == Some(RuntimeKind::Desktop) {
        record.projects.clear();
    }
    record.write(&lock)?;
    print_json(&json!({ "outcome": "disabled" }))?;
    Ok(ExitCode::SUCCESS)
}

async fn stop_and_wait(
    config: &Path,
    client: ChannelClient,
    confirmation: Option<String>,
) -> Result<bool> {
    if !request_stopping(&client, confirmation).await? {
        return Ok(false);
    }
    drop(client);
    wait_stopped(config).await?;
    Ok(true)
}

async fn request_stopping(client: &ChannelClient, confirmation: Option<String>) -> Result<bool> {
    let outcome = request_stop(client, confirmation).await?;
    if let StopOutcome::NeedsConfirmation { .. } = &outcome {
        print_json(&outcome)?;
        return Ok(false);
    }
    Ok(true)
}

async fn join_during_transition(config: &Path) -> Result<Option<ChannelClient>> {
    tokio::time::timeout(START_TIMEOUT, async {
        loop {
            match join(config).await {
                Err(error) if error.is::<tokio::time::error::Elapsed>() => {
                    if !local::server_lease_held(config).await? {
                        return Ok(None);
                    }
                }
                joined => return joined,
            }
        }
    })
    .await?
}

async fn wait_stopped(config: &Path) -> Result<()> {
    tokio::time::timeout(START_TIMEOUT, async {
        while local::server_lease_held(config).await? {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await?
}

fn active_binary(layout: &Layout) -> Result<PathBuf> {
    let active = layout.active().ok_or("No active Svode installation")?;
    if !active.runs_server() {
        return Err(
            "Install a Svode release that contains the runtime before enabling the service".into(),
        );
    }
    Ok(layout.active_server_binary())
}

fn installation_kind(layout: &Layout) -> Option<RuntimeKind> {
    layout.active().map(|runtime| runtime.record.kind)
}

pub(super) async fn launch(
    lock: &LocalStartup,
    runtime: &RuntimeHost,
    record: &Config,
    binary: &Path,
) -> Result<ChannelClient> {
    record
        .manager()
        .await?
        .start_permanent(
            lock.directory(),
            &runtime.identity().machine.id.to_string(),
            binary,
            &launch_environment(),
        )
        .await?;
    let config = runtime.config_dir();
    tokio::time::timeout(START_TIMEOUT, async {
        loop {
            if let Some(client) = join(config).await? {
                verify_projects(&client, runtime, &[]).await?;
                let running = status(&client).await?;
                if running.guarantees.mode == RuntimeMode::Permanent && !running.stopping {
                    return Ok(client);
                }
                return Err("A different runtime is already running".into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    })
    .await
    .map_err(|_| "The service did not become ready. Check the service logs.")?
}

pub(super) async fn start_registered(
    lock: &LocalStartup,
    runtime: &RuntimeHost,
    record: &Config,
) -> Result<ChannelClient> {
    launch(lock, runtime, record, &active_binary(&Layout::user()?)?).await
}

pub(super) async fn spec(config: &Path, record: Config) -> Result<LaunchSpec> {
    let guarantees = record.manager().await?.permanent_guarantees();
    let mut paths = Vec::new();
    for id in record.projects {
        let path = registry::resolve_id(config, &id).map(|entry| PathBuf::from(entry.path));
        match path {
            Ok(path) => {
                // Missing projects remain approved without preventing any
                // available project from being served.
                match path.canonicalize() {
                    Ok(path) if !paths.contains(&path) => paths.push(path),
                    Ok(_) => {}
                    Err(error) => tracing::warn!(%id, %error, "Service project unavailable"),
                }
            }
            Err(error) => tracing::warn!(%id, %error, "Service project unavailable"),
        }
    }
    Ok(LaunchSpec { paths, guarantees })
}

pub(super) async fn open_projects(
    client: &ChannelClient,
    runtime: &RuntimeHost,
    projects: &[PathBuf],
) -> Result<()> {
    verify_projects(client, runtime, &[]).await?;
    for path in projects {
        let key = client.operation_key();
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            client.call_keyed(
                RequestAddress::Host,
                OPEN_OPERATION,
                Map::from_iter([("path".into(), json!(path))]),
                key,
            ),
        )
        .await??;
    }
    Ok(())
}

pub(super) fn record_opening(
    lock: &LocalStartup,
    runtime: &RuntimeHost,
    projects: &[PathBuf],
) -> Result<()> {
    if projects.is_empty() || installation_kind(&Layout::user()?) != Some(RuntimeKind::Standalone) {
        return Ok(());
    }
    let config = runtime.config_dir();
    save_approvals(lock, config, Config::read(config)?, projects)
}

pub(super) fn remove_selection(
    lock: &LocalStartup,
    runtime: &RuntimeHost,
    id: &str,
) -> Result<Option<Config>> {
    let mut next = Config::read(runtime.config_dir())?;
    let previous = next.clone();
    next.projects.retain(|project| project != id);
    if next.projects != previous.projects {
        next.write(lock)?;
        Ok(Some(previous))
    } else {
        Ok(None)
    }
}

pub(super) fn restore_selection(lock: &LocalStartup, previous: Config) -> Result<()> {
    previous.write(lock)
}

pub(super) fn record_selection(lock: &LocalStartup, runtime: &RuntimeHost, id: &str) -> Result<()> {
    if installation_kind(&Layout::user()?) == Some(RuntimeKind::Standalone) {
        let record = Config::read(runtime.config_dir())?;
        save_approval_ids(lock, record, [id.to_owned()])?;
    }
    Ok(())
}

fn save_approvals(
    lock: &LocalStartup,
    config: &Path,
    record: Config,
    projects: &[PathBuf],
) -> Result<()> {
    let ids = projects
        .iter()
        .map(|path| registry::find_by_path(config, path).map(|entry| entry.id))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    save_approval_ids(lock, record, ids)
}

fn save_approval_ids(
    lock: &LocalStartup,
    mut record: Config,
    ids: impl IntoIterator<Item = String>,
) -> Result<()> {
    let before = record.projects.len();
    for id in ids {
        if !record.projects.contains(&id) {
            record.projects.push(id);
        }
    }
    if record.projects.len() != before {
        record.write(lock)?;
    }
    Ok(())
}
