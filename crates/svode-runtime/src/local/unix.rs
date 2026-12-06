//! Unix byte channels and installation/project ownership leases.

use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions};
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

use crate::Connection;
use crate::identity::RuntimeHost;

use super::owner::{self, LockedFile};
use super::{
    CONNECT_TIMEOUT, LocalError, LocalOwner, Placement, RETRY_INTERVAL, agent_endpoint,
    try_exclusive,
};

#[derive(Clone)]
pub(super) struct StateDir {
    path: PathBuf,
    pub(super) uid: u32,
}

impl StateDir {
    pub(super) fn open(config: &Path) -> Result<Self, LocalError> {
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

    fn socket(&self, name: &str) -> Result<PathBuf, LocalError> {
        let path = self.path.join(name);
        SocketAddr::from_pathname(&path).map_err(|_| LocalError::SocketPath(path.clone()))?;
        Ok(path)
    }

    pub(super) fn lock_file(&self, name: &str, create: bool) -> Result<File, LocalError> {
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

    pub(super) fn owner_record(
        &self,
        file: &File,
        _name: &str,
        _create: bool,
    ) -> Result<File, LocalError> {
        Ok(file.try_clone()?)
    }

    fn verify_socket(&self, path: &Path, info: &Metadata) -> Result<(), LocalError> {
        if info.uid() != self.uid || !info.file_type().is_socket() {
            return Err(LocalError::UnsafePath(path.to_path_buf()));
        }
        Ok(())
    }

    async fn connect(&self, name: &str) -> Result<UnixStream, LocalError> {
        let path = self.socket(name)?;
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

/// The result of an explicit attempt to start the installation's separate runtime.
pub enum LocalStart {
    Serve(Box<LocalListener>),
    Connected(UnixStream),
}

/// Join a running local runtime. This path never elects or starts a server.
pub async fn connect(config_dir: &Path) -> Result<UnixStream, LocalError> {
    let config = config_dir.to_owned();
    let dir = tokio::task::spawn_blocking(move || StateDir::existing(&config)).await??;
    dir.connect("s").await
}

/// Read-only evidence of a live elected server and its announced instance.
pub(super) async fn verify_server_instance(
    config_dir: &Path,
    instance: uuid::Uuid,
) -> Result<bool, LocalError> {
    let config = config_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let dir = StateDir::existing(&config)?;
        let election = dir.lock_file("d", false)?;
        if try_exclusive(&election)? {
            LockedFile::new(election).release()?;
            return Ok(false);
        }
        owner::instance_alive(&dir, instance)
    })
    .await?
}

/// Checks the server election lease, including startup and shutdown when a
/// listener may be bound but cannot answer a handshake.
pub async fn server_lease_held(config_dir: &Path) -> Result<bool, LocalError> {
    let config = config_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        match StateDir::existing(&config).and_then(|dir| dir.lock_file("d", false)) {
            Ok(lease) => {
                if try_exclusive(&lease)? {
                    LockedFile::new(lease).release()?;
                    Ok(false)
                } else {
                    Ok(true)
                }
            }
            Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    })
    .await?
}

/// Serializes explicit launch requests and their manager configuration.
pub struct LocalStartup {
    _lock: LockedFile,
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
            _lock: LockedFile::new(lock),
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
    dir.socket("s")?;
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
        match dir.connect("s").await {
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

        let owner = LocalOwner::new(host, dir.clone(), Placement::Standalone, Some(election))?;
        let (listener, socket) = bind_socket(&dir, "s")?;
        Ok(Some(Self {
            listener,
            socket,
            owner,
        }))
    }
}

/// The caller holds the endpoint election lease. The private directory protects
/// the socket while its permissions are being established. Refuse unexpected
/// files rather than replacing them.
fn bind_socket(dir: &StateDir, name: &str) -> Result<(StdListener, SocketFile), LocalError> {
    let path = dir.socket(name)?;
    match fs::symlink_metadata(&path) {
        Ok(info) => {
            dir.verify_socket(&path, &info)?;
            fs::remove_file(&path)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = StdListener::bind(&path)?;
    let socket = SocketFile { path };
    fs::set_permissions(&socket.path, Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok((listener, socket))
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
        let stream = accept_owner(&self.listener, self.owner.uid()).await?;
        let channel = LeasedStream {
            stream,
            _lease: self.owner.clone(),
        };
        Ok((channel, self.host.embedded_connection()))
    }
}

/// The authenticated server stream keeps the elected instance alive while it drains.
pub type LocalChannel = LeasedStream<LocalOwner>;

pub struct LeasedStream<L> {
    stream: UnixStream,
    _lease: L,
}

impl<L: Unpin> AsyncRead for LeasedStream<L> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<L: Unpin> AsyncWrite for LeasedStream<L> {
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

async fn accept_owner(listener: &UnixListener, uid: u32) -> Result<UnixStream, LocalError> {
    loop {
        let (stream, _) = listener.accept().await?;
        match require_peer(&stream, uid) {
            Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotConnected => {
                // A client can abandon a startup probe before macOS supplies credentials.
                continue;
            }
            result => result?,
        }
        return Ok(stream);
    }
}

/// Each dormant Agent endpoint has its own lease; an accepted stream retains
/// it until its connection drains, exactly as the standalone interface owner
/// does. The two placements may coexist while serving distinct projects.
pub(super) type AgentStream = LeasedStream<Arc<LockedFile>>;

pub(super) struct AgentListener {
    listener: UnixListener,
    _socket: SocketFile,
    lease: Arc<LockedFile>,
    uid: u32,
}

impl AgentListener {
    pub(super) async fn bind(config: &Path, placement: Placement) -> Result<Self, LocalError> {
        let config = config.to_owned();
        let (listener, socket, lease, uid) = tokio::task::spawn_blocking(move || {
            let dir = StateDir::open(&config)?;
            let name = agent_endpoint(placement);
            let lock = dir.lock_file(&format!("{name}-lock"), true)?;
            if !try_exclusive(&lock)? {
                return Err(LocalError::OwnershipBusy);
            }
            let lease = Arc::new(LockedFile::new(lock));
            let (listener, socket) = bind_socket(&dir, name)?;
            Ok::<_, LocalError>((listener, socket, lease, dir.uid))
        })
        .await??;
        Ok(Self {
            listener: UnixListener::from_std(listener)?,
            _socket: socket,
            lease,
            uid,
        })
    }

    pub(super) async fn accept(&mut self) -> Result<AgentStream, LocalError> {
        let stream = accept_owner(&self.listener, self.uid).await?;
        Ok(LeasedStream {
            stream,
            _lease: self.lease.clone(),
        })
    }
}

pub(super) async fn connect_agent(
    config: &Path,
    placement: Placement,
) -> Result<UnixStream, LocalError> {
    let config = config.to_owned();
    let dir = tokio::task::spawn_blocking(move || StateDir::existing(&config)).await??;
    dir.connect(agent_endpoint(placement)).await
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

/// The directory identity, independent of its spellings, links and aliases.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct Folder {
    device: u64,
    inode: u64,
}

impl Folder {
    pub(super) fn read(project: &Path) -> Result<Self, LocalError> {
        let info = fs::metadata(project)?;
        if !info.is_dir() {
            return Err(LocalError::UnknownOwner(project.to_path_buf()));
        }
        Ok(Self {
            device: info.dev(),
            inode: info.ino(),
        })
    }

    pub(super) fn lock_name(self) -> String {
        format!("p-{:x}-{:x}", self.device, self.inode)
    }
}
