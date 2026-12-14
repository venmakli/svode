//! Unix byte channels and installation/project ownership leases.

use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener as StdListener};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{UnixListener, UnixStream};

use crate::Connection;
use crate::identity::RuntimeHost;
use crate::locked_file::LockedFile;
use svode_core::process::native_sources::{NativeProcessObservation, observe_same_account_process};

use super::owner;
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
        svode_core::runtime::device::create_config_dir(config)?;
        let directory = Self::inspect_config(config)?;
        match DirBuilder::new().mode(0o700).create(&directory.path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        directory.verify_directory()
    }

    pub(super) fn existing(config: &Path) -> Result<Self, LocalError> {
        Self::inspect_config(config)?.verify_directory()
    }

    pub(super) fn directory(&self) -> &Path {
        &self.path
    }

    pub(super) fn physical_folder(&self) -> Result<Folder, LocalError> {
        Folder::read(self.directory())
    }

    pub(super) fn matches_lock(&self, name: &str, held: &File) -> Result<bool, LocalError> {
        let current = self.lock_file(name, false)?;
        let held = held.metadata()?;
        let current = current.metadata()?;
        Ok((held.dev(), held.ino()) == (current.dev(), current.ino()))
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

/// Read the actual kernel peer PID, not a PID supplied by the client's
/// protocol, environment or args. An effective delegated PID is not the
/// exact originating peer on macOS.
fn native_peer_pid(stream: &UnixStream, uid: u32) -> Option<libc::pid_t> {
    let credentials = stream.peer_cred().ok()?;
    if credentials.uid() != uid {
        return None;
    }
    let pid = credentials.pid().filter(|pid| *pid > 0)?;
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let mut actual: libc::pid_t = 0;
        let mut len = std::mem::size_of_val(&actual) as libc::socklen_t;
        // SAFETY: actual accepted stream, writable native pid_t/length.
        let status = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut actual as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if status != 0 || len as usize != std::mem::size_of_val(&actual) || actual != pid {
            return None;
        }
    }
    Some(pid)
}

pub(super) fn observe_native_peer(
    stream: &UnixStream,
    uid: u32,
) -> Option<NativeProcessObservation> {
    let pid = native_peer_pid(stream, uid)?;
    let observation = observe_same_account_process(pid)?;
    (native_peer_pid(stream, uid) == Some(pid) && observation.is_current()).then_some(observation)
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
        let Some(owner) = owner::try_elect(host, &dir)? else {
            return Ok(None);
        };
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
        let acceptance = Arc::new(());
        let connection = Connection::accepted_local_interface(&self.host, &acceptance);
        let channel = LeasedStream {
            stream,
            _lease: self.owner.clone(),
            native_peer: None,
            _local_interface_acceptance: Some(acceptance),
        };
        Ok((channel, connection))
    }
}

/// The authenticated server stream keeps the elected instance alive while it drains.
pub type LocalChannel = LeasedStream<LocalOwner>;

pub struct LeasedStream<L> {
    stream: UnixStream,
    _lease: L,
    // Immutable accept-time observation; never refresh it from a saved PID
    // after the actual connecting process has left or changed generation.
    native_peer: Option<(u32, NativeProcessObservation)>,
    // The accepted Connection only observes this exact stream lifetime.
    _local_interface_acceptance: Option<Arc<()>>,
}

impl<L> LeasedStream<L> {
    pub(super) fn native_peer(&self) -> Option<&NativeProcessObservation> {
        let (uid, observation) = self.native_peer.as_ref()?;
        (native_peer_pid(&self.stream, *uid) == Some(observation.pid())
            && observation.is_current()
            && native_peer_pid(&self.stream, *uid) == Some(observation.pid()))
        .then_some(observation)
    }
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

/// A non-reading duplicate of the same accepted socket, solely to repeat
/// the native peer observation while the original stream is in R2. It is
/// not an independent connection: the serving lifetime revokes it.
pub(super) struct AgentPeerProbe {
    socket: std::sync::Weak<UnixStream>,
    uid: u32,
    observation: NativeProcessObservation,
}

impl AgentPeerProbe {
    pub(super) fn native_peer(&self) -> Option<&NativeProcessObservation> {
        let socket = self.socket.upgrade()?;
        (native_peer_pid(&socket, self.uid) == Some(self.observation.pid())
            && self.observation.is_current()
            && native_peer_pid(&socket, self.uid) == Some(self.observation.pid()))
        .then_some(&self.observation)
    }
}

impl AgentStream {
    pub(super) fn peer_probe(
        &self,
    ) -> Result<Option<(Arc<UnixStream>, AgentPeerProbe)>, LocalError> {
        use std::os::fd::AsFd;
        let Some(observation) = self.native_peer() else {
            return Ok(None);
        };
        let (uid, _) = self.native_peer.as_ref().expect("observed native peer");
        let descriptor = self.stream.as_fd().try_clone_to_owned()?;
        let socket = Arc::new(UnixStream::from_std(std::os::unix::net::UnixStream::from(
            descriptor,
        ))?);
        let observation = AgentPeerProbe {
            socket: Arc::downgrade(&socket),
            uid: *uid,
            observation: observation.clone(),
        };
        Ok(Some((socket, observation)))
    }
}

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
        let native_peer = observe_native_peer(&stream, self.uid).map(|peer| (self.uid, peer));
        Ok(LeasedStream {
            stream,
            _lease: self.lease.clone(),
            native_peer,
            _local_interface_acceptance: None,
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

    #[test]
    fn fresh_state_dir_under_group_writable_umask() {
        const ROOT: &str = "SVODE_STATE_DIR_UMASK_TEST_ROOT";
        if let Some(root) = std::env::var_os(ROOT) {
            let config = PathBuf::from(root).join("nested").join("config");
            StateDir::open(&config).unwrap();
            return;
        }
        let fixture = tempfile::tempdir().unwrap();
        // Only this independent process changes its umask.
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "umask 0002; exec \"$@\"", "state-dir-umask"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "local::unix::tests::fresh_state_dir_under_group_writable_umask",
            ])
            .env(ROOT, fixture.path())
            .status()
            .unwrap();
        assert!(status.success());
        let parent = fixture.path().join("nested");
        let config = parent.join("config");
        for directory in [parent, config.clone(), config.join(".rt")] {
            assert_eq!(
                fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn existing_config_permissions_are_never_repaired_by_admission() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        fs::create_dir(&config).unwrap();
        let mode = || fs::metadata(&config).unwrap().permissions().mode() & 0o777;

        fs::set_permissions(&config, Permissions::from_mode(0o775)).unwrap();
        assert!(matches!(
            StateDir::open(&config),
            Err(LocalError::UnsafePath(path)) if path == config
        ));
        assert_eq!(mode(), 0o775);
        assert!(!config.join(".rt").exists());

        fs::set_permissions(&config, Permissions::from_mode(0o750)).unwrap();
        StateDir::open(&config).unwrap();
        assert_eq!(mode(), 0o750);
        assert_eq!(
            fs::metadata(config.join(".rt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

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
        Self::from_metadata(&fs::metadata(project)?)
            .ok_or_else(|| LocalError::UnknownOwner(project.to_path_buf()))
    }

    pub(super) fn from_metadata(info: &Metadata) -> Option<Self> {
        info.is_dir().then(|| Self {
            device: info.dev(),
            inode: info.ino(),
        })
    }

    pub(super) fn lock_name(self) -> String {
        format!("p-{:x}-{:x}", self.device, self.inode)
    }
}
