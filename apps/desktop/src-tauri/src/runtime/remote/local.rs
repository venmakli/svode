//! Client Only local runtime composition. No local host, registry or project
//! owner is created in the client.

mod catalogue;
mod device_agents;
pub(super) mod home;
mod settings;
pub(crate) use home::schedule_active_context_publication;
mod import;
mod provisioning;
pub(crate) mod sign_in;
pub(crate) mod windows;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use svode_install::host_inspection::HostInstallation;
use svode_protocol::routing::TargetAddress;
use svode_protocol::{Capability, ProjectAddress, RequestAddress, RuntimeError};
use svode_runtime::channel::{ChannelClient, ChannelError};
use svode_runtime::local::control::{ControlError, LocalControl};
use svode_runtime::project_open::LocalSelectionOutcome;
use svode_runtime::projects::SpaceInfo;

use super::{
    RemoteProject, RemoteRoutes, RemoteRoutesState, channel_error, external_channel_open_error,
};

pub(crate) enum LocalHostIntent<'a> {
    JoinOnly,
    RejoinAfterLoss(&'a ChannelClient),
    /// The actual installed source is selected by the ordinary install owner.
    ExplicitInstalledStart,
    /// The caller supplies the pinned executable of the isolated bundle.
    ExplicitStart(&'a Path),
}

/// A verified direct Interface channel retained from host admission through
/// the first host action or exact project opening. This is a client hold,
/// not a second machine, project registry or recovery lifecycle.
pub(crate) struct LocalHostRoute {
    control: Arc<LocalControl>,
    channel: ChannelClient,
}

pub(super) enum OpeningIntent {
    #[cfg(test)]
    Path(PathBuf),
    Registered {
        address: ProjectAddress,
        record_open: bool,
        recheck: Option<DegradedRecheck>,
    },
}

/// The window lifecycle represents an unreadable-config alert and recheck
/// explicitly, without a normal route.
#[cfg(test)]
pub(crate) enum RegisteredLocalOpening {
    Opened {
        route: Arc<RemoteProject>,
        project: Box<SpaceInfo>,
    },
    ConfigUnreadable {
        project: Box<SpaceInfo>,
    },
}

/// The selected registration and the host-reported configuration failure.
#[derive(Clone)]
pub(super) struct DegradedSelection {
    pub(super) address: ProjectAddress,
    pub(super) project: SpaceInfo,
    pub(super) generation: uuid::Uuid,
    pub(super) instance: uuid::Uuid,
    pub(super) canonical: PathBuf,
    pub(super) repair: Option<Arc<super::config_repair::RepairOpening>>,
}

/// The exact admission captured before a recheck. A late reply must not
/// preserve or replace a newer selection of the same registration.
#[derive(Clone)]
pub(super) struct DegradedRecheck {
    pub(super) address: ProjectAddress,
    pub(super) path: PathBuf,
    generation: uuid::Uuid,
    instance: uuid::Uuid,
    canonical: PathBuf,
}

impl DegradedRecheck {
    fn matches(&self, selection: &DegradedSelection) -> bool {
        self.address == selection.address
            && self.path == Path::new(&selection.project.path)
            && self.generation == selection.generation
            && self.instance == selection.instance
            && self.canonical == selection.canonical
    }
}

impl DegradedSelection {
    pub(super) fn recheck(&self) -> DegradedRecheck {
        DegradedRecheck {
            address: self.address.clone(),
            path: PathBuf::from(&self.project.path),
            generation: self.generation,
            instance: self.instance,
            canonical: self.canonical.clone(),
        }
    }

    pub(super) fn data_error(
        &self,
        target: &TargetAddress,
        capability: Capability,
    ) -> Option<RuntimeError> {
        use svode_core::space_config::SpaceConfigError;
        if !svode_client::repair::exposes_root_error(capability, target, |path| {
            Path::new(path) == Path::new(&self.project.path)
        }) {
            return None;
        }
        self.project.config_unreadable.clone().map(|reason| {
            svode_runtime::error::AppError::from(SpaceConfigError::Unreadable(reason)).into()
        })
    }
}

pub(super) enum LocalOpening {
    Opened {
        route: Arc<RemoteProject>,
        snapshot: Option<Box<SpaceInfo>>,
    },
    ConfigUnreadable {
        address: ProjectAddress,
        project: Box<SpaceInfo>,
        instance: uuid::Uuid,
        canonical: PathBuf,
    },
}

impl RemoteRoutes {
    #[cfg(test)]
    pub(crate) fn client_only(config: PathBuf) -> Self {
        Self::client_only_control(LocalControl::new(config, env!("CARGO_PKG_VERSION")), None)
    }

    pub(crate) fn client_only_installed(config: PathBuf) -> Self {
        Self::client_only_control(
            LocalControl::installed(config, env!("CARGO_PKG_VERSION")),
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn client_only_with_executable(config: PathBuf, executable: PathBuf) -> Self {
        Self::client_only_control(
            LocalControl::new(config, env!("CARGO_PKG_VERSION")),
            Some(executable),
        )
    }

    fn client_only_control(control: LocalControl, local_executable: Option<PathBuf>) -> Self {
        Self(Arc::new(RemoteRoutesState {
            linked: Default::default(),
            session_content: Default::default(),
            windows: Default::default(),
            copies: Mutex::new(HashMap::new()),
            copy_attempts: Default::default(),
            suspended_machines: Default::default(),
            local_control: Arc::new(control),
            local_home: tokio::sync::Mutex::new(None),
            local_home_startup: Mutex::new(None),
            local_start_failure: Mutex::new(None),
            sign_in_views: Mutex::new(HashMap::new()),
            local_degraded: Mutex::new(HashMap::new()),
            local_executable,
            local_view_writes: tokio::sync::Mutex::new(()),
            client_exiting: std::sync::atomic::AtomicBool::new(false),
        }))
    }

    pub(crate) fn local_start_intent(&self) -> Result<LocalHostIntent<'_>, RuntimeError> {
        if self
            .client_exiting
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        if self.local_control.requires_installed_source() {
            return Ok(LocalHostIntent::ExplicitInstalledStart);
        }
        self.local_executable
            .as_deref()
            .map(LocalHostIntent::ExplicitStart)
            .ok_or(RuntimeError::RuntimeUnavailable)
    }

    pub(crate) async fn join_local_channel(&self) -> Result<Option<ChannelClient>, RuntimeError> {
        if self
            .client_exiting
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        self.local_control.join_only().await.map_err(control_error)
    }

    /// Read the installation of a checked local route without starting it or
    /// recovering an update. A live observation must still name the same owner.
    pub(crate) async fn inspect_local_installation(
        &self,
        channel: Option<&ChannelClient>,
    ) -> Result<Option<HostInstallation>, RuntimeError> {
        if !self.local_control.requires_installed_source() {
            return Ok(None);
        }
        let installation = tokio::task::spawn_blocking(|| {
            let home = svode_install::effective_home()?;
            svode_install::Layout::at(home.join(".svode")).inspect_installation()
        })
        .await
        .map_err(|_| RuntimeError::RuntimeUnavailable)?
        .map_err(|error| control_error(error.into()))?;
        if let Some(channel) = channel {
            self.local_control
                .verify(channel)
                .await
                .map_err(control_error)?;
        }
        Ok(Some(installation))
    }

    /// A short observation join is not a retained Desktop connection. Report
    /// connected only for a live route to the exact observed instance.
    pub(crate) async fn has_local_connection(
        &self,
        machine: uuid::Uuid,
        instance: uuid::Uuid,
    ) -> bool {
        let matches = |channel: &ChannelClient| {
            !channel.is_closed()
                && channel.hello().machine.id == machine
                && channel.hello().instance_id == instance
        };
        if self
            .retained_local_home()
            .await
            .is_some_and(|host| matches(&host.channel))
        {
            return true;
        }
        for route in self.machine_routes() {
            if route.is_prepared_local() && route.address.machine_id == machine {
                let state = route.state.lock().await;
                if route.live().is_ok()
                    && state
                        .client
                        .as_ref()
                        .is_some_and(|channel| matches(channel))
                {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) async fn local_host(
        &self,
        intent: LocalHostIntent<'_>,
    ) -> Result<LocalHostRoute, RuntimeError> {
        if self
            .client_exiting
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        let control = self.local_control.clone();
        let channel = match intent {
            LocalHostIntent::JoinOnly => control
                .join_only()
                .await
                .map_err(control_error)?
                .ok_or(RuntimeError::RuntimeUnavailable)?,
            LocalHostIntent::RejoinAfterLoss(previous) => control
                .rejoin_after_loss(previous)
                .await
                .map_err(control_error)?
                .ok_or(RuntimeError::RuntimeUnavailable)?,
            LocalHostIntent::ExplicitInstalledStart => control
                .start_or_join_installed()
                .await
                .map_err(control_error)?,
            LocalHostIntent::ExplicitStart(executable) => control
                .start_or_join(executable)
                .await
                .map_err(control_error)?,
        };
        Ok(LocalHostRoute { control, channel })
    }

    /// Open the exact selected local folder using the retained host channel,
    /// then bind a normal project route. No window binding is published before
    /// capability, address and Space hydration have succeeded.
    #[cfg(test)]
    pub(crate) async fn open_local_project(
        &self,
        window: &str,
        host: LocalHostRoute,
        path: PathBuf,
    ) -> Result<Arc<RemoteProject>, RuntimeError> {
        match self
            .open_selected_local_project(window, host, OpeningIntent::Path(path))
            .await?
        {
            LocalOpening::Opened { route, .. } => Ok(route),
            LocalOpening::ConfigUnreadable { .. } => Err(RuntimeError::AddressDenied),
        }
    }

    /// Open a registered ID (not a rediscovered folder), then hydrate the
    /// existing exact local route. Home activation does not record an open.
    #[cfg(test)]
    pub(crate) async fn open_local_registered_project(
        &self,
        window: &str,
        host: LocalHostRoute,
        address: ProjectAddress,
        record_open: bool,
    ) -> Result<RegisteredLocalOpening, RuntimeError> {
        match self
            .open_selected_local_project(
                window,
                host,
                OpeningIntent::Registered {
                    address,
                    record_open,
                    recheck: None,
                },
            )
            .await?
        {
            LocalOpening::Opened { route, snapshot } => Ok(RegisteredLocalOpening::Opened {
                route,
                project: snapshot.expect("registered opening returns its exact source snapshot"),
            }),
            LocalOpening::ConfigUnreadable { project, .. } => {
                Ok(RegisteredLocalOpening::ConfigUnreadable { project })
            }
        }
    }

    /// Recheck the exact selected degraded registration, not a new path
    /// found under the same ID. A recheck never records another open.
    #[cfg(test)]
    pub(crate) async fn recheck_local_registered_project(
        &self,
        window: &str,
        host: LocalHostRoute,
    ) -> Result<RegisteredLocalOpening, RuntimeError> {
        let selection = self
            .local_degraded
            .lock()
            .unwrap()
            .get(window)
            .cloned()
            .ok_or(RuntimeError::AddressDenied)?;
        match self
            .open_selected_local_project(
                window,
                host,
                OpeningIntent::Registered {
                    address: selection.address.clone(),
                    record_open: false,
                    recheck: Some(selection.recheck()),
                },
            )
            .await?
        {
            LocalOpening::Opened { route, snapshot } => Ok(RegisteredLocalOpening::Opened {
                route,
                project: snapshot.expect("registered recheck returns its exact source snapshot"),
            }),
            LocalOpening::ConfigUnreadable { project, .. } => {
                Ok(RegisteredLocalOpening::ConfigUnreadable { project })
            }
        }
    }

    #[cfg(test)]
    async fn open_selected_local_project(
        &self,
        window: &str,
        host: LocalHostRoute,
        intent: OpeningIntent,
    ) -> Result<LocalOpening, RuntimeError> {
        let attempt = self.begin_copy_opening(window);
        let recheck = match &intent {
            OpeningIntent::Registered { recheck, .. } => recheck.clone(),
            OpeningIntent::Path(_) => None,
        };
        let opened = self
            .prepare_local_opening(window, host, intent, self.window(window))
            .await;
        self.finish_copy_opening(window, attempt, || {
            let outcome = opened?;
            self.publish_local_opening(window, &outcome, recheck.as_ref(), || {})?;
            Ok(outcome)
        })
    }

    /// Publish the local selection under the opening-attempt fence. Only
    /// an exact unchanged degraded recheck is a passive refresh: its existing
    /// one-file repair admission and the renderer's content sources remain
    /// current. All genuine source changes retire the old consumers first.
    pub(super) fn publish_local_opening(
        &self,
        window: &str,
        outcome: &LocalOpening,
        recheck: Option<&DegradedRecheck>,
        before_replace: impl FnOnce(),
    ) -> Result<bool, RuntimeError> {
        if let Some(recheck) = recheck {
            let windows = self.windows.lock().unwrap();
            let mut degraded = self.local_degraded.lock().unwrap();
            let current = degraded
                .get_mut(window)
                .filter(|source| windows.get(window).is_none() && recheck.matches(source))
                .ok_or(RuntimeError::AddressDenied)?;
            if let LocalOpening::ConfigUnreadable {
                address,
                project,
                instance,
                canonical,
            } = outcome
                && *address == current.address
                && project.id == current.project.id
                && project.path == current.project.path
                && project.config_unreadable == current.project.config_unreadable
                && *instance == current.instance
                && *canonical == current.canonical
            {
                current.project = project.as_ref().clone();
                return Ok(true);
            }
        }
        match outcome {
            LocalOpening::Opened { route, .. } => {
                if self.current(window, route) {
                    self.local_degraded.lock().unwrap().remove(window);
                    return Ok(true);
                }
                before_replace();
                self.bind(window, route.clone());
            }
            LocalOpening::ConfigUnreadable {
                address,
                project,
                instance,
                canonical,
            } => {
                before_replace();
                let mut windows = self.windows.lock().unwrap();
                if let Some(previous) = windows.detach(window) {
                    previous.close();
                }
                self.local_degraded.lock().unwrap().insert(
                    window.into(),
                    DegradedSelection {
                        address: address.clone(),
                        project: project.as_ref().clone(),
                        generation: uuid::Uuid::new_v4(),
                        instance: *instance,
                        canonical: canonical.clone(),
                        repair: None,
                    },
                );
            }
        }
        Ok(false)
    }

    pub(super) async fn prepare_local_opening(
        &self,
        window: &str,
        host: LocalHostRoute,
        intent: OpeningIntent,
        reuse: Option<Arc<RemoteProject>>,
    ) -> Result<LocalOpening, RuntimeError> {
        if !Arc::ptr_eq(&self.local_control, &host.control) {
            return Err(RuntimeError::AddressDenied);
        }
        svode_client::management::admit_host(
            host.channel.hello(),
            svode_protocol::routing::names::LOCAL_SELECT_OPERATION,
        )?;
        async {
            // Preserve the opening generation across the registered snapshot
            // read, not only after its reply arrives.
            let (path, selection) =
                match intent {
                    #[cfg(test)]
                    OpeningIntent::Path(path) => (path, None),
                    OpeningIntent::Registered {
                        address,
                        record_open,
                        recheck,
                    } => {
                        // The recheck may have been queued just as a window
                        // completed a different opening. Capture the same
                        // degraded selection under the new opening attempt,
                        // before the first host request.
                        if let Some(expected) = &recheck
                            && (expected.address != address
                                || !self.local_degraded.lock().unwrap().get(window)
                                    .is_some_and(|source| expected.matches(source)))
                        {
                            return Err(RuntimeError::AddressDenied);
                        }
                        if recheck.as_ref().is_some_and(|expected| expected.instance != host.native_instance()) {
                            return Err(RuntimeError::RuntimeRestarted);
                        }
                        let snapshot = host.registered_snapshot(&address).await?;
                        if snapshot.status != svode_core::index::resolver::SpaceStatus::Ready {
                            return Err(RuntimeError::AddressDenied);
                        }
                        let path = PathBuf::from(&snapshot.path);
                        if recheck.as_ref().is_some_and(|expected| expected.path != path) {
                            return Err(RuntimeError::AddressDenied);
                        }
                        (path, Some((address, record_open, recheck)))
                    }
                };
            if !path.is_absolute() {
                return Err(RuntimeError::AddressDenied);
            }
            // Native folder intent: resolve the local selected path for client
            // presentation/alias translation only. Server admission still owns
            // the registered address and project lease.
            let selected = path.clone();
            let canonical = tokio::task::spawn_blocking(move || selected.canonicalize().ok())
                .await
                .map_err(|_| RuntimeError::RuntimeUnavailable)?;
            // When native path normalization fails, still let the server report
            // its own missing/invalid-folder error instead of synthesizing one.
            let request_path = canonical.as_ref().unwrap_or(&path);
            let mut snapshot = None;
            let address = if let Some((address, record_open, recheck)) = selection {
                if recheck.as_ref().is_some_and(|expected| canonical.as_ref() != Some(&expected.canonical)) {
                    return Err(RuntimeError::AddressDenied);
                }
                match host.select_registered(&address, &path, record_open).await? {
                    LocalSelectionOutcome::Opened { address: opened } => {
                        // Preparation can import existing submodules and
                        // explicit open stamps the registry. Deliver the
                        // post-open projection, still fenced to the chosen path.
                        let current = host.registered_snapshot(&opened).await?;
                        if current.status != svode_core::index::resolver::SpaceStatus::Ready
                            || current.config_unreadable.is_some()
                            || Path::new(&current.path) != path
                        {
                            return Err(RuntimeError::AddressDenied);
                        }
                        snapshot = Some(Box::new(current));
                        opened
                    }
                    LocalSelectionOutcome::ConfigUnreadable {
                        address: _,
                        project,
                        canonical_path,
                    } if Path::new(&project.path) == path
                        && project.config_unreadable.is_some()
                        && canonical.as_ref().is_some_and(|path| path == &canonical_path) =>
                    {
                        return Ok(LocalOpening::ConfigUnreadable { address, project, instance: host.channel.hello().instance_id, canonical: canonical_path });
                    }
                    _ => return Err(RuntimeError::AddressDenied),
                }
            } else {
                host.open_project_path(request_path).await?
            };
            let canonical = match canonical {
                Some(canonical) => canonical,
                None => {
                    let selected = path.clone();
                    tokio::task::spawn_blocking(move || selected.canonicalize())
                        .await
                        .map_err(|_| RuntimeError::RuntimeUnavailable)?
                        .map_err(|_| RuntimeError::AddressDenied)?
                }
            };
            if let Some(route) = reuse.filter(|route| route.is_prepared_local()
                && route.address == address && route.root == path
                && matches!(&route.placement, super::ProjectPlacement::Local { canonical: admitted, .. } if admitted == &canonical)) {
                // Explicit registration/stamping already succeeded on a
                // verified host channel. Retain the same route's connection
                // generation and interests, not a new source for the same ID.
                route.restore_selected_local_channel(host.channel).await?;
                return Ok(LocalOpening::Opened { route, snapshot });
            }
            let LocalHostRoute { control, channel } = host;
            let route = Arc::new(RemoteProject::local(path, canonical, address, control));
            {
                let mut state = route.state.lock().await;
                route.install_channel(&mut state, channel).await?;
            }
            Ok::<_, RuntimeError>(LocalOpening::Opened { route, snapshot })
        }
        .await
    }
}

impl LocalHostRoute {
    pub(super) async fn config_repair(
        &self,
        address: &ProjectAddress,
        path: &str,
        canonical: &Path,
        action: svode_runtime::git::config_repair::ConfigRepairAction,
    ) -> Result<Value, RuntimeError> {
        let intent = super::config_repair::intent(&action);
        let operation = intent.operation();
        self.channel
            .call(
                RequestAddress::Host,
                operation,
                serde_json::Map::from_iter([
                    ("address".into(), serde_json::json!(address)),
                    ("expectedPath".into(), serde_json::json!(path)),
                    ("expectedCanonical".into(), serde_json::json!(canonical)),
                    ("action".into(), serde_json::json!(action)),
                ]),
            )
            .await
            .map_err(|error| match error {
                ChannelError::Closed | ChannelError::UnexpectedReply
                    if intent == svode_client::repair::Action::Resolve =>
                {
                    intent.retired()
                }
                error => channel_error(error),
            })
    }

    pub(super) async fn native_project_path(
        &self,
        id: &str,
        expected_path: &str,
    ) -> Result<svode_runtime::content_source::native::NativePathProof, RuntimeError> {
        let address = self.address(id.into());
        let value = self
            .channel
            .call(
                RequestAddress::Host,
                svode_protocol::routing::names::LOCAL_NATIVE_PROJECT_PATH,
                serde_json::Map::from_iter([
                    ("address".into(), serde_json::json!(address)),
                    ("expectedPath".into(), serde_json::json!(expected_path)),
                ]),
            )
            .await
            .map_err(channel_error)?;
        super::decode(value)
    }

    pub(super) fn native_instance(&self) -> uuid::Uuid {
        self.channel.hello().instance_id
    }

    pub(super) fn native_source_current(&self) -> bool {
        !self.channel.is_closed()
    }

    #[cfg(test)]
    pub(super) fn disconnect_for_test(&self) {
        self.channel.disconnect();
    }

    /// Own-installation actions are independent of the selected project.
    pub(crate) async fn call(&self, operation: &str, params: Value) -> Result<Value, RuntimeError> {
        let (route, address) = svode_runtime::route_target(operation, &params)?;
        let declaration =
            svode_client::host::direct(route, matches!(address, TargetAddress::Host))?;
        if !self
            .channel
            .hello()
            .capabilities
            .contains(&declaration.capability)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let params = svode_client::host::installation_params(declaration, params)?;
        let key =
            svode_client::outcomes::key_for(declaration, &params, || self.channel.operation_key())?;
        let reply = match key {
            Some(key) => {
                self.channel
                    .call_keyed(RequestAddress::Host, operation, params, key)
                    .await
            }
            None => {
                self.channel
                    .call(RequestAddress::Host, operation, params)
                    .await
            }
        };
        let mut value = reply.map_err(|error| match error {
            ChannelError::Closed | ChannelError::UnexpectedReply => {
                svode_client::outcomes::lost_host(key, declaration.kind)
            }
            error => channel_error(error),
        })?;
        if declaration.capability == Capability::Mcp {
            self.control.present_mcp_status(&mut value);
        }
        Ok(value)
    }
}

pub(super) fn control_error(error: ControlError) -> RuntimeError {
    use svode_runtime::local::control::startup::Cause;
    match error {
        ControlError::Startup(failure) => RuntimeError::Operation {
            code: match failure.cause {
                Cause::Timeout => "LOCAL_STARTUP_TIMEOUT",
                Cause::ProcessExited => "LOCAL_STARTUP_EXITED",
                Cause::Disconnected => "LOCAL_STARTUP_DISCONNECTED",
                Cause::LaunchFailed => "LOCAL_STARTUP_LAUNCH_FAILED",
                Cause::ManagerFailed => "LOCAL_STARTUP_MANAGER_FAILED",
                Cause::BridgeRefused => "LOCAL_STARTUP_REFUSED",
                Cause::OwnerUnverified => "LOCAL_STARTUP_OWNER_UNVERIFIED",
                Cause::Installation => "LOCAL_STARTUP_INSTALLATION",
                Cause::SourceUnverified => "INSTALL_SOURCE_UNVERIFIED",
                Cause::Downgrade => "INSTALL_DOWNGRADE",
                Cause::Legacy => "LEGACY_MIGRATION_REQUIRED",
                Cause::FirstOpen => "FIRST_OPEN_INCOMPLETE",
                Cause::Updating => "UPDATING_RESTARTING",
                Cause::UpdateHost => "LOCAL_STARTUP_UPDATE_HOST",
                Cause::UpdateClient => "LOCAL_STARTUP_UPDATE_CLIENT",
            }
            .into(),
            evidence: json!({
                "message": failure.to_string(),
                "stage": failure.stage,
                "elapsedMs": failure.elapsed_ms,
                "exitCode": failure.exit_code,
            }),
        },
        ControlError::Channel(error) => external_channel_open_error(error),
        ControlError::UnknownOwner | ControlError::MachineChanged | ControlError::Identity(_) => {
            RuntimeError::AddressDenied
        }
        ControlError::Transport(svode_runtime::local::LocalError::WrongPeer) => {
            RuntimeError::AddressDenied
        }
        ControlError::OwnerUnavailable
        | ControlError::Stopping
        | ControlError::Timeout(_)
        | ControlError::LegacyMigrationRequired
        | ControlError::FirstOpenIncomplete
        | ControlError::UpdateWaitingForWork
        | ControlError::UpdateRestarting
        | ControlError::DowngradeRefused
        | ControlError::SourceUnverified
        | ControlError::StartupPreparationFailed(_)
        | ControlError::Bootstrap(_)
        | ControlError::InvalidBootstrap => RuntimeError::Operation {
            code: match &error {
                ControlError::OwnerUnavailable => "LOCAL_OWNER_UNAVAILABLE",
                ControlError::Stopping => "LOCAL_STOPPING",
                ControlError::Timeout(_) => "LOCAL_CONNECTION_TIMEOUT",
                ControlError::LegacyMigrationRequired => "LEGACY_MIGRATION_REQUIRED",
                ControlError::FirstOpenIncomplete => "FIRST_OPEN_INCOMPLETE",
                ControlError::UpdateWaitingForWork => "UPDATE_WAITING_INCOMPATIBLE",
                ControlError::UpdateRestarting => "UPDATING_RESTARTING",
                ControlError::DowngradeRefused => "INSTALL_DOWNGRADE",
                ControlError::SourceUnverified => "INSTALL_SOURCE_UNVERIFIED",
                _ => "RECOVERY_FAILED",
            }
            .into(),
            evidence: json!({ "message": error.to_string() }),
        },
        ControlError::InstalledSource(error) => RuntimeError::Operation {
            code: "INSTALL_SOURCE_UNVERIFIED".into(),
            evidence: json!({ "message": error.to_string() }),
        },
        ControlError::Installation(error) => RuntimeError::Operation {
            code: error.code.into(),
            evidence: json!({ "message": error.message }),
        },
        error => {
            tracing::debug!(%error, "local runtime unavailable");
            RuntimeError::RuntimeUnavailable
        }
    }
}

#[cfg(test)]
mod local_startup_tests {
    use super::*;

    #[tokio::test]
    async fn local_startup_reason_survives_renderer_bootstrap() {
        let routes = RemoteRoutes::client_only(PathBuf::from("/unused-test-routes"));
        let launch = routes.begin_local_home_startup().unwrap();
        routes
            .finish_local_home_startup(
                launch,
                Err(control_error(ControlError::StartupPreparationFailed(
                    "unsettled run".into(),
                ))),
            )
            .await;
        routes.await_local_home_startup().await;
        let failure = routes.local_start_failure.lock().unwrap().clone().unwrap();
        assert!(matches!(failure, RuntimeError::Operation { code, evidence }
            if code == "RECOVERY_FAILED" && evidence["message"].as_str().unwrap().contains("unsettled run")));
    }

    #[tokio::test]
    async fn cold_start_evidence_survives_renderer_bootstrap() {
        use svode_runtime::local::control::startup::{Cause, Failure, Stage};
        for (cause, expected) in [
            (Cause::Timeout, "LOCAL_STARTUP_TIMEOUT"),
            (Cause::ProcessExited, "LOCAL_STARTUP_EXITED"),
            (Cause::Disconnected, "LOCAL_STARTUP_DISCONNECTED"),
            (Cause::ManagerFailed, "LOCAL_STARTUP_MANAGER_FAILED"),
            (Cause::OwnerUnverified, "LOCAL_STARTUP_OWNER_UNVERIFIED"),
            (Cause::SourceUnverified, "INSTALL_SOURCE_UNVERIFIED"),
            (Cause::UpdateHost, "LOCAL_STARTUP_UPDATE_HOST"),
            (Cause::Updating, "UPDATING_RESTARTING"),
        ] {
            let routes = RemoteRoutes::client_only(PathBuf::from("/unused-test-routes"));
            let launch = routes.begin_local_home_startup().unwrap();
            let failure = Failure {
                cause,
                stage: Stage::Channel,
                elapsed_ms: 227,
                exit_code: Some(7),
            };
            routes
                .finish_local_home_startup(launch, Err(control_error(failure.into())))
                .await;
            routes.await_local_home_startup().await;
            let failure = routes.local_start_failure.lock().unwrap().clone().unwrap();
            assert!(matches!(failure, RuntimeError::Operation { code, evidence }
                if code == expected && evidence["stage"] == "channel"
                    && evidence["elapsedMs"] == 227 && evidence["exitCode"] == 7));
        }
    }

    #[test]
    fn idle_update_failures_keep_the_installers_diagnostic_for_retry() {
        for expected in [
            "INSTALL_BUSY",
            "INSTALL_UPDATE_CHANGED",
            "INSTALL_UPDATE_FAILED",
            "INSTALL_RUNTIME_START_FAILED",
            "INSTALL_IO_ERROR",
        ] {
            let error = svode_install::InstallError::new(expected, "installation detail");
            assert!(matches!(
                control_error(ControlError::Installation(error)),
                RuntimeError::Operation { code, evidence }
                    if code == expected && evidence["message"] == "installation detail"
            ));
        }
    }

    #[test]
    fn local_startup_control_errors_keep_distinct_causes() {
        for (error, expected) in [
            (ControlError::OwnerUnavailable, "LOCAL_OWNER_UNAVAILABLE"),
            (ControlError::Stopping, "LOCAL_STOPPING"),
            (
                ControlError::LegacyMigrationRequired,
                "LEGACY_MIGRATION_REQUIRED",
            ),
            (ControlError::FirstOpenIncomplete, "FIRST_OPEN_INCOMPLETE"),
            (
                ControlError::UpdateWaitingForWork,
                "UPDATE_WAITING_INCOMPATIBLE",
            ),
            (ControlError::UpdateRestarting, "UPDATING_RESTARTING"),
            (ControlError::DowngradeRefused, "INSTALL_DOWNGRADE"),
            (ControlError::SourceUnverified, "INSTALL_SOURCE_UNVERIFIED"),
        ] {
            assert!(
                matches!(control_error(error), RuntimeError::Operation { code, .. } if code == expected)
            );
        }
    }
}
