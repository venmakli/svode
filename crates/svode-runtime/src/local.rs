//! Private Unix transport and the installation's runtime ownership files.

mod owner;

use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener as StdListener};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

use crate::Connection;
use crate::identity::RuntimeHost;

pub use owner::{LocalOwner, OwnerIdentity, Placement, ProjectLease};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, thiserror::Error)]
pub enum LocalError {
    #[error("Local runtime I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("The local runtime path is not private to this account: {0}")]
    UnsafePath(PathBuf),
    #[error("The local runtime socket path is invalid or exceeds the OS pathname limit: {0}")]
    SocketPath(PathBuf),
    #[error("The local runtime socket peer belongs to a different OS account")]
    WrongPeer,
    #[error("The running local runtime did not make its socket available: {0}")]
    Unavailable(io::Error),
    #[error("Another runtime is updating local ownership")]
    OwnershipBusy,
    #[error("Project is already served by {placement}", placement = .0.placement)]
    ProjectOwned(OwnerIdentity),
    #[error("Cannot verify the current owner of {0}")]
    UnknownOwner(PathBuf),
    #[error("The project ownership claim is for a different folder: {0}")]
    WrongProject(PathBuf),
    #[error("The runtime instance is already registered: {0}")]
    DuplicateInstance(Uuid),
    #[error("The local runtime filesystem task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

#[derive(Clone)]
struct StateDir {
    path: PathBuf,
    uid: u32,
}

impl StateDir {
    fn open(config: &Path) -> Result<Self, LocalError> {
        fs::create_dir_all(config)?;
        let directory = Self::inspect_config(config)?;
        match DirBuilder::new().mode(0o700).create(&directory.path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        directory.verify_directory()
    }

    fn existing(config: &Path) -> Result<Self, LocalError> {
        Self::inspect_config(config)?.verify_directory()
    }

    fn inspect_config(config: &Path) -> Result<Self, LocalError> {
        // SAFETY: geteuid takes no parameters and cannot fail.
        let uid = unsafe { libc::geteuid() };
        let info = fs::metadata(config)?;
        if info.uid() != uid || info.mode() & 0o022 != 0 {
            return Err(LocalError::UnsafePath(config.to_path_buf()));
        }
        Ok(Self {
            path: config.join(".rt"),
            uid,
        })
    }

    fn verify_directory(self) -> Result<Self, LocalError> {
        let info = fs::symlink_metadata(&self.path)?;
        self.verify(&self.path, &info, Metadata::is_dir)?;
        Ok(self)
    }

    fn verify(
        &self,
        path: &Path,
        info: &Metadata,
        kind: impl FnOnce(&Metadata) -> bool,
    ) -> Result<(), LocalError> {
        if info.uid() != self.uid || info.mode() & 0o077 != 0 || !kind(info) {
            return Err(LocalError::UnsafePath(path.to_path_buf()));
        }
        Ok(())
    }

    fn socket(&self) -> Result<PathBuf, LocalError> {
        let path = self.path.join("s");
        SocketAddr::from_pathname(&path).map_err(|_| LocalError::SocketPath(path.clone()))?;
        Ok(path)
    }

    fn lock_file(&self, name: &str, create: bool) -> Result<File, LocalError> {
        let path = self.path.join(name);
        // Refuse symlinks and don't block on an unexpected FIFO.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        self.verify(&path, &file.metadata()?, |info| {
            info.is_file() && info.nlink() == 1
        })?;
        Ok(file)
    }

    fn verify_socket(&self, path: &Path, info: &Metadata) -> Result<(), LocalError> {
        if info.uid() != self.uid || !info.file_type().is_socket() {
            return Err(LocalError::UnsafePath(path.to_path_buf()));
        }
        Ok(())
    }

    async fn connect(&self) -> Result<UnixStream, LocalError> {
        let path = self.socket()?;
        // An election winner can bind before chmod. The private parent
        // already excludes other accounts during that interval.
        self.verify_socket(&path, &fs::symlink_metadata(&path)?)?;
        let stream = UnixStream::connect(&path).await?;
        require_peer(&stream, self.uid)?;
        Ok(stream)
    }
}

fn require_peer(stream: &UnixStream, uid: u32) -> Result<(), LocalError> {
    if stream.peer_cred()?.uid() != uid {
        return Err(LocalError::WrongPeer);
    }
    Ok(())
}

fn try_exclusive(file: &File) -> Result<bool, LocalError> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// The result of an explicit attempt to start the installation's separate runtime.
pub enum LocalStart {
    Serve(Box<LocalListener>),
    Connected(UnixStream),
}

/// Join a running local runtime. This path never elects or starts a server.
pub async fn connect(config_dir: &Path) -> Result<UnixStream, LocalError> {
    let config = config_dir.to_owned();
    let dir = tokio::task::spawn_blocking(move || StateDir::existing(&config)).await??;
    dir.connect().await
}

/// Checks the server election lease, including startup and shutdown when a
/// listener may be bound but cannot answer a handshake.
pub async fn server_lease_held(config_dir: &Path) -> Result<bool, LocalError> {
    let config = config_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        match StateDir::existing(&config).and_then(|dir| dir.lock_file("d", false)) {
            Ok(lease) => Ok(!try_exclusive(&lease)?),
            Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    })
    .await?
}

/// Serializes explicit launch requests and their manager configuration.
pub struct LocalStartup {
    _lock: File,
    dir: PathBuf,
}

impl LocalStartup {
    pub fn directory(&self) -> &Path {
        &self.dir
    }
}

pub async fn lock_startup(config_dir: &Path) -> Result<LocalStartup, LocalError> {
    startup_lock(config_dir, Duration::from_secs(20)).await
}

/// A running operation must not wait for a startup command that may be
/// waiting for this runtime to retire.
pub async fn try_lock_startup(config_dir: &Path) -> Result<LocalStartup, LocalError> {
    startup_lock(config_dir, Duration::ZERO).await
}

async fn startup_lock(config_dir: &Path, timeout: Duration) -> Result<LocalStartup, LocalError> {
    let config = config_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let dir = StateDir::open(&config)?;
        let lock = dir.lock_file("start", true)?;
        let deadline = Instant::now() + timeout;
        while !try_exclusive(&lock)? {
            if Instant::now() >= deadline {
                return Err(LocalError::OwnershipBusy);
            }
            std::thread::sleep(RETRY_INTERVAL);
        }
        Ok(LocalStartup {
            _lock: lock,
            dir: dir.path,
        })
    })
    .await?
}

/// Elect a single listener or attach to the current owner. A contender may
/// see the election lock before the winner has bound its socket.
pub async fn start_or_connect(host: Arc<RuntimeHost>) -> Result<LocalStart, LocalError> {
    let config = host.config_dir().to_owned();
    let dir = tokio::task::spawn_blocking(move || StateDir::open(&config)).await??;
    dir.socket()?;
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        let try_dir = dir.clone();
        let server = host.clone();
        let bound =
            tokio::task::spawn_blocking(move || BoundSocket::try_bind(&server, try_dir)).await??;
        if let Some(bound) = bound {
            return Ok(LocalStart::Serve(Box::new(LocalListener::new(
                host, bound,
            )?)));
        }
        match dir.connect().await {
            Ok(stream) => return Ok(LocalStart::Connected(stream)),
            Err(LocalError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(LocalError::Unavailable(error));
                }
                tokio::time::sleep(RETRY_INTERVAL).await;
            }
            Err(error) => return Err(error),
        }
    }
}

struct BoundSocket {
    listener: StdListener,
    socket: SocketFile,
    owner: LocalOwner,
}

impl BoundSocket {
    fn try_bind(host: &RuntimeHost, dir: StateDir) -> Result<Option<Self>, LocalError> {
        let election = dir.lock_file("d", true)?;
        if !try_exclusive(&election)? {
            return Ok(None);
        }

        let path = dir.socket()?;
        // The directory protects an only-partly configured socket. Only the
        // election winner may unlink one left by a terminated process.
        match fs::symlink_metadata(&path) {
            Ok(info) => {
                // A process may have died between bind and chmod.
                dir.verify_socket(&path, &info)?;
                fs::remove_file(&path)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let owner = LocalOwner::new(host, dir, Placement::Standalone, Some(election))?;
        let listener = StdListener::bind(&path)?;
        let socket = SocketFile { path };
        fs::set_permissions(&socket.path, Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Some(Self {
            listener,
            socket,
            owner,
        }))
    }
}

struct SocketFile {
    path: PathBuf,
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// A running installation server. The socket and election lock remain held
/// until the listener and any work using its owner have been released.
pub struct LocalListener {
    listener: UnixListener,
    _socket: SocketFile,
    owner: LocalOwner,
    host: Arc<RuntimeHost>,
}

impl LocalListener {
    fn new(host: Arc<RuntimeHost>, bound: BoundSocket) -> Result<Self, LocalError> {
        Ok(Self {
            listener: UnixListener::from_std(bound.listener)?,
            _socket: bound.socket,
            owner: bound.owner,
            host,
        })
    }

    pub fn owner(&self) -> &LocalOwner {
        &self.owner
    }

    /// A connection can reach the shared protocol only after the OS peer's
    /// account has been verified. The client hello confers no privileges.
    pub async fn accept(&self) -> Result<(LocalChannel, Connection), LocalError> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            match require_peer(&stream, self.owner.uid()) {
                Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotConnected => {
                    // A client can abandon a startup probe before macOS
                    // supplies its peer credentials.
                    continue;
                }
                result => result?,
            }
            let channel = LocalChannel {
                stream,
                _owner: self.owner.clone(),
            };
            return Ok((channel, self.host.embedded_connection()));
        }
    }
}

/// The authenticated server stream keeps the elected instance alive while it drains.
pub struct LocalChannel {
    stream: UnixStream,
    _owner: LocalOwner,
}

impl AsyncRead for LocalChannel {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for LocalChannel {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn authenticate_kernel_peer_before_trusting_local_channel() {
        let (first, second) = UnixStream::pair().unwrap();
        // SAFETY: geteuid takes no parameters and cannot fail.
        let uid = unsafe { libc::geteuid() };
        assert!(require_peer(&first, uid).is_ok());
        assert!(matches!(
            require_peer(&second, uid ^ 1),
            Err(LocalError::WrongPeer)
        ));
    }
}
