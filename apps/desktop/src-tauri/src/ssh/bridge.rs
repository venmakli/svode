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
use svode_runtime::channel::{
    ChannelClient, ChannelError, ClientClass, ClientHello, SUPPORTED_GENERATIONS,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader, ReadBuf};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::client::Client;
use super::inspection::SshError;

pub(super) const COMMAND: &str =
    r#"/bin/sh -c 'exec "$HOME/.svode/current/bin/svode-remote-agent" stdio-bridge'"#;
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
        mut self,
        device: DeviceIdentity,
        expected: Option<Uuid>,
    ) -> Result<ChannelClient, ConnectError> {
        if let Err(error) =
            svode_runtime::ssh_bridge::wait_for_ready(&mut self.read, READY_TIMEOUT).await
        {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                let _ = tokio::time::timeout(Duration::from_millis(200), &mut self.stderr).await;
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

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
