//! Client-only control of the private Interface endpoint. Explicit bootstrap
//! delegates to the server binary's existing startup/manager command; calls
//! after admission use the direct private R2 socket, not a second transport.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, json};
use svode_core::process::native_sources::{NativeExecutableSource, NativeProcessObservation};
use svode_core::runtime::device;
use svode_core::runtime::identity::{IdentityError, RuntimeIdentity};
#[cfg(unix)]
use tokio::io::{BufReader, join};
#[cfg(unix)]
use tokio::net::UnixStream as ClientStream;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as ClientStream;
use tokio::process::Command;
use tokio::time::timeout;
use tokio::time::{Instant, sleep};

use crate::channel::{ChannelClient, ChannelError};
use crate::lifecycle::{LifecycleStatus, StopOutcome};
pub mod startup;
use startup::{Cause, Stage};
use svode_protocol::{
    ClientClass, ClientHello, Projection, RequestAddress, SUPPORTED_GENERATIONS,
    routing::names::{STATUS_OPERATION, STOP_OPERATION},
};

use super::{LocalError, connect, owner::verify_server_instance, server_lease_held};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
// Unix waits for the launcher and manager. An installed Windows child may
// already have bound its pipe while it recovers the saved project inventory.
pub const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(40);
#[cfg(unix)]
pub const DESKTOP_BOOTSTRAP_ENV: &str = "SVODE_DESKTOP_BOOTSTRAP";
// Fixtures and concurrent owners retain the short pipe discovery window.
#[cfg(any(windows, test))]
const WINDOWS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error(transparent)]
    Startup(#[from] startup::Failure),
    #[error(transparent)]
    Transport(#[from] LocalError),
    #[error(transparent)]
    Channel(#[from] ChannelError),
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[error(transparent)]
    InstalledSource(#[from] crate::installed_source::InstalledSourceError),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[error(transparent)]
    Installation(#[from] svode_install::InstallError),
    #[error("The previous Desktop installation requires offline migration")]
    LegacyMigrationRequired,
    #[error("The first protected opening did not complete")]
    FirstOpenIncomplete,
    #[error("The installed update is waiting for running work")]
    UpdateWaitingForWork,
    #[error("The installed runtime is restarting")]
    UpdateRestarting,
    #[error("Starting this version would downgrade the local runtime")]
    DowngradeRefused,
    #[error("The installed runtime source could not be verified")]
    SourceUnverified,
    #[error("Startup preparation failed: {0}")]
    StartupPreparationFailed(String),
    #[error("The runtime has an owner but no verified ready channel")]
    OwnerUnavailable,
    #[error("The local runtime did not authenticate the expected installation and instance")]
    UnknownOwner,
    #[error("The authenticated local runtime belongs to a different machine")]
    MachineChanged,
    #[error("The local runtime is stopping")]
    Stopping,
    #[error(transparent)]
    Timeout(#[from] tokio::time::error::Elapsed),
    #[error(transparent)]
    Decode(#[from] serde_json::Error),
    #[error("The server bootstrap did not provide a ready channel: {0}")]
    Bootstrap(io::Error),
    #[error(
        "Explicit startup requires a pinned server executable and this process's local installation"
    )]
    InvalidBootstrap,
}

/// The legacy server startup/bridge and direct clients use the same test for
/// a missing socket. A missing endpoint alone is not proof of a free owner.
pub async fn connect_existing(config: &Path) -> Result<Option<ClientStream>, LocalError> {
    match connect(config).await {
        Ok(io) => Ok(Some(io)),
        Err(LocalError::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::NotConnected
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Prove that this Agent channel names the instance holding the current
/// server election, independently of the successful same-account handshake.
pub(crate) async fn verify_agent_owner(
    config: &Path,
    client: &ChannelClient,
) -> Result<(), ControlError> {
    if verify_server_instance(config, client.hello().instance_id).await? {
        Ok(())
    } else {
        Err(ControlError::UnknownOwner)
    }
}

pub async fn status(client: &ChannelClient) -> Result<LifecycleStatus, ControlError> {
    let value = timeout(
        CONNECT_TIMEOUT,
        client.call(RequestAddress::Host, STATUS_OPERATION, Map::new()),
    )
    .await??;
    let report: LifecycleStatus = serde_json::from_value(value)?;
    if report.instance_id != client.hello().instance_id {
        return Err(ControlError::UnknownOwner);
    }
    Ok(report)
}

pub async fn request_stop(
    client: &ChannelClient,
    confirmation: Option<String>,
) -> Result<StopOutcome, ControlError> {
    let reply = timeout(
        CONNECT_TIMEOUT,
        client.call(
            RequestAddress::Host,
            STOP_OPERATION,
            Map::from_iter([("confirmation".into(), json!(confirmation))]),
        ),
    )
    .await??;
    Ok(serde_json::from_value(reply)?)
}

/// A client does not own or initialize a RuntimeHost. A returned channel
/// retains the server's client interest until the consumer detaches.
pub struct LocalControl {
    pub(super) config: PathBuf,
    #[cfg(all(test, unix))]
    pub(super) fixture_layout: Option<svode_install::Layout>,
    build: String,
    // The restart notice belongs to this Desktop launch. It must not be
    // overwritten by another window or broadcast to other server clients.
    updated_from: std::sync::OnceLock<String>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    installed: bool,
}

/// Kept only on the exact channel that passed both native checks, the R2
/// handshake and the live instance verification. Never sent over the wire.
pub(crate) struct InstalledPeer {
    process: NativeProcessObservation,
    source: NativeExecutableSource,
}

#[derive(Clone, Copy)]
enum Join<'a> {
    Existing,
    Recovery(&'a ChannelClient),
    #[cfg(any(windows, test))]
    Spawned {
        pid: u32,
        started_at: Instant,
        stage: &'a std::sync::Mutex<Stage>,
    },
}

#[cfg(any(windows, test))]
impl Join<'_> {
    fn startup_deadline(self, peer_pid: u32) -> Option<Instant> {
        match self {
            Self::Spawned {
                pid, started_at, ..
            } if pid == peer_pid => Some(started_at + BOOTSTRAP_TIMEOUT),
            _ => None,
        }
    }
}

// The Windows pipe can be listening while registration still holds the
// installation lock. Keep that pipe and its native observation through the
// wait. The PID only permits waiting, never admission.
// Each attempt returns an independent future so a spawned join never has
// to prove Send for a future borrowing the callback across arbitrary lifetimes.
#[cfg(any(windows, test))]
async fn check_initial_image<T, F>(
    intent: Join<'_>,
    peer_pid: u32,
    mut check: impl FnMut() -> F + Send,
) -> Result<T, ControlError>
where
    F: Future<Output = Result<T, ControlError>> + Send,
{
    let Some(deadline) = intent.startup_deadline(peer_pid) else {
        return check().await;
    };
    loop {
        match check().await {
            Err(ControlError::Installation(error))
                if error.code == "INSTALL_UPDATE_IN_PROGRESS" =>
            {
                let retry = Instant::now() + Duration::from_millis(30);
                tokio::time::sleep_until(retry.min(deadline)).await;
                if Instant::now() >= deadline {
                    return Err(error.into());
                }
            }
            result => return result,
        }
    }
}

#[cfg(any(windows, test))]
async fn connect_interface(
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    hello: ClientHello,
    intent: Join<'_>,
    installed_pid: Option<u32>,
) -> Result<ChannelClient, ControlError> {
    // The elected child binds its pipe before startup recovery, but cannot
    // answer Hello until recovery finishes. Keep this one checked pipe and
    // spend only the remaining launch budget. Never retry a handshake.
    let deadline = installed_pid
        .and_then(|pid| intent.startup_deadline(pid))
        .unwrap_or_else(|| Instant::now() + CONNECT_TIMEOUT);
    if Instant::now() >= deadline {
        return Err(ControlError::OwnerUnavailable);
    }
    Ok(tokio::time::timeout_at(deadline, ChannelClient::connect(io, hello)).await??)
}

impl LocalControl {
    pub fn new(config: impl Into<PathBuf>, build: impl Into<String>) -> Self {
        Self {
            config: config.into(),
            #[cfg(all(test, unix))]
            fixture_layout: None,
            build: build.into(),
            updated_from: std::sync::OnceLock::new(),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            installed: false,
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub fn installed(config: impl Into<PathBuf>, build: impl Into<String>) -> Self {
        Self {
            installed: true,
            ..Self::new(config, build)
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub fn requires_installed_source(&self) -> bool {
        self.installed
    }

    /// Decorate only the active version in a local ConnectionsStatus.
    /// The notice is presentation state, never an update instruction.
    pub fn present_mcp_status(&self, status: &mut serde_json::Value) {
        if let Some(previous) = self.updated_from.get()
            && status["server"]["version"].as_str() == Some(self.build.as_str())
        {
            status["runtimeUpdatedFrom"] = json!(previous);
        }
    }

    fn hello(&self) -> ClientHello {
        ClientHello {
            generations: SUPPORTED_GENERATIONS,
            client_class: ClientClass::Desktop,
            build: self.build.clone(),
        }
    }

    async fn verify_identity(&self, client: &ChannelClient) -> Result<(), ControlError> {
        let config = self.config.clone();
        let (machine, caller) =
            tokio::task::spawn_blocking(move || RuntimeIdentity::read_local(&config))
                .await
                .map_err(LocalError::Task)??;
        let hello = client.hello();
        if hello.machine.id != machine.id
            || client.caller_identity() != caller
            || hello.projection != Projection::Interface
        {
            return Err(ControlError::UnknownOwner);
        }
        Ok(())
    }

    pub async fn verify(&self, client: &ChannelClient) -> Result<(), ControlError> {
        self.verify_identity(client).await?;
        match verify_server_instance(&self.config, client.hello().instance_id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(ControlError::UnknownOwner),
            Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                Err(ControlError::UnknownOwner)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Read-only admission: never launch, recover an installation or claim
    /// a server/project lease. None means no endpoint and no held server lease.
    pub async fn join_only(&self) -> Result<Option<ChannelClient>, ControlError> {
        self.join(Join::Existing).await
    }

    /// Only recovery of a previously admitted channel may distinguish the
    /// exit of that exact installed peer from an unknown owner.
    pub async fn rejoin_after_loss(
        &self,
        previous: &ChannelClient,
    ) -> Result<Option<ChannelClient>, ControlError> {
        if !previous.is_closed() {
            return Err(ControlError::UnknownOwner);
        }
        self.join(Join::Recovery(previous)).await
    }

    async fn join(&self, intent: Join<'_>) -> Result<Option<ChannelClient>, ControlError> {
        let installed_layout = self
            .installed
            .then(|| self.installed_layout())
            .transpose()?;
        let Some(io) = timeout(CONNECT_TIMEOUT, connect_existing(&self.config)).await?? else {
            return if server_lease_held(&self.config).await? {
                Err(ControlError::OwnerUnavailable)
            } else {
                Ok(None)
            };
        };
        #[cfg(windows)]
        if let Join::Spawned { stage, .. } = intent {
            *stage.lock().unwrap() = Stage::Channel;
        }
        self.authenticate(io, installed_layout, intent)
            .await
            .map(Some)
    }

    async fn authenticate(
        &self,
        io: ClientStream,
        layout: Option<svode_install::Layout>,
        intent: Join<'_>,
    ) -> Result<ChannelClient, ControlError> {
        let previous = match intent {
            Join::Recovery(previous) => Some(previous),
            _ => None,
        };
        // For an installed Desktop, bind this exact channel's native peer
        // to the current immutable installed generation. The fixture and
        // legacy clients retain their existing local identity handshake.
        let installed = if let Some(layout) = layout {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            // SAFETY: geteuid has no pointer arguments; the stream already
            // passed the same-account private endpoint check.
            let peer = super::unix::observe_native_peer(&io, unsafe { libc::geteuid() })
                .ok_or(ControlError::UnknownOwner)?;
            #[cfg(windows)]
            let peer = super::windows::observe_native_server_peer(&io)
                .ok_or(ControlError::UnknownOwner)?;
            let check = || self.check_image(&layout, &peer, previous);
            #[cfg(windows)]
            let source = check_initial_image(intent, peer.pid(), check).await?;
            #[cfg(not(windows))]
            let source = check().await?;
            Some((layout, peer, source))
        } else {
            None
        };

        #[cfg(windows)]
        let result = connect_interface(
            io,
            self.hello(),
            intent,
            installed.as_ref().map(|(_, peer, _)| peer.pid()),
        )
        .await;
        #[cfg(not(windows))]
        let result = timeout(CONNECT_TIMEOUT, ChannelClient::connect(io, self.hello()))
            .await?
            .map_err(ControlError::from);
        if let Ok(client) = &result {
            self.verify(client).await?;
            #[cfg(windows)]
            if let Join::Spawned { stage, .. } = intent {
                *stage.lock().unwrap() = Stage::Authenticated;
            }
        } else if !matches!(&result, Err(error) if incompatible(error)) {
            return result;
        }
        // Recheck even a generation rejection before allowing the installed
        // startup path to consult the incumbent's own CLI.
        let installed_peer = if let Some((layout, process, (source, image))) = installed {
            let process = tokio::task::spawn_blocking(move || {
                if NativeExecutableSource::observe(image.executable()).as_ref() != Some(&source) {
                    return Err(ControlError::UnknownOwner);
                }
                image.recheck(&layout)?;
                if !source.matches_loaded(&process) {
                    return Err(ControlError::UnknownOwner);
                }
                Ok(InstalledPeer { process, source })
            })
            .await
            .map_err(LocalError::Task)??;
            Some(Box::new(process))
        } else {
            None
        };
        let mut client = result?;
        client.installed_peer = installed_peer;
        // Only a fully authenticated replacement can prove that the local
        // machine changed. The previous caller must never regain access
        // through a different identity.
        if let Some(old) = previous {
            if old.hello().machine.id != client.hello().machine.id {
                return Err(ControlError::MachineChanged);
            }
            if old.hello().caller != client.hello().caller {
                return Err(ControlError::UnknownOwner);
            }
        }
        Ok(client)
    }

    async fn check_image(
        &self,
        layout: &svode_install::Layout,
        process: &NativeProcessObservation,
        previous: Option<&ChannelClient>,
    ) -> Result<(NativeExecutableSource, svode_install::InstalledPeerImage), ControlError> {
        let prior = previous
            .filter(|client| client.is_closed())
            .and_then(|client| client.installed_peer.as_deref())
            .filter(|old| old.process == *process)
            .map(|old| old.source.clone());
        let layout = layout.clone();
        let process = process.clone();
        let checked = tokio::task::spawn_blocking(move || {
            // Selection verifies the entire immutable generation. The old
            // server can finish shutting down while those bytes are read.
            let exited = prior.as_ref().map(|_| process.exit_probe());
            let image = svode_install::observe_installed_peer(&layout)?;
            let source = NativeExecutableSource::observe(image.executable())
                .ok_or(ControlError::UnknownOwner)?;
            if prior.as_ref() == Some(&source) && exited.is_some_and(|probe| probe()) {
                return Ok(None);
            }
            if !source.matches_loaded(&process) {
                return Err(ControlError::UnknownOwner);
            }
            Ok(Some((source, image)))
        })
        .await
        .map_err(LocalError::Task)??;
        if let Some(source) = checked {
            return Ok(source);
        }

        // Report transport loss only. Neither this failed socket nor the
        // former owner's evidence may authenticate the next connection.
        let previous = previous.ok_or(ControlError::UnknownOwner)?;
        self.verify_identity(previous).await?;
        let config = self.config.clone();
        let instance = previous.hello().instance_id;
        if matches!(
            tokio::task::spawn_blocking(move || super::owner::instance_released(&config, instance))
                .await,
            Ok(Ok(true))
        ) {
            return Err(ChannelError::Closed.into());
        }
        Err(ControlError::UnknownOwner)
    }

    /// Return the observed lifecycle without launching anything.
    pub async fn status(&self) -> Result<Option<LifecycleStatus>, ControlError> {
        match self.join_only().await? {
            Some(client) => Ok(Some(status(&client).await?)),
            None => Ok(None),
        }
    }

    /// Explicit Stop uses the common fence and its confirmation; even when the
    /// server is absent it cannot start one to execute this operation.
    pub async fn stop(
        &self,
        confirmation: Option<String>,
    ) -> Result<Option<StopOutcome>, ControlError> {
        match self.join_only().await? {
            Some(client) => Ok(Some(request_stop(&client, confirmation).await?)),
            None => Ok(None),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) fn installed_layout(&self) -> Result<svode_install::Layout, ControlError> {
        #[cfg(all(test, unix))]
        if let Some(layout) = &self.fixture_layout {
            return Ok(layout.clone());
        }
        let home = svode_install::effective_home()?;
        let layout = svode_install::Layout::user()?;
        if !self.installed
            || device::installed_config_dir(&home).as_ref() != Some(&self.config)
            || device::config_dir().as_ref() != Some(&self.config)
            || layout.root() != home.join(".svode")
        {
            return Err(ControlError::InvalidBootstrap);
        }
        Ok(layout)
    }

    /// Explicit installed Desktop startup for the prepared client route.
    /// Native source selection is independent of the fixture executable
    /// route and does not establish the one-time legacy transition.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn start_or_join_installed(&self) -> Result<ChannelClient, ControlError> {
        self.start_installed().await.map_err(classify_startup)
    }

    async fn start_installed(&self) -> Result<ChannelClient, ControlError> {
        let layout = self.installed_layout()?;
        let source = crate::installed_source::observe_current_installed_desktop().await?;
        let (executable, fresh, pending) = retry_handoff(|| self.stage(&layout, &source)).await?;
        if fresh {
            prepare_startup(&executable).await?;
        }
        retry_handoff(|| self.join_selected(&layout, pending.as_ref())).await
    }

    async fn stage(
        &self,
        layout: &svode_install::Layout,
        source: &crate::installed_source::VerifiedDesktopSource,
    ) -> Result<(PathBuf, bool, Option<svode_install::WaitingDesktop>), ControlError> {
        tokio::task::spawn_blocking(svode_install::guard_effective_account_ingress)
            .await
            .map_err(LocalError::Task)?
            .map_err(svode_install::InstallError::without_observed_handoff)?;
        let fresh = match std::fs::symlink_metadata(&self.config) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => return Err(ControlError::Bootstrap(error)),
            Ok(_) => {
                if super::LocalOwner::require_prepared_server(&self.config).is_err() {
                    return Err(unprepared_profile(&self.config));
                }
                svode_install::OwnedAppConfigDirectory::open(&self.config)?;
                false
            }
        };
        // Do not create a fresh config directory by taking the startup lock.
        let startup = if fresh {
            None
        } else {
            Some(super::lock_startup(&self.config).await?)
        };
        let incumbent = admit_staging(self.join_only().await, fresh, || {
            self.incumbent_status(layout)
        })
        .await?;
        if fresh && incumbent.is_some() || self.installed_layout()?.root() != layout.root() {
            return Err(ControlError::InvalidBootstrap);
        }
        let layout = layout.clone();
        let source = source.clone();
        let (executable, updated_from, pending) =
            tokio::task::spawn_blocking(move || source.prepare(&layout, fresh))
                .await
                .map_err(LocalError::Task)??;
        if let Some(version) = updated_from {
            let _ = self.updated_from.set(version);
        }
        drop(incumbent);
        drop(startup);
        Ok((executable, fresh, pending))
    }

    // Only an already image-checked peer with a genuine generation mismatch
    // can reach this path. Its own CLI can speak its protocol. Verify the
    // resulting instance against the installation's server election.
    async fn incumbent_status(
        &self,
        layout: &svode_install::Layout,
    ) -> Result<LifecycleStatus, ControlError> {
        let executable = selected_server(layout).await?;
        let output = timeout(
            BOOTSTRAP_TIMEOUT,
            Command::new(executable)
                .arg("status")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await?
        .map_err(ControlError::Bootstrap)?;
        if !output.status.success() {
            return Err(ControlError::UnknownOwner);
        }
        let report: LifecycleStatus =
            serde_json::from_slice(&output.stdout).map_err(|_| ControlError::UnknownOwner)?;
        if !verify_server_instance(&self.config, report.instance_id).await? {
            return Err(ControlError::UnknownOwner);
        }
        Ok(report)
    }

    async fn join_selected(
        &self,
        layout: &svode_install::Layout,
        staged: Option<&svode_install::WaitingDesktop>,
    ) -> Result<ChannelClient, ControlError> {
        let waiting = if let Some(update) = staged {
            let layout = layout.clone();
            let update = update.clone();
            let pending = tokio::task::spawn_blocking(move || {
                layout
                    .desktop_update_waiting(&update)
                    .map(|waiting| waiting.then_some(update))
            })
            .await
            .map_err(LocalError::Task)??;
            if let Some(update) = pending {
                // Serialize the absence proof and publication with explicit
                // starts. Bootstrap then takes the same lock independently.
                let startup = super::try_lock_startup(&self.config)
                    .await
                    .map_err(|error| match error {
                        LocalError::OwnershipBusy => ControlError::OwnerUnavailable,
                        other => other.into(),
                    })?;
                Some((startup, update))
            } else {
                None
            }
        } else {
            None
        };
        match self.join_only().await {
            Ok(Some(client)) => {
                let report = status(&client).await?;
                update_admission(waiting.is_some(), true, &report)?;
                Ok(client)
            }
            Err(error) if waiting.is_some() && incompatible(&error) => {
                let report = self.incumbent_status(layout).await?;
                update_admission(true, false, &report)?;
                Err(error)
            }
            Ok(None) => {
                if let Some((startup, update)) = waiting {
                    let layout = layout.clone();
                    tokio::task::spawn_blocking(move || {
                        let _startup = startup;
                        layout.apply_waiting_desktop(&update)
                    })
                    .await
                    .map_err(LocalError::Task)??;
                }
                self.bootstrap(&selected_server(layout).await?).await
            }
            Err(error) => Err(error),
        }
    }

    /// Explicit, host-only startup using a known pinned isolated same-revision
    /// bundle. Installed clients cannot supply an arbitrary executable.
    pub async fn start_or_join(&self, executable: &Path) -> Result<ChannelClient, ControlError> {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if self.installed {
            return Err(ControlError::InvalidBootstrap);
        }
        self.start_or_join_selected(executable).await
    }

    async fn start_or_join_selected(
        &self,
        executable: &Path,
    ) -> Result<ChannelClient, ControlError> {
        if !executable.is_absolute() || device::config_dir().as_ref() != Some(&self.config) {
            return Err(ControlError::InvalidBootstrap);
        }
        // Non-installed Windows launches remain strictly restricted to isolated
        // svode-fixture-* directories; installed Desktop uses the verified
        // immutable generation prepared by `start_or_join_installed`.
        #[cfg(windows)]
        if !self.installed
            && !self
                .config
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("svode-fixture-"))
        {
            return Err(ControlError::InvalidBootstrap);
        }

        if let Some(client) = self.wait_existing().await? {
            return running(client).await;
        }
        self.bootstrap(executable).await
    }

    async fn wait_existing(&self) -> Result<Option<ChannelClient>, ControlError> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            match self.join_only().await {
                // A concurrent launch can own the endpoint lease before it
                // has bound the socket. Wait without launching another owner.
                Err(ControlError::OwnerUnavailable) if Instant::now() < deadline => {
                    sleep(Duration::from_millis(30)).await;
                }
                result => return result,
            }
        }
    }

    #[cfg(unix)]
    async fn bootstrap(&self, executable: &Path) -> Result<ChannelClient, ControlError> {
        // The existing server bridge invokes the startup lock and supervisor
        // only when necessary, and retains the startup connection until it
        // obtains its own socket. Keep the authenticated bootstrap channel
        // alive while connecting the direct client, then retire the helper.
        let start = Instant::now();
        let deadline = start + BOOTSTRAP_TIMEOUT;
        let mut child = Command::new(executable)
            .arg("stdio-bridge")
            .env(DESKTOP_BOOTSTRAP_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| startup::failed(start, Stage::Launch, Cause::LaunchFailed, None))?;
        let output = child.stdout.take().expect("piped bootstrap stdout");
        let input = child.stdin.take().expect("piped bootstrap stdin");
        let mut output = BufReader::new(output);
        let mut stage = Stage::ProcessStarted;
        if let Err(cause) = startup::marker(&mut output, deadline, &mut stage).await {
            // An exit of this helper proves nothing about the supervised server.
            let exit = child
                .try_wait()
                .ok()
                .flatten()
                .and_then(|status| status.code());
            return Err(startup::failed(start, stage, cause, exit));
        }
        stage = Stage::Channel;
        let direct = tokio::time::timeout_at(deadline, async {
            let bootstrap = timeout(
                CONNECT_TIMEOUT,
                ChannelClient::connect(join(output, input), self.hello()),
            )
            .await??;
            self.verify(&bootstrap).await?;
            stage = Stage::Authenticated;
            let direct = self
                .join_only()
                .await?
                .ok_or(ControlError::OwnerUnavailable)?;
            if direct.hello().instance_id != bootstrap.hello().instance_id {
                return Err(ControlError::UnknownOwner);
            }
            let direct = running(direct).await?;
            drop(bootstrap);
            Ok::<_, ControlError>(direct)
        })
        .await
        .map_err(ControlError::from)
        .and_then(|result| result)
        .map_err(|error| startup::describe(start, stage, error))?;
        // The bridge should exit on EOF, but its shutdown cannot affect the
        // already authenticated direct client or the manager-owned server.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Ok(result) = timeout(CONNECT_TIMEOUT.min(remaining), child.wait()).await {
            result.map_err(ControlError::Bootstrap)?;
        }
        // kill_on_drop retires a stuck helper without extending the deadline.
        Ok(direct)
    }

    #[cfg(windows)]
    async fn bootstrap(&self, executable: &Path) -> Result<ChannelClient, ControlError> {
        use windows_sys::Win32::System::Threading::DETACHED_PROCESS;

        // A competing explicit client may have launched the owner since the
        // first probe. Serialize bootstraps and recheck under the same lock
        // used by the server's startup and project admission.
        let _startup = super::lock_startup(&self.config).await?;
        let launch_arg = if self.installed {
            "--installed-on-demand"
        } else {
            "--fixture-on-demand"
        };
        let mut started_at = Instant::now();
        let mut candidate = match self.join_only().await {
            Ok(Some(client)) => return running(client).await,
            Ok(None) => {
                started_at = Instant::now();
                Some(
                    Command::new(executable)
                        .arg(launch_arg)
                        .creation_flags(DETACHED_PROCESS)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(false)
                        .spawn()
                        .map_err(|_| {
                            startup::failed(started_at, Stage::Launch, Cause::LaunchFailed, None)
                        })?,
                )
            }
            // Ownership may already be held without a ready pipe. Do not start
            // a contender based on a timeout or an absent endpoint.
            Err(ControlError::OwnerUnavailable) => None,
            Err(error) => return Err(error),
        };

        let stage = std::sync::Mutex::new(Stage::ProcessStarted);
        let intent = match candidate.as_ref().and_then(|child| child.id()) {
            Some(pid) if self.installed => Join::Spawned {
                pid,
                started_at,
                stage: &stage,
            },
            _ => Join::Existing,
        };
        let client = wait_for_windows_server(intent, || self.join(intent), async {
            match candidate.as_mut() {
                Some(child) => child.wait().await,
                None => std::future::pending().await,
            }
        })
        .await?;
        running(client)
            .await
            .map_err(|error| startup::describe(started_at, Stage::Authenticated, error))
    }
}

// Monitor the detached child even during registration and Welcome. Cancellation
// drops the pipe and process handle, never the server or its project work.
#[cfg(any(windows, test))]
async fn wait_for_windows_server<T, F>(
    intent: Join<'_>,
    mut join: impl FnMut() -> F,
    exited: impl Future<Output = io::Result<std::process::ExitStatus>>,
) -> Result<T, ControlError>
where
    F: Future<Output = Result<Option<T>, ControlError>>,
{
    let deadline = match intent {
        Join::Spawned { started_at, .. } => started_at + BOOTSTRAP_TIMEOUT,
        _ => Instant::now() + WINDOWS_DISCOVERY_TIMEOUT,
    };
    let discover = async {
        loop {
            match join().await {
                Ok(Some(client)) => return Ok(client),
                Ok(None) | Err(ControlError::OwnerUnavailable) => {}
                Err(error) => return Err(error),
            }
            tokio::time::sleep_until((Instant::now() + Duration::from_millis(30)).min(deadline))
                .await;
            if Instant::now() >= deadline {
                return Err(ControlError::OwnerUnavailable);
            }
        }
    };
    let result = tokio::select! {
        exit = exited => {
            let exit = exit.map_err(ControlError::Bootstrap)?;
            if let Join::Spawned {started_at, stage, ..} = intent {
                return Err(startup::failed(started_at, *stage.lock().unwrap(), Cause::ProcessExited, exit.code()));
            }
            Err(ControlError::Bootstrap(io::Error::other(format!(
                "The on-demand runtime exited without a verified channel: {exit}"
            ))))
        }
        result = async {
            if matches!(intent, Join::Spawned { .. }) {
                tokio::time::timeout_at(deadline, discover).await?
            } else {
                discover.await
            }
        } => result,
    };
    let Join::Spawned {
        started_at, stage, ..
    } = intent
    else {
        return result;
    };
    result.map_err(|error| {
        let stage = *stage.lock().unwrap();
        if Instant::now() >= deadline && (matches!(error, ControlError::OwnerUnavailable)
            || matches!(&error, ControlError::Installation(e) if e.code == "INSTALL_UPDATE_IN_PROGRESS")) {
            startup::failed(started_at, stage, Cause::Timeout, None)
        } else {
            startup::describe(started_at, stage, error)
        }
    })
}

async fn admit_staging<F: Future<Output = Result<LifecycleStatus, ControlError>>>(
    joined: Result<Option<ChannelClient>, ControlError>,
    fresh: bool,
    probe: impl FnOnce() -> F,
) -> Result<Option<ChannelClient>, ControlError> {
    match joined {
        Ok(client) => {
            if let Some(client) = &client
                && status(client).await?.stopping
            {
                return Err(ControlError::UpdateRestarting);
            }
            Ok(client)
        }
        Err(error) if !fresh && incompatible(&error) => {
            if probe().await?.stopping {
                return Err(ControlError::UpdateRestarting);
            }
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn update_admission(
    waiting: bool,
    compatible: bool,
    report: &LifecycleStatus,
) -> Result<(), ControlError> {
    if report.stopping || waiting && report.work.is_empty() && report.shutdown_fence.is_none() {
        return Err(ControlError::UpdateRestarting);
    }
    if waiting && !compatible {
        return Err(ControlError::UpdateWaitingForWork);
    }
    Ok(())
}

fn incompatible(error: &ControlError) -> bool {
    matches!(error, ControlError::Channel(ChannelError::Rejected(
        svode_protocol::Rejection::IncompatibleGenerations { client, runtime }
    )) if *client == SUPPORTED_GENERATIONS && runtime.min <= runtime.max
        && (runtime.max < client.min || client.max < runtime.min))
}

// Remove the legacy case after both v0.0.11 users migrate and v0.0.12 ships.
fn unprepared_profile(config: &Path) -> ControlError {
    if svode_core::project::registry::file(config).is_file()
        && std::fs::symlink_metadata(config.join(".rt"))
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        ControlError::LegacyMigrationRequired
    } else {
        ControlError::FirstOpenIncomplete
    }
}

fn classify_startup(error: ControlError) -> ControlError {
    match error {
        ControlError::InstalledSource(_) => ControlError::SourceUnverified,
        ControlError::Installation(ref e) => match e.code {
            "INSTALL_DOWNGRADE" => ControlError::DowngradeRefused,
            "INSTALL_LEGACY_DESKTOP" => ControlError::LegacyMigrationRequired,
            "INSTALL_FIRST_OPEN_UNVERIFIED" => ControlError::FirstOpenIncomplete,
            "INSTALL_SOURCE_UNVERIFIED" | "INSTALL_IMAGE_CHANGED" => ControlError::SourceUnverified,
            _ => error,
        },
        _ => error,
    }
}

async fn selected_server(layout: &svode_install::Layout) -> Result<PathBuf, ControlError> {
    let layout = layout.clone();
    Ok(
        tokio::task::spawn_blocking(move || svode_install::select_installed_server(&layout))
            .await
            .map_err(LocalError::Task)??,
    )
}

async fn retry_handoff<T, F: Future<Output = Result<T, ControlError>>>(
    mut attempt: impl FnMut() -> F,
) -> Result<T, ControlError> {
    let deadline = Instant::now() + BOOTSTRAP_TIMEOUT;
    loop {
        let error = match attempt().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let restarting = matches!(
            error,
            ControlError::UpdateRestarting | ControlError::Stopping
        ) || matches!(&error, ControlError::Installation(e) if e.code == "INSTALL_UPDATE_IN_PROGRESS");
        let busy = matches!(&error, ControlError::Installation(e) if e.code == "INSTALL_BUSY");
        let disconnected = matches!(
            &error, ControlError::Channel(ChannelError::Frame(crate::framing::FrameError::Io(e)))
                if matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)
        );
        if !restarting
            && !busy
            && !disconnected
            && !matches!(
                error,
                ControlError::OwnerUnavailable | ControlError::Channel(ChannelError::Closed)
            )
        {
            return Err(error);
        }
        if Instant::now() >= deadline {
            return Err(if restarting {
                ControlError::UpdateRestarting
            } else {
                error
            });
        }
        sleep(Duration::from_millis(100)).await;
    }
}

async fn prepare_startup(executable: &Path) -> Result<(), ControlError> {
    let output = timeout(
        Duration::from_secs(180),
        Command::new(executable)
            .arg("prepare-protected-startup")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await?
    .map_err(ControlError::Bootstrap)?;
    if !output.status.success() {
        return Err(ControlError::StartupPreparationFailed(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(())
}

async fn running(client: ChannelClient) -> Result<ChannelClient, ControlError> {
    if status(&client).await?.stopping {
        return Err(ControlError::Stopping);
    }
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    fn report() -> LifecycleStatus {
        use crate::lifecycle::{
            BootStart, Guarantees, HostCondition, Lifecycle, LoginSurvival, OwnerAction,
            RuntimeMode, Supervisor,
        };
        Lifecycle::new(
            uuid::Uuid::new_v4(),
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            },
        )
        .status()
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn silent_unix_helper_cannot_extend_bootstrap() {
        let root = tempfile::tempdir().unwrap();
        let helper = root.path().join("silent");
        svode_testkit::write_executable(&helper, "#!/bin/sh\nexec sleep 60\n").unwrap();
        let control = LocalControl::new(root.path(), "test");
        let start = Instant::now();
        assert!(matches!(
            control.bootstrap(&helper).await,
            Err(ControlError::Startup(startup::Failure {
                cause: Cause::Timeout,
                stage: Stage::ProcessStarted,
                ..
            }))
        ));
        assert!(
            (BOOTSTRAP_TIMEOUT..=BOOTSTRAP_TIMEOUT + Duration::from_millis(10))
                .contains(&start.elapsed())
        );
    }

    #[tokio::test]
    async fn incompatible_interface_needs_the_verified_incumbent_before_staging() {
        use crate::framing::{read_frame, write_frame};
        use svode_protocol::framing::Frame;
        let control = LocalControl::installed(PathBuf::new(), "newer");
        let (client, mut old) = tokio::io::duplex(8192);
        let old_server = async {
            read_frame(&mut old).await.unwrap().unwrap();
            let rejection = json!({"type":"rejected","error":{
                "code":"incompatible_generations","client":SUPPORTED_GENERATIONS,
                "runtime":{"min":0,"max":0}
            }});
            write_frame(
                &mut old,
                &Frame::Json(rejection.as_object().unwrap().clone()),
            )
            .await
            .unwrap();
        };
        let (_, result) = tokio::join!(old_server, ChannelClient::connect(client, control.hello()));
        let Err(error) = result else {
            panic!("expected generation rejection")
        };
        assert!(
            admit_staging(Err(error.into()), false, || ready(Ok(report())))
                .await
                .unwrap()
                .is_none()
        );
        let mismatch = || {
            ControlError::Channel(ChannelError::Rejected(
                svode_protocol::Rejection::IncompatibleGenerations {
                    client: SUPPORTED_GENERATIONS,
                    runtime: svode_protocol::Generations { min: 0, max: 0 },
                },
            ))
        };
        assert!(matches!(
            admit_staging(Err(mismatch()), false, || ready(Err(
                ControlError::UnknownOwner
            )))
            .await,
            Err(ControlError::UnknownOwner)
        ));
        assert!(
            admit_staging(Err(mismatch()), true, || ready(Ok(report())))
                .await
                .is_err()
        );
        assert!(
            admit_staging(Err(ControlError::OwnerUnavailable), false, || ready(Ok(
                report()
            )))
            .await
            .is_err()
        );
        let mut state = report();
        assert!(matches!(
            update_admission(true, true, &state),
            Err(ControlError::UpdateRestarting)
        ));
        state.work.push(crate::lifecycle::ActiveWork {
            id: 1,
            work: crate::lifecycle::Work::Operation {
                operation: "test".into(),
                address: RequestAddress::Host,
            },
        });
        assert!(update_admission(true, true, &state).is_ok());
        assert!(matches!(
            update_admission(true, false, &state),
            Err(ControlError::UpdateWaitingForWork)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn handoff_waits_for_reselection_and_never_uses_an_unknown_owner() {
        let join = || async {
            let mut steps = [
                Err(ControlError::Stopping),
                Err(contention()),
                Err(ControlError::OwnerUnavailable),
                Ok("replacement"),
            ]
            .into_iter();
            retry_handoff(|| ready(steps.next().unwrap()))
                .await
                .unwrap()
        };
        assert_eq!(tokio::join!(join(), join()), ("replacement", "replacement"));
        let start = Instant::now();
        assert!(matches!(
            retry_handoff(|| ready(Err::<(), _>(ControlError::UnknownOwner))).await,
            Err(ControlError::UnknownOwner)
        ));
        assert_eq!(Instant::now(), start);
        assert!(matches!(
            retry_handoff(|| ready(Err::<(), _>(contention()))).await,
            Err(ControlError::UpdateRestarting)
        ));
        assert!(Instant::now() - start <= BOOTSTRAP_TIMEOUT + Duration::from_millis(100));
    }

    #[tokio::test(start_paused = true)]
    async fn busy_installation_has_a_bounded_wait_and_retains_the_cause() {
        let start = Instant::now();
        let result = retry_handoff(|| {
            ready(Err::<(), _>(
                svode_install::InstallError::new("INSTALL_BUSY", "still held").into(),
            ))
        })
        .await;
        assert!(
            matches!(result, Err(ControlError::Installation(error)) if error.code == "INSTALL_BUSY" && error.message == "still held")
        );
        assert!(
            (BOOTSTRAP_TIMEOUT..=BOOTSTRAP_TIMEOUT + Duration::from_millis(100))
                .contains(&(Instant::now() - start))
        );
    }

    #[test]
    fn legacy_and_partial_first_open_preserve_different_recovery_paths() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            unprepared_profile(dir.path()),
            ControlError::FirstOpenIncomplete
        ));
        std::fs::write(svode_core::project::registry::file(dir.path()), "{}").unwrap();
        assert!(matches!(
            unprepared_profile(dir.path()),
            ControlError::LegacyMigrationRequired
        ));
        std::fs::create_dir(dir.path().join(".rt")).unwrap();
        assert!(matches!(
            unprepared_profile(dir.path()),
            ControlError::FirstOpenIncomplete
        ));
        for (code, expected) in [
            ("INSTALL_DOWNGRADE", ControlError::DowngradeRefused),
            ("INSTALL_IMAGE_CHANGED", ControlError::SourceUnverified),
        ] {
            let error = classify_startup(svode_install::InstallError::new(code, "blocked").into());
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected)
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn protected_startup_retains_the_selected_child_diagnostic() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("prepare");
        svode_testkit::write_executable(
            &executable,
            "#!/bin/sh\necho 'project A, run 77' >&2\nexit 1\n",
        )
        .unwrap();
        assert!(
            matches!(prepare_startup(&executable).await, Err(ControlError::StartupPreparationFailed(message)) if message == "project A, run 77")
        );
    }

    #[test]
    fn installed_join_and_recovery_can_run_in_a_spawned_task() {
        // Check the same bounds as tokio::spawn without polling the real startup path.
        fn assert_spawnable<F: Future + Send + 'static>(_: F)
        where
            F::Output: Send + 'static,
        {
        }

        assert_spawnable(async {
            let control = LocalControl::installed(PathBuf::new(), "test");
            let previous = control.start_or_join_installed().await?;
            control.rejoin_after_loss(&previous).await
        });
    }

    #[tokio::test(start_paused = true)]
    async fn bootstrap_waits_for_one_delayed_welcome_only_from_its_installed_child() {
        use crate::ChannelRegistry;
        use crate::channel::{ChannelResources, serve_channel};
        use crate::identity::RuntimeHost;
        use std::sync::Arc;
        use tokio::io::duplex;

        let dir = tempfile::tempdir().unwrap();
        let host = Arc::new(RuntimeHost::open(dir.path()).unwrap());
        let control = LocalControl::installed(dir.path(), "test");
        let (io, server) = duplex(8192);
        let stage = &std::sync::Mutex::new(Stage::ProcessStarted);
        let started_at = Instant::now();
        let intent = Join::Spawned {
            stage,
            pid: 7,
            started_at,
        };
        // The pipe itself appears after the old discovery timeout.
        let mut pipe = Some(io);
        let io = wait_for_windows_server(
            intent,
            || {
                ready(if started_at.elapsed() < Duration::from_secs(15) {
                    Err(ControlError::OwnerUnavailable)
                } else {
                    Ok(pipe.take())
                })
            },
            std::future::pending(),
        )
        .await
        .unwrap();
        let serving = async {
            sleep(Duration::from_secs(9)).await;
            serve_channel(
                server,
                &host,
                &host.embedded_connection(),
                &ChannelRegistry::new([]),
                "child",
                |_, _, _| false,
                ChannelResources::default(),
            )
            .await
        };
        let client = tokio::select! {
            result = connect_interface(io, control.hello(), intent, Some(7)) => result.unwrap(),
            result = serving => panic!("server stopped during handshake: {result:?}"),
        };
        assert_eq!(client.hello().instance_id, host.identity().instance_id);

        // A silent child gets only what remains, never a fresh timeout.
        // Concurrent owners and normal joins keep their own short limit.
        let remaining = started_at + Duration::from_secs(40) - Instant::now();
        let ordinary = Duration::from_secs(3);
        let fresh = Join::Spawned {
            stage,
            pid: 7,
            started_at: Instant::now(),
        };
        for (intent, pid, limit) in [
            (intent, Some(7), remaining),
            (fresh, Some(8), ordinary),
            (fresh, None, ordinary),
            (Join::Existing, Some(7), ordinary),
            (Join::Recovery(&client), Some(7), ordinary),
        ] {
            let (io, _silent) = duplex(8192);
            let start = Instant::now();
            let result = timeout(
                limit + Duration::from_secs(1),
                connect_interface(io, control.hello(), intent, pid),
            )
            .await
            .expect("handshake exceeded its budget");
            assert!(matches!(result, Err(ControlError::Timeout(_))));
            let elapsed = Instant::now() - start;
            assert!(elapsed >= limit && elapsed <= limit + Duration::from_millis(1));
        }
    }

    fn contention() -> ControlError {
        svode_install::InstallError::new("INSTALL_UPDATE_IN_PROGRESS", "busy").into()
    }

    #[tokio::test(start_paused = true)]
    async fn bootstrap_registration_contention_and_welcome_share_one_deadline() {
        let stage = &std::sync::Mutex::new(Stage::ProcessStarted);
        let started_at = Instant::now();
        let intent = Join::Spawned {
            stage,
            pid: 7,
            started_at,
        };
        let registered = check_initial_image(intent, 7, || {
            ready(if started_at.elapsed() < Duration::from_secs(15) {
                Err(contention())
            } else {
                Ok(42)
            })
        })
        .await
        .unwrap();
        assert_eq!(registered, 42);
        assert!(started_at.elapsed() < BOOTSTRAP_TIMEOUT);

        let (io, mut server) = tokio::io::duplex(8192);
        let control = LocalControl::installed("fixture", "test");
        *stage.lock().unwrap() = Stage::Channel;
        let mut pipe = Some(io);
        let result = wait_for_windows_server(
            intent,
            || {
                let io = pipe.take().expect("one Hello on the original pipe");
                let hello = control.hello();
                async move {
                    connect_interface(io, hello, intent, Some(7))
                        .await
                        .map(Some)
                }
            },
            std::future::pending(),
        )
        .await;
        assert!(matches!(
            result,
            Err(ControlError::Startup(startup::Failure {
                cause: Cause::Timeout,
                stage: Stage::Channel,
                ..
            }))
        ));
        assert!(started_at.elapsed().abs_diff(BOOTSTRAP_TIMEOUT) <= Duration::from_millis(1));
        use crate::framing::read_frame;
        assert!(read_frame(&mut server).await.unwrap().is_some());
        assert!(read_frame(&mut server).await.unwrap().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn bootstrap_stops_on_exit_even_during_registration() {
        let stage = &std::sync::Mutex::new(Stage::ProcessStarted);
        let started_at = Instant::now();
        let intent = Join::Spawned {
            stage,
            pid: 7,
            started_at,
        };
        let result = wait_for_windows_server(
            intent,
            || check_initial_image::<Option<()>, _>(intent, 7, || ready(Err(contention()))),
            async {
                sleep(Duration::from_secs(1)).await;
                Ok(std::process::ExitStatus::default())
            },
        )
        .await;
        assert!(matches!(
            result,
            Err(ControlError::Startup(startup::Failure {
                cause: Cause::ProcessExited,
                exit_code: Some(0),
                ..
            }))
        ));
        assert!(started_at.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn bootstrap_limits_pipe_wait_to_the_original_launch_budget() {
        for installed in [true, false] {
            let stage = &std::sync::Mutex::new(Stage::ProcessStarted);
            let started_at = Instant::now();
            let (intent, limit) = if installed {
                (
                    Join::Spawned {
                        stage,
                        pid: 7,
                        started_at,
                    },
                    BOOTSTRAP_TIMEOUT,
                )
            } else {
                (Join::Existing, WINDOWS_DISCOVERY_TIMEOUT)
            };
            let result =
                wait_for_windows_server(intent, || ready(Ok(None::<()>)), std::future::pending())
                    .await;
            assert!(matches!(
                result,
                Err(ControlError::Startup(startup::Failure {
                    cause: Cause::Timeout,
                    stage: Stage::ProcessStarted,
                    ..
                }) | ControlError::OwnerUnavailable)
            ));
            assert!(started_at.elapsed().abs_diff(limit) <= Duration::from_millis(1));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_inventory_does_not_extend_the_registration_wait() {
        let stage = &std::sync::Mutex::new(Stage::ProcessStarted);
        let started_at = Instant::now();
        let intent = Join::Spawned {
            stage,
            pid: 7,
            started_at,
        };
        sleep(Duration::from_secs(39)).await;
        let result = check_initial_image::<(), _>(intent, 7, || ready(Err(contention()))).await;
        assert!(matches!(result, Err(ControlError::Installation(_))));
        let elapsed = Instant::now() - started_at;
        assert!(elapsed.abs_diff(BOOTSTRAP_TIMEOUT) <= Duration::from_millis(1));
    }

    #[tokio::test]
    async fn bootstrap_waits_for_its_servers_first_image_check() {
        let stage = &std::sync::Mutex::new(Stage::ProcessStarted);
        let started_at = Instant::now();
        let mut results = [Err(contention()), Err(contention()), Ok(42)].into_iter();
        let image = check_initial_image(
            Join::Spawned {
                stage,
                pid: 7,
                started_at,
            },
            7,
            || ready(results.next().unwrap()),
        )
        .await;
        assert_eq!(image.unwrap(), 42);
    }

    #[tokio::test]
    async fn bootstrap_does_not_retry_other_peers_ordinary_joins_or_expired_waits() {
        let stage = &std::sync::Mutex::new(Stage::ProcessStarted);
        let started_at = Instant::now();
        for intent in [
            Join::Existing,
            Join::Spawned {
                stage,
                pid: 8,
                started_at,
            },
            Join::Spawned {
                stage,
                pid: 7,
                started_at: Instant::now() - BOOTSTRAP_TIMEOUT,
            },
        ] {
            let mut first = Some(contention());
            let result = check_initial_image(intent, 7, || {
                ready(Err::<(), _>(first.take().expect("unexpected retry")))
            })
            .await;
            assert!(
                matches!(result, Err(ControlError::Installation(error)) if error.code == "INSTALL_UPDATE_IN_PROGRESS")
            );
        }
    }

    #[tokio::test]
    async fn bootstrap_preserves_refusals_even_after_contention() {
        let stage = &std::sync::Mutex::new(Stage::ProcessStarted);
        let started_at = Instant::now();
        let mut results = [contention(), ControlError::UnknownOwner].into_iter();
        let result = check_initial_image(
            Join::Spawned {
                stage,
                pid: 7,
                started_at,
            },
            7,
            || ready(Err::<(), _>(results.next().unwrap())),
        )
        .await;
        assert!(matches!(result, Err(ControlError::UnknownOwner)));

        let mut other = Some(svode_install::InstallError::new(
            "INSTALL_IO_ERROR",
            "refused",
        ));
        let result = check_initial_image(
            Join::Spawned {
                stage,
                pid: 7,
                started_at,
            },
            7,
            || ready(Err::<(), _>(other.take().expect("unexpected retry").into())),
        )
        .await;
        assert!(
            matches!(result, Err(ControlError::Installation(error)) if error.code == "INSTALL_IO_ERROR")
        );
    }

    #[test]
    fn mcp_restart_notice_is_local_to_this_launch_and_the_version_actually_activated() {
        use svode_install::{Ownership, RuntimeKind, RuntimeRecord};
        let previous = RuntimeRecord {
            version: "1".into(),
            kind: RuntimeKind::Standalone,
            binaries: None,
            ssh_bridge: true,
        };
        let replacement = Ownership::Taken {
            previous: Some(previous),
        };
        assert_eq!(replacement.replaced_version("1"), None);
        assert_eq!(Ownership::Unchanged.replaced_version("2"), None);
        assert_eq!(
            Ownership::Taken { previous: None }.replaced_version("2"),
            None
        );

        let first = LocalControl::installed("fixture", "2");
        first
            .updated_from
            .set(replacement.replaced_version("2").unwrap())
            .unwrap();
        let status = |client: &LocalControl, version: &str| {
            let mut value = json!({"server": {"version": version}, "runtimeUpdatedFrom": null});
            client.present_mcp_status(&mut value);
            value["runtimeUpdatedFrom"].clone()
        };
        assert_eq!(status(&first, "2"), "1");
        let second = LocalControl::installed("fixture", "2");
        assert_eq!(status(&second, "2"), serde_json::Value::Null);
        assert_eq!(status(&first, "2"), "1");
        assert_eq!(status(&first, "3"), serde_json::Value::Null);
    }
}

#[cfg(all(test, unix))]
#[path = "control_tests.rs"]
pub(super) mod control_tests;
