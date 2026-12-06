//! Client-only control of the private Interface endpoint. Explicit bootstrap
//! delegates to the server binary's existing startup/manager command; calls
//! after admission use the direct private R2 socket, not a second transport.

use std::io;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, json};
#[cfg(unix)]
use svode_core::runtime::device;
use svode_core::runtime::identity::{IdentityError, RuntimeIdentity};
#[cfg(unix)]
use tokio::io::{BufReader, join};
#[cfg(unix)]
use tokio::net::UnixStream as ClientStream;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as ClientStream;
#[cfg(unix)]
use tokio::process::Command;
use tokio::time::timeout;
#[cfg(unix)]
use tokio::time::{Instant, sleep};

use crate::Projection;
use crate::channel::{
    ChannelClient, ChannelError, ClientClass, ClientHello, RequestAddress, SUPPORTED_GENERATIONS,
};
use crate::lifecycle::{LifecycleStatus, STATUS_OPERATION, STOP_OPERATION, StopOutcome};
#[cfg(unix)]
use crate::ssh_bridge::wait_for_ready;

use super::{LocalError, connect, owner::verify_server_instance, server_lease_held};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
// The existing server startup lock permits a concurrent launcher to wait
// up to 20 seconds, then waits up to 12 seconds for the user manager.
#[cfg(unix)]
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error(transparent)]
    Transport(#[from] LocalError),
    #[error(transparent)]
    Channel(#[from] ChannelError),
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error("The runtime has an owner but no verified ready channel")]
    OwnerUnavailable,
    #[error("The local runtime did not authenticate the expected installation and instance")]
    UnknownOwner,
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
    config: PathBuf,
    build: String,
}

impl LocalControl {
    pub fn new(config: impl Into<PathBuf>, build: impl Into<String>) -> Self {
        Self {
            config: config.into(),
            build: build.into(),
        }
    }

    fn hello(&self) -> ClientHello {
        ClientHello {
            generations: SUPPORTED_GENERATIONS,
            client_class: ClientClass::Desktop,
            build: self.build.clone(),
        }
    }

    pub async fn verify(&self, client: &ChannelClient) -> Result<(), ControlError> {
        let config = self.config.clone();
        let (machine, caller) =
            tokio::task::spawn_blocking(move || RuntimeIdentity::read_local(&config))
                .await
                .map_err(LocalError::Task)??;
        let hello = client.hello();
        if hello.machine.id != machine.id
            || hello.caller != caller
            || hello.projection != Projection::Interface
        {
            return Err(ControlError::UnknownOwner);
        }
        match verify_server_instance(&self.config, hello.instance_id).await {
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
        let Some(io) = timeout(CONNECT_TIMEOUT, connect_existing(&self.config)).await?? else {
            return if server_lease_held(&self.config).await? {
                Err(ControlError::OwnerUnavailable)
            } else {
                Ok(None)
            };
        };
        let client = timeout(CONNECT_TIMEOUT, ChannelClient::connect(io, self.hello())).await??;
        self.verify(&client).await?;
        Ok(Some(client))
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

    /// Explicit, host-only startup using a known executable of the caller's
    /// isolated same-revision bundle. Installed bundle selection and legacy
    /// writer admission belong to the later migration gate.
    #[cfg(unix)]
    pub async fn start_or_join(&self, executable: &Path) -> Result<ChannelClient, ControlError> {
        if !executable.is_absolute() || device::config_dir().as_ref() != Some(&self.config) {
            return Err(ControlError::InvalidBootstrap);
        }
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            match self.join_only().await {
                Ok(Some(client)) => return running(client).await,
                Ok(None) => break,
                // A concurrent launch can own the endpoint lease before it
                // has bound the socket. Wait without launching another owner.
                Err(ControlError::OwnerUnavailable) if Instant::now() < deadline => {
                    sleep(Duration::from_millis(30)).await;
                }
                Err(error) => return Err(error),
            }
        }

        // The existing server bridge invokes the startup lock and supervisor
        // only when necessary, and retains the startup connection until it
        // obtains its own socket. Keep the authenticated bootstrap channel
        // alive while connecting the direct client, then retire the helper.
        let mut child = Command::new(executable)
            .arg("stdio-bridge")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(ControlError::Bootstrap)?;
        let output = child.stdout.take().expect("piped bootstrap stdout");
        let input = child.stdin.take().expect("piped bootstrap stdin");
        let mut output = BufReader::new(output);
        wait_for_ready(&mut output, BOOTSTRAP_TIMEOUT)
            .await
            .map_err(ControlError::Bootstrap)?;
        let bootstrap = timeout(
            CONNECT_TIMEOUT,
            ChannelClient::connect(join(output, input), self.hello()),
        )
        .await??;
        self.verify(&bootstrap).await?;
        let direct = self
            .join_only()
            .await?
            .ok_or(ControlError::OwnerUnavailable)?;
        if direct.hello().instance_id != bootstrap.hello().instance_id {
            return Err(ControlError::UnknownOwner);
        }
        let direct = running(direct).await?;
        drop(bootstrap);
        // The bridge should exit on EOF, but its shutdown cannot affect the
        // already authenticated direct client or the manager-owned server.
        match timeout(CONNECT_TIMEOUT, child.wait()).await {
            Ok(result) => {
                result.map_err(ControlError::Bootstrap)?;
            }
            Err(_) => child.kill().await.map_err(ControlError::Bootstrap)?,
        }
        Ok(direct)
    }
}

#[cfg(unix)]
async fn running(client: ChannelClient) -> Result<ChannelClient, ControlError> {
    if status(&client).await?.stopping {
        return Err(ControlError::Stopping);
    }
    Ok(client)
}
