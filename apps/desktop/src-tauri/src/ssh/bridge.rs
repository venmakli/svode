//! SSH stdio is only the transport. The common R2 preamble and channel own
//! framing, negotiation, authentication and all host requests.

use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use svode_core::{process::ProcessTree, runtime::identity::DeviceIdentity};
use svode_protocol::{ClientClass, ClientHello, SUPPORTED_GENERATIONS};
use svode_runtime::channel::{ChannelClient, ChannelError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader, ReadBuf};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::client::{Client, valid_address};
use super::inspection::SshError;
use crate::runtime::remote::{
    copy::CopyConnector,
    status::{ConnectionFailure, ConnectionPhase},
};

pub(super) fn command(join_only: bool) -> String {
    super::server_command(
        "",
        if join_only {
            "stdio-bridge --join-only"
        } else {
            "stdio-bridge"
        },
    )
}
const JOIN_READY_TIMEOUT: Duration = Duration::from_secs(20);

const READY_TIMEOUT: Duration = Duration::from_secs(120);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct BridgeIo {
    read: BufReader<ChildStdout>,
    write: ChildStdin,
    // The channel owns the child and the private master it depends on.
    _tree: ProcessTree,
    _master: Option<Arc<Mutex<ProcessTree>>>,
    _client: Arc<Client>,
    stderr: JoinHandle<()>,
    diagnostic: Arc<Mutex<Vec<u8>>>,
}

impl BridgeIo {
    pub(super) fn new(
        mut tree: ProcessTree,
        client: Arc<Client>,
        master: Option<Arc<Mutex<ProcessTree>>>,
    ) -> Self {
        let read = BufReader::new(tree.child().stdout.take().expect("SSH stdout"));
        let write = tree.child().stdin.take().expect("SSH stdin");
        let mut stderr = tree.child().stderr.take().expect("SSH stderr");
        let diagnostic = Arc::new(Mutex::new(Vec::new()));
        let stderr = tokio::spawn({
            let diagnostic = diagnostic.clone();
            async move {
                let mut buffer = [0u8; 4096];
                while let Ok(count) = stderr.read(&mut buffer).await {
                    if count == 0 {
                        break;
                    }
                    let mut saved = diagnostic.lock().unwrap();
                    let remaining = (64 * 1024usize).saturating_sub(saved.len());
                    saved.extend_from_slice(&buffer[..count.min(remaining)]);
                }
            }
        });
        Self {
            read,
            write,
            _tree: tree,
            _master: master,
            _client: client,
            stderr,
            diagnostic,
        }
    }

    pub(super) async fn connect(
        self,
        device: DeviceIdentity,
        expected: Option<Uuid>,
    ) -> Result<ChannelClient, ConnectError> {
        self.connect_with_timeout(device, expected, READY_TIMEOUT)
            .await
    }

    async fn connect_with_timeout(
        mut self,
        device: DeviceIdentity,
        expected: Option<Uuid>,
        ready_timeout: Duration,
    ) -> Result<ChannelClient, ConnectError> {
        if let Err(error) =
            svode_runtime::ssh_bridge::wait_for_ready(&mut self.read, ready_timeout).await
        {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                let _ = tokio::time::timeout(Duration::from_secs(1), &mut self.stderr).await;
            }
            let diagnostic = String::from_utf8_lossy(&self.diagnostic.lock().unwrap())
                .trim()
                .to_owned();
            return Err(ConnectError::Ssh(SshError::new(
                "SSH_BRIDGE_FAILED",
                format!("{error}: {diagnostic}"),
            )));
        }
        tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            ChannelClient::connect_owner(
                self,
                ClientHello {
                    client_class: ClientClass::Desktop,
                    build: env!("CARGO_PKG_VERSION").into(),
                    generations: SUPPORTED_GENERATIONS,
                },
                device,
                expected,
            ),
        )
        .await
        .map_err(|_| {
            ConnectError::Ssh(SshError::new(
                "SSH_BRIDGE_FAILED",
                "The host did not answer the runtime handshake.",
            ))
        })?
        .map_err(ConnectError::Channel)
    }
}

impl Drop for BridgeIo {
    fn drop(&mut self) {
        self.stderr.abort();
    }
}

impl AsyncRead for BridgeIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.read).poll_read(cx, buf)
    }
}
impl AsyncWrite for BridgeIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.write).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.write).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.write).poll_shutdown(cx)
    }
}

pub(super) enum ConnectError {
    Ssh(SshError),
    Channel(ChannelError),
}

/// The connector stored by the chosen copy only creates a strict, noninteractive
/// join-only bridge. It never runs the installer or uses an existing arbitrary
/// OpenSSH multiplex socket. Client/BridgeIo own all temporary files/processes.
pub(super) fn reconnect_connector(
    app: tauri::AppHandle,
    device: DeviceIdentity,
    expected: Uuid,
) -> CopyConnector {
    use tauri::Manager;
    Arc::new(move || {
        let app = app.clone();
        let device = device.clone();
        Box::pin(async move {
            let handle = app.clone();
            let target = tokio::task::spawn_blocking(move || {
                handle
                    .state::<super::catalog::MachineCatalog>()
                    .saved_machine(expected)
            })
            .await
            .map_err(|error| {
                ConnectionFailure::transport(ConnectionPhase::Rejected, error.to_string())
            })?
            .map_err(|error| {
                ConnectionFailure::transport(ConnectionPhase::MachineRemoved, error.message)
            })?;
            if let Some(phase) = app
                .state::<crate::runtime::remote::RemoteRoutes>()
                .machine_phase(expected)
            {
                return Err(ConnectionFailure::transport(
                    phase,
                    "Disconnected on this Desktop".into(),
                ));
            }
            let channel = join(target.address.clone(), device, expected).await?;
            if let Some(phase) = app
                .state::<crate::runtime::remote::RemoteRoutes>()
                .machine_phase(expected)
            {
                channel.disconnect();
                return Err(ConnectionFailure::transport(
                    phase,
                    "Disconnected on this Desktop".into(),
                ));
            }
            let current = app
                .state::<super::catalog::MachineCatalog>()
                .saved_machine(expected)
                .map_err(|error| {
                    ConnectionFailure::transport(ConnectionPhase::MachineRemoved, error.message)
                })?;
            if current.address != target.address {
                channel.disconnect();
                return Err(ConnectionFailure::transport(
                    ConnectionPhase::Reconnecting,
                    "The saved machine address changed.".into(),
                ));
            }
            Ok(channel)
        })
    })
}

pub(super) async fn join(
    address: String,
    device: DeviceIdentity,
    expected: Uuid,
) -> Result<ChannelClient, ConnectionFailure> {
    if !valid_address(&address) {
        return Err(ConnectionFailure::transport(
            ConnectionPhase::Rejected,
            "The saved SSH address is invalid.".to_owned(),
        ));
    }
    let client = Arc::new(Client::background().map_err(|error| {
        ConnectionFailure::transport(ConnectionPhase::Rejected, error.to_string())
    })?);
    let mut command = client.command(&address);
    command.arg(self::command(true));
    let tree = ProcessTree::spawn_without_terminal(&mut command).map_err(|error| {
        ConnectionFailure::transport(ConnectionPhase::HostUnavailable, error.to_string())
    })?;
    BridgeIo::new(tree, client, None)
        .connect_with_timeout(device, Some(expected), JOIN_READY_TIMEOUT)
        .await
        .map_err(|error| match error {
            ConnectError::Channel(error) => crate::runtime::remote::status::channel_failure(error),
            ConnectError::Ssh(error) => classify_join_failure(error.message),
        })
}

pub(super) fn classify_join_failure(diagnostic: String) -> ConnectionFailure {
    // OpenSSH's English diagnostic is forced on the local process and its
    // ProxyJump children. A network timeout is never evidence that runtime
    // stopped. Only the fixed join-only bridge's explicit report says so.
    let phase = if diagnostic.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || diagnostic.contains("POSSIBLE DNS SPOOFING DETECTED")
    {
        ConnectionPhase::Rejected
    } else if [
        svode_install::SERVER_BINARY,
        svode_install::LEGACY_SERVER_BINARY,
    ]
    .iter()
    .any(|name| {
        diagnostic.contains(&format!(
            "{name}: Svode runtime is not running. Connect explicitly to start it."
        ))
    }) {
        ConnectionPhase::RuntimeStopped
    } else if diagnostic.contains("Host key verification failed")
        || diagnostic.contains("Permission denied (")
        || diagnostic.contains("Permission denied, please try again")
        || diagnostic.contains("Too many authentication failures")
    {
        ConnectionPhase::NeedsLogin
    } else {
        ConnectionPhase::HostUnavailable
    };
    ConnectionFailure::transport(phase, diagnostic)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn join_errors_do_not_guess_that_a_network_failure_means_stopped() {
        for (diagnostic, expected) in [
            (
                "ssh: connect to host fixture port 22: Operation timed out",
                ConnectionPhase::HostUnavailable,
            ),
            (
                "The runtime bridge ended before the ready marker: svode-server: Svode runtime is not running. Connect explicitly to start it.",
                ConnectionPhase::RuntimeStopped,
            ),
            (
                "The runtime bridge ended before the ready marker: svode-remote-agent: Svode runtime is not running. Connect explicitly to start it.",
                ConnectionPhase::RuntimeStopped,
            ),
            (
                "fixture@host: Permission denied (publickey,password).",
                ConnectionPhase::NeedsLogin,
            ),
            (
                "No ED25519 host key is known for fixture and you have requested strict checking.\nHost key verification failed.",
                ConnectionPhase::NeedsLogin,
            ),
            (
                "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!\nHost key verification failed.",
                ConnectionPhase::Rejected,
            ),
            (
                "/bin/sh: svode-server: Permission denied",
                ConnectionPhase::HostUnavailable,
            ),
        ] {
            assert_eq!(classify_join_failure(diagnostic.into()).phase, expected);
        }
        assert!(command(true).ends_with("stdio-bridge --join-only'"));
    }

    #[tokio::test]
    async fn preamble_failure_preserves_join_only_stopped_evidence() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args(["-c", "printf '%s\n' 'svode-server: Svode runtime is not running. Connect explicitly to start it.' >&2; exit 1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let tree = ProcessTree::spawn_without_terminal(&mut command).unwrap();
        let io = BridgeIo::new(tree, Arc::new(Client::background().unwrap()), None);
        let result = io
            .connect_with_timeout(
                DeviceIdentity {
                    id: Uuid::nil(),
                    name: "fixture".into(),
                },
                Some(Uuid::nil()),
                Duration::from_secs(2),
            )
            .await;
        let Err(ConnectError::Ssh(error)) = result else {
            panic!("a stopped bridge does not reach handshake");
        };
        assert_eq!(
            classify_join_failure(error.message).phase,
            ConnectionPhase::RuntimeStopped
        );
    }

    #[tokio::test]
    async fn process_pipes_keep_bytes_after_ready_and_carry_bidirectional_io() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                "printf 'login shell noise\nSVODE-RUNTIME-READY\nframe'; cat",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let tree = ProcessTree::spawn_without_terminal(&mut command).unwrap();
        let stop = tree.stop();
        let mut io = BridgeIo::new(tree, Arc::new(Client::new().unwrap()), None);
        tokio::time::timeout(Duration::from_secs(3), async {
            svode_runtime::ssh_bridge::wait_for_ready(&mut io.read, READY_TIMEOUT)
                .await
                .unwrap();
            let mut frame = [0; 5];
            io.read_exact(&mut frame).await.unwrap();
            assert_eq!(&frame, b"frame");
            io.write_all(&[0, 3, 255, 10]).await.unwrap();
            let mut echo = [0; 4];
            io.read_exact(&mut echo).await.unwrap();
            assert_eq!(echo, [0, 3, 255, 10]);
        })
        .await
        .unwrap();
        drop(io);
        // The owner's drop ends its tree; a stale cancel handle is harmless.
        stop.kill();
    }
}
