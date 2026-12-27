//! Machine management on the owner-client side. Lifecycle work/admission and
//! service registration remain owned by the host's existing implementations.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use svode_client::recovery::{ConnectionFailure, ConnectionPhase};
use svode_client::{management::Owner, targets::MachineRead};
use svode_core::process::ProcessTree;
use svode_core::runtime::identity::{
    DeviceIdentity, MachineIdentity, ParticipantProfile, ProfileMutation, ProfileSnapshot,
    RuntimeIdentity,
};
use svode_install::host_inspection::HostInstallation;
use svode_protocol::{
    RequestAddress,
    routing::names::{STATUS_OPERATION, STOP_OPERATION},
};
use svode_runtime::channel::{ChannelClient, ChannelError};
use svode_runtime::lifecycle::{Guarantees, LifecycleStatus, RuntimeMode, StopOutcome};
use tauri::{AppHandle, Manager};
use uuid::Uuid;

use super::bridge;
use super::catalog::{MachineCatalog, SavedMachine};
use super::client::Client;
use super::inspection::{SshError, collect_command};
use crate::runtime::remote::RemoteRoutes;

const REPORT_MARKER: &[u8] = b"SVODE-MACHINE-SERVICE-1\n";
mod local_update;

#[tauri::command]
pub(crate) async fn local_machine_update(
    app: AppHandle,
    confirmation: Option<String>,
) -> Result<local_update::UpdateResult, SshError> {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if matches!(
        app.state::<RemoteRoutes>().local_start_intent(),
        Ok(crate::runtime::remote::local::LocalHostIntent::ExplicitInstalledStart)
    ) {
        return local_update::selected(confirmation).await;
    }
    Err(runtime_stopped())
}

const STATUS_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MachineIntent {
    Status,
    Stop,
    Mode,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MachineControlResult {
    StopRequested,
    ModeChanged,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServiceReport {
    pub(super) machine: MachineIdentity,
    pub(super) installation: HostInstallation,
    pub(super) enabled: bool,
    pub(super) cleanup_pending: bool,
    pub(super) runtime: Option<LifecycleStatus>,
    pub(super) runtime_build: Option<String>,
    pub(super) guarantees: Option<Guarantees>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MachineReport {
    pub(crate) phase: ConnectionPhase,
    pub(crate) diagnostic: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) compatibility: Option<bool>,
    pub(crate) guarantees: Option<Guarantees>,
    pub(crate) lifecycle: Option<LifecycleStatus>,
    pub(crate) installation: Option<HostInstallation>,
    pub(crate) service_enabled: Option<bool>,
    pub(crate) cleanup_pending: bool,
    pub(crate) connected: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) local_client: bool,
}

impl MachineReport {
    pub(super) fn blank(phase: ConnectionPhase) -> Self {
        Self {
            phase,
            diagnostic: None,
            version: None,
            compatibility: None,
            guarantees: None,
            lifecycle: None,
            installation: None,
            service_enabled: None,
            cleanup_pending: false,
            connected: false,
            local_client: false,
        }
    }

    pub(super) fn from_service(service: ServiceReport) -> Self {
        let mut report = Self::blank(if service.runtime.is_some() {
            ConnectionPhase::Connecting
        } else {
            ConnectionPhase::RuntimeStopped
        });
        report.version = service
            .runtime_build
            .or_else(|| match &service.installation {
                HostInstallation::Installed { active, .. } => Some(active.version.clone()),
                _ => None,
            });
        report.guarantees = service.guarantees;
        report.lifecycle = service.runtime;
        report.installation = Some(service.installation);
        report.service_enabled = Some(service.enabled);
        report.cleanup_pending = service.cleanup_pending;
        report
    }

    pub(super) fn connection_failure(&mut self, failure: ConnectionFailure) {
        self.phase = failure.phase;
        self.diagnostic = failure.diagnostic;
        self.compatibility = match self.phase {
            ConnectionPhase::UpdateHost | ConnectionPhase::UpdateClient => Some(false),
            _ => None,
        };
        // An unauthenticated endpoint cannot supply work confirmation or
        // authorize a mode change while a runtime appears to be running.
        self.lifecycle = None;
    }

    pub(super) async fn observe(&mut self, channel: &ChannelClient) -> Result<(), SshError> {
        self.compatibility = Some(true);
        self.version = Some(channel.hello().build.clone());
        self.phase = ConnectionPhase::Connected;
        self.diagnostic = None;
        let lifecycle = read_lifecycle(channel).await?;
        self.set_lifecycle(lifecycle);
        Ok(())
    }

    pub(super) fn set_lifecycle(&mut self, lifecycle: LifecycleStatus) {
        self.phase = if lifecycle.stopping {
            ConnectionPhase::Stopping
        } else {
            ConnectionPhase::Connected
        };
        self.guarantees = Some(lifecycle.guarantees);
        self.lifecycle = Some(lifecycle);
    }
}

pub(super) async fn read_lifecycle(channel: &ChannelClient) -> Result<LifecycleStatus, SshError> {
    if svode_client::management::admit_host(channel.hello(), STATUS_OPERATION).is_err() {
        return Err(SshError::new(
            "SSH_LIFECYCLE_UNAVAILABLE",
            "This runtime does not advertise machine lifecycle controls.",
        ));
    }
    let value = tokio::time::timeout(
        STATUS_TIMEOUT,
        channel.call(RequestAddress::Host, STATUS_OPERATION, Map::new()),
    )
    .await
    .map_err(|_| {
        SshError::new(
            "SSH_TIMEOUT",
            "The host did not answer the lifecycle status request.",
        )
    })?
    .map_err(SshError::channel)?;
    let status: LifecycleStatus = serde_json::from_value(value)
        .map_err(|error| SshError::new("SSH_STATUS_INVALID", error.to_string()))?;
    if status.instance_id != channel.hello().instance_id {
        return Err(changed_runtime());
    }
    Ok(status)
}

fn changed_runtime() -> SshError {
    SshError::new(
        "SSH_RUNTIME_CHANGED",
        "The runtime instance has changed. Check machine status before trying again.",
    )
}

pub(super) async fn stop_runtime(
    channel: &ChannelClient,
    confirmation: Option<String>,
) -> Result<StopOutcome, SshError> {
    if svode_client::management::admit_host(channel.hello(), STOP_OPERATION).is_err() {
        return Err(SshError::new(
            "SSH_LIFECYCLE_UNAVAILABLE",
            "This runtime does not advertise machine lifecycle controls.",
        ));
    }
    // No replay on loss of a response. The next action is a read-only status
    // check, never another stop of a possibly different instance.
    let reply = tokio::time::timeout(
        STATUS_TIMEOUT,
        channel.call(
            RequestAddress::Host,
            STOP_OPERATION,
            Map::from_iter([("confirmation".into(), json!(confirmation))]),
        ),
    )
    .await;
    let value = match reply {
        Ok(Ok(value)) => value,
        _ => {
            return Err(SshError::new(
                "SSH_OUTCOME_UNKNOWN",
                "The stop outcome is unknown. Check machine status before trying again.",
            ));
        }
    };
    let outcome: StopOutcome = serde_json::from_value(value).map_err(|_| {
        SshError::new(
            "SSH_OUTCOME_UNKNOWN",
            "The stop outcome is unknown. Check machine status before trying again.",
        )
    })?;
    if let StopOutcome::NeedsConfirmation { status } = &outcome
        && status.instance_id != channel.hello().instance_id
    {
        return Err(changed_runtime());
    }
    Ok(outcome)
}

/// The only service control commands the client can construct. Machine and
/// confirmation are separate data arguments to a fixed script, not SSH shell
/// syntax. The guarded CLI refuses an old/mismatched machine before mutation.
pub(super) fn service_command(
    machine: Uuid,
    mode: Option<RuntimeMode>,
    confirmation: Option<&str>,
) -> Result<String, SshError> {
    let invalid = || SshError::new("SSH_STATUS_INVALID", "Invalid service confirmation.");
    if (confirmation.is_some() && mode.is_none())
        || confirmation.is_some_and(|token| {
            token.is_empty()
                || token.len() > 512
                || !token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-:/.+".contains(&b))
        })
    {
        return Err(invalid());
    }
    let args = match (mode, confirmation.is_some()) {
        (None, false) => r#"service --expected-machine "$1" status"#,
        (Some(RuntimeMode::Permanent), false) => r#"service --expected-machine "$1" enable"#,
        (Some(RuntimeMode::OnDemand), false) => r#"service --expected-machine "$1" disable"#,
        (Some(RuntimeMode::Permanent), true) => {
            r#"service --expected-machine "$1" enable --confirm "$2""#
        }
        (Some(RuntimeMode::OnDemand), true) => {
            r#"service --expected-machine "$1" disable --confirm "$2""#
        }
        _ => return Err(invalid()),
    };
    let command = super::server_command(r#"printf "SVODE-MACHINE-SERVICE-1\n"; "#, args);
    Ok(match confirmation {
        Some(token) => format!("{command} -- {machine} {token}"),
        None => format!("{command} -- {machine}"),
    })
}

fn parse_report(bytes: &[u8]) -> Result<Value, SshError> {
    let invalid = || {
        SshError::new(
            "SSH_STATUS_INVALID",
            "Could not read the authenticated machine service report.",
        )
    };
    let offset = bytes
        .split_inclusive(|b| *b == b'\n')
        .scan(0, |offset, line| {
            *offset += line.len();
            Some((line, *offset))
        })
        .find_map(|(line, end)| (line == REPORT_MARKER && end <= 64 * 1024).then_some(end))
        .ok_or_else(invalid)?;
    serde_json::from_slice(&bytes[offset..]).map_err(|_| invalid())
}

pub(super) fn parse_service_report(bytes: &[u8], machine: Uuid) -> Result<ServiceReport, SshError> {
    let report: ServiceReport = serde_json::from_value(parse_report(bytes)?).map_err(|_| {
        SshError::new(
            "SSH_STATUS_INVALID",
            "The host does not provide a guarded machine service report.",
        )
    })?;
    if report.machine.id != machine {
        return Err(SshError::new(
            "SSH_MACHINE_CHANGED",
            "A different machine answers this address.",
        ));
    }
    Ok(report)
}

pub(super) fn read_service_report(
    output: super::inspection::CommandOutput,
    machine: Uuid,
) -> Result<ServiceReport, SshError> {
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        if detail.contains("A different Svode machine answers this address.")
            || detail.contains("The saved Svode machine identity could not be verified.")
        {
            return Err(SshError::new(
                "SSH_MACHINE_CHANGED",
                "The saved Svode machine identity could not be verified at this address.",
            ));
        }
    }
    parse_service_report(&output.success()?, machine)
}

pub(super) enum ModeOutcome {
    Changed,
    NeedsConfirmation(LifecycleStatus),
}

pub(super) fn parse_mode_outcome(
    output: super::inspection::CommandOutput,
    desired: RuntimeMode,
) -> Result<ModeOutcome, SshError> {
    let unknown = || {
        SshError::new(
            "SSH_OUTCOME_UNKNOWN",
            "The mode change was not confirmed. Check machine status before trying again.",
        )
    };
    if output.status.code() == Some(2) {
        return match serde_json::from_value(parse_report(&output.stdout)?).map_err(|_| unknown())? {
            StopOutcome::NeedsConfirmation { status } => Ok(ModeOutcome::NeedsConfirmation(status)),
            _ => Err(unknown()),
        };
    }
    let bytes = output.success().map_err(|error| {
        SshError::new(
            "SSH_OUTCOME_UNKNOWN",
            format!("{}\n{}", unknown().message, error.message),
        )
    })?;
    let value = parse_report(&bytes).map_err(|_| unknown())?;
    let changed = match desired {
        RuntimeMode::Permanent => value["enabled"].as_bool() == Some(true),
        RuntimeMode::OnDemand => value["outcome"].as_str() == Some("disabled"),
    };
    if !changed {
        return Err(unknown());
    }
    Ok(ModeOutcome::Changed)
}

async fn background_service_report(saved: &SavedMachine) -> Result<ServiceReport, SshError> {
    if !super::client::valid_address(&saved.address) {
        return Err(SshError::new(
            "SSH_INVALID_ADDRESS",
            "The saved SSH address is invalid.",
        ));
    }
    let client = Client::background().map_err(SshError::io)?;
    let mut command = client.command(&saved.address);
    command.arg(service_command(saved.machine.id, None, None)?);
    let mut tree = ProcessTree::spawn_without_terminal(&mut command).map_err(SshError::io)?;
    let output = tokio::time::timeout(
        Duration::from_secs(25),
        collect_command(
            &mut tree,
            &[],
            svode_install::portable_inspection::MAX_OUTPUT,
        ),
    )
    .await
    .map_err(|_| SshError::new("SSH_TIMEOUT", "Timed out reading the machine status."))??;
    read_service_report(output, saved.machine.id)
}

/// The authenticated SSH client presents the existing durable device identity.
/// Reading it does not initialize an embedded runtime or start the local host.
pub(crate) fn read_client_device(config: &Path) -> Result<DeviceIdentity, SshError> {
    let (machine, caller) = RuntimeIdentity::read_local(config).map_err(SshError::catalog)?;
    Ok(DeviceIdentity {
        id: caller.device_id,
        name: machine.name,
    })
}

pub(crate) fn ensure_client_device(config: &Path) -> Result<DeviceIdentity, SshError> {
    RuntimeIdentity::ensure_local_device(config).map_err(SshError::catalog)
}

/// Only an explicit new connection may initialize a cold device identity.
/// Passive status and existing bindings continue to use `device` below.
pub(super) async fn device_for_connection(app: &AppHandle) -> Result<DeviceIdentity, SshError> {
    let config = app.path().app_config_dir().map_err(SshError::catalog)?;
    tokio::task::spawn_blocking(move || ensure_client_device(&config))
        .await
        .map_err(SshError::catalog)?
}

pub(crate) async fn device(app: &AppHandle) -> Result<DeviceIdentity, SshError> {
    let config = app.path().app_config_dir().map_err(SshError::catalog)?;
    tokio::task::spawn_blocking(move || read_client_device(&config))
        .await
        .map_err(SshError::catalog)?
}

async fn saved(app: &AppHandle, id: Uuid) -> Result<SavedMachine, SshError> {
    let handle = app.clone();
    tokio::task::spawn_blocking(move || handle.state::<MachineCatalog>().saved_machine(id))
        .await
        .map_err(SshError::catalog)?
}

fn unavailable_profile() -> SshError {
    SshError::new(
        "SSH_PROFILE_UNAVAILABLE",
        "Connect to the saved machine to read its participant profile.",
    )
}

/// A machine profile is host-scoped, even when accessed from a project row.
async fn profile_channel(
    app: &AppHandle,
    id: Uuid,
) -> Result<(MachineRead, Arc<ChannelClient>), SshError> {
    let routes = app.state::<RemoteRoutes>();
    let read = routes
        .begin_machine_read(id)
        .map_err(|_| unavailable_profile())?;
    let record = saved(app, id).await?;
    routes
        .validate_machine_read(&read, true, None)
        .map_err(|_| unavailable_profile())?;
    let channel = if let Some(active) = routes.machine_channel(id) {
        active
    } else {
        Arc::new(
            bridge::join(record.address.clone(), device(app).await?, id)
                .await
                .map_err(|error| {
                    SshError::new(
                        "SSH_PROFILE_UNAVAILABLE",
                        error
                            .diagnostic
                            .unwrap_or_else(|| format!("{:?}", error.error)),
                    )
                })?,
        )
    };
    routes
        .validate_machine_read(
            &read,
            saved(app, id).await?.address == record.address,
            Some(&channel),
        )
        .map_err(|_| unavailable_profile())?;
    Ok((read, channel))
}

fn profile_channel_error(error: ChannelError) -> SshError {
    match error {
        ChannelError::Operation(svode_protocol::RuntimeError::CapabilityUnavailable) => {
            // Older hosts know confirm-first but have no live profile API.
            SshError::new(
                "SSH_PROFILE_UPDATE_HOST",
                "This host does not support reading or editing the participant profile. Update Svode on the host.",
            )
        }
        error => SshError::channel(error),
    }
}

#[tauri::command]
pub(crate) async fn ssh_read_owner_profile(
    app: AppHandle,
    machine_id: Uuid,
) -> Result<ProfileSnapshot, SshError> {
    let (read, channel) = profile_channel(&app, machine_id).await?;
    let owner = Owner::from_host(channel.hello());
    let snapshot = tokio::time::timeout(STATUS_TIMEOUT, channel.read_owner_profile())
        .await
        .map_err(|_| {
            SshError::new(
                "SSH_TIMEOUT",
                "The host did not answer the participant profile request.",
            )
        })?
        .map_err(profile_channel_error)?;
    app.state::<RemoteRoutes>()
        .validate_machine_read(&read, true, Some(&channel))
        .map_err(|_| unavailable_profile())?;
    if owner.profile(snapshot.participant_id).is_err() {
        return Err(SshError::new(
            "SSH_PROFILE_UNAVAILABLE",
            "The profile belongs to a different participant.",
        ));
    }
    Ok(snapshot)
}

#[tauri::command]
pub(crate) async fn ssh_update_owner_profile(
    app: AppHandle,
    machine_id: Uuid,
    participant_id: Uuid,
    expected_revision: Uuid,
    profile: ParticipantProfile,
) -> Result<ProfileMutation, SshError> {
    let (read, channel) = profile_channel(&app, machine_id).await?;
    let owner = Owner::from_host(channel.hello());
    if owner.profile(participant_id).is_err() {
        return Err(SshError::new(
            "SSH_PROFILE_UNAVAILABLE",
            "The saved participant identity has changed.",
        ));
    }
    let unknown = || {
        SshError::new(
            "SSH_OUTCOME_UNKNOWN",
            "The profile update outcome is unknown. Read the current profile before trying again.",
        )
    };
    // An interrupted mutation is never automatically resent. The editor
    // keeps its draft and requires a host read before another save.
    match tokio::time::timeout(
        STATUS_TIMEOUT,
        channel.update_owner_profile(expected_revision, &profile),
    )
    .await
    {
        Ok(Ok(mutation)) => {
            let canonical = match &mutation {
                ProfileMutation::Saved { canonical } | ProfileMutation::Conflict { canonical } => {
                    canonical
                }
            };
            if owner.profile(canonical.participant_id).is_err()
                || app
                    .state::<RemoteRoutes>()
                    .validate_machine_read(&read, true, Some(&channel))
                    .is_err()
            {
                return Err(unknown());
            }
            Ok(mutation)
        }
        Ok(Err(error @ ChannelError::Operation(_))) => Err(profile_channel_error(error)),
        _ => Err(unknown()),
    }
}

#[tauri::command]
pub(crate) async fn ssh_machine_status(
    app: AppHandle,
    machine_id: Option<Uuid>,
) -> Result<MachineReport, SshError> {
    let Some(id) = machine_id else {
        return local_status(&app).await;
    };
    let routes = app.state::<RemoteRoutes>();
    let read = match routes.begin_machine_read(id) {
        Ok(read) => read,
        Err(phase) => return Ok(MachineReport::blank(phase)),
    };
    let record = saved(&app, id).await?;
    let client_device = device(&app).await?;
    if let Err(phase) = routes.validate_machine_read(&read, true, None) {
        return Ok(MachineReport::blank(phase));
    }
    let active = routes.machine_channel(id);
    let (service, joined) = tokio::join!(background_service_report(&record), async {
        if let Some(active) = active {
            Ok(active)
        } else {
            bridge::join(record.address.clone(), client_device, id)
                .await
                .map(Arc::new)
        }
    });
    if let Err(phase) = routes.validate_machine_read(
        &read,
        saved(&app, id).await?.address == record.address,
        joined.as_deref().ok(),
    ) {
        return Ok(MachineReport::blank(phase));
    }
    if let Err(error) = &service {
        if error.code == "SSH_MACHINE_CHANGED" {
            let mut report = MachineReport::blank(ConnectionPhase::MachineChanged);
            report.diagnostic = Some(error.message.clone());
            report.connected = routes.machine_has_routes(id);
            return Ok(report);
        }
    }
    let mut report = service
        .map(MachineReport::from_service)
        .unwrap_or_else(|_| MachineReport::blank(ConnectionPhase::Connecting));
    report.connected = routes.machine_has_routes(id);
    match joined {
        Ok(channel) => {
            if let Err(error) = report.observe(&channel).await {
                report.diagnostic = Some(error.message);
                report.lifecycle = None;
            }
        }
        Err(failure) => report.connection_failure(failure),
    }
    if let Err(phase) = routes.validate_machine_read(&read, true, None) {
        return Ok(MachineReport::blank(phase));
    }
    Ok(report)
}

async fn local_status(app: &AppHandle) -> Result<MachineReport, SshError> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    return Ok(prepared_local_status(&app.state::<RemoteRoutes>()).await);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = app;
        Ok(MachineReport::blank(ConnectionPhase::RuntimeStopped))
    }
}

/// Observations use the same authenticated local-control join-only path as
/// the other prepared routes. They neither retain Home nor launch a server.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) async fn prepared_local_status(routes: &RemoteRoutes) -> MachineReport {
    let mut report = MachineReport::blank(ConnectionPhase::RuntimeStopped);
    report.local_client = true;
    let connection = routes.join_local_channel().await;
    if let Ok(Some(channel)) = &connection
        && let Err(error) = report.observe(channel).await
    {
        report.phase = if error.code == "SSH_LIFECYCLE_UNAVAILABLE" {
            ConnectionPhase::MissingCapability
        } else {
            ConnectionPhase::Reconnecting
        };
        report.diagnostic = Some(error.message);
        report.lifecycle = None;
        return report;
    }
    let observation = async {
        let channel = connection?;
        let installation = routes.inspect_local_installation(channel.as_ref()).await?;
        Ok::<_, svode_protocol::RuntimeError>((channel, installation))
    }
    .await;
    match observation {
        Ok((channel, installation)) => {
            if let Some(channel) = channel {
                report.connected = routes
                    .has_local_connection(channel.hello().machine.id, channel.hello().instance_id)
                    .await;
            } else if let Some(HostInstallation::Installed { active, .. }) = &installation {
                report.version = Some(active.version.clone());
            }
            report.installation = installation;
        }
        Err(error) => {
            report = MachineReport::blank(error.clone().into());
            report.local_client = true;
            if matches!(
                error,
                svode_protocol::RuntimeError::IncompatibleRuntime { .. }
            ) {
                report.compatibility = Some(false);
            }
            if let svode_protocol::RuntimeError::Operation { code, evidence } = &error {
                report.installation = Some(HostInstallation::Unknown {
                    code: code.clone(),
                    reason: evidence["message"].as_str().unwrap_or_default().into(),
                });
            }
            report.diagnostic = Some(local_join_failure(error).message);
        }
    }
    report
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn local_join_failure(error: svode_protocol::RuntimeError) -> SshError {
    use svode_protocol::RuntimeError;
    match error {
        RuntimeError::Operation { code, evidence } => SshError::new(
            "SSH_RUNTIME_UNAVAILABLE",
            format!(
                "{code}: {}",
                evidence["message"].as_str().unwrap_or_default()
            ),
        ),
        RuntimeError::AddressDenied => SshError::new(
            "SSH_MACHINE_CHANGED",
            "The local runtime identity could not be verified.",
        ),
        RuntimeError::IncompatibleRuntime { update_host: true } => SshError::new(
            "SSH_HOST_TOO_OLD",
            "The local runtime version is incompatible. Update Svode on this computer.",
        ),
        RuntimeError::IncompatibleRuntime { update_host: false } => SshError::new(
            "SSH_CLIENT_TOO_OLD",
            "The local runtime version is incompatible. Update Svode Desktop.",
        ),
        _ => SshError::new(
            "SSH_RUNTIME_UNAVAILABLE",
            "The local runtime is unavailable.",
        ),
    }
}

fn runtime_stopped() -> SshError {
    SshError::new(
        "SSH_RUNTIME_STOPPED",
        "No separately served runtime is running on this computer.",
    )
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn stop_observed_instance(
    channel: &ChannelClient,
    instance_id: Uuid,
    confirmation: String,
) -> Result<StopOutcome, SshError> {
    if channel.hello().instance_id != instance_id {
        return Err(changed_runtime());
    }
    stop_runtime(channel, Some(confirmation)).await
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) async fn prepared_local_stop(
    routes: &RemoteRoutes,
    instance_id: Uuid,
    confirmation: String,
) -> Result<StopOutcome, SshError> {
    let channel = routes
        .join_local_channel()
        .await
        .map_err(local_join_failure)?
        .ok_or_else(runtime_stopped)?;
    let outcome = stop_observed_instance(&channel, instance_id, confirmation).await?;
    if matches!(outcome, StopOutcome::Stopping) {
        routes.detach_stopped_home(instance_id).await;
    }
    Ok(outcome)
}

// A confirmation belongs to the exact observed instance, not any process that
// later owns the control endpoint.
#[tauri::command]
pub(crate) async fn local_machine_stop(
    app: AppHandle,
    instance_id: Uuid,
    confirmation: String,
) -> Result<StopOutcome, SshError> {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    return prepared_local_stop(&app.state::<RemoteRoutes>(), instance_id, confirmation).await;
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (app, instance_id, confirmation);
        Err(runtime_stopped())
    }
}

#[tauri::command]
pub(crate) async fn ssh_machine_disconnect(
    app: AppHandle,
    machine_id: Uuid,
) -> Result<(), SshError> {
    saved(&app, machine_id).await?;
    app.state::<RemoteRoutes>()
        .suspend_machine(machine_id, ConnectionPhase::Disconnected);
    Ok(())
}

#[tauri::command]
pub(crate) async fn ssh_machine_forget(app: AppHandle, machine_id: Uuid) -> Result<(), SshError> {
    let _topology = crate::native_quit::topology_change(&app)
        .map_err(|error| SshError::new("WINDOW_QUIT_PENDING", error.to_string()))?;
    let handle = app.clone();
    let removed = tokio::task::spawn_blocking(move || {
        handle.state::<MachineCatalog>().remove_machine(machine_id)
    })
    .await
    .map_err(SshError::catalog)??;
    app.state::<RemoteRoutes>()
        .suspend_machine(machine_id, ConnectionPhase::MachineRemoved);
    // Remove saved-copy listings but leave open windows' snapshots/drafts
    // intact in an explicitly unavailable state. No host or project deletion.
    let project_ids = removed
        .iter()
        .map(crate::runtime::copy_address::project_key)
        .collect::<Vec<_>>();
    for id in &project_ids {
        crate::app_windows::release_saved_binding(&app, id);
    }
    app.state::<crate::runtime::RuntimeSignals>().publish(
        &svode_runtime::signals::Signal::Project(
            svode_runtime::signals::ProjectSignal::MachineUnbound { project_ids },
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_host_profile_api_is_unavailable_not_fallback() {
        let error = profile_channel_error(ChannelError::Operation(
            svode_protocol::RuntimeError::CapabilityUnavailable,
        ));
        assert_eq!(error.code, "SSH_PROFILE_UPDATE_HOST");
        assert!(error.message.contains("Update Svode on the host"));
    }

    #[test]
    fn service_control_is_bound_to_fixed_action_and_machine() {
        let machine = Uuid::new_v4();
        let command =
            service_command(machine, Some(RuntimeMode::Permanent), Some("instance/4")).unwrap();
        assert!(command.contains(r#"service --expected-machine "$1" enable --confirm "$2""#));
        assert!(command.ends_with(&format!("-- {machine} instance/4")));
        assert!(
            service_command(machine, Some(RuntimeMode::Permanent), Some("$(touch file)")).is_err()
        );
        assert!(service_command(machine, None, Some("instance/4")).is_err());
    }

    #[test]
    fn reports_cannot_substitute_another_machine_or_unmarked_stdout() {
        let machine = Uuid::new_v4();
        let report = json!({"machine":{"id":machine,"name":"Home"},"installation":{"state":"absent"},"enabled":false,"cleanupPending":false,"runtime":null,"runtimeBuild":null,"guarantees":null});
        let bytes = format!("ssh banner\nSVODE-MACHINE-SERVICE-1\n{report}");
        assert_eq!(
            parse_service_report(bytes.as_bytes(), machine)
                .unwrap()
                .machine
                .id,
            machine
        );
        assert!(parse_service_report(bytes.as_bytes(), Uuid::new_v4()).is_err());
        assert!(parse_service_report(report.to_string().as_bytes(), machine).is_err());
    }
}
