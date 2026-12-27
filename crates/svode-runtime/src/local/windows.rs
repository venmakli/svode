//! Windows local byte channels. Named pipes exist only in the OS namespace;
//! the installation path and account qualify this internal endpoint.
use std::{
    ffi::c_void,
    future::Future,
    io,
    mem::{size_of, size_of_val},
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::Path,
    pin::Pin,
    ptr::null_mut,
    sync::Arc,
    task::{Context, Poll},
};

use futures_util::stream::{FuturesUnordered, StreamExt};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions},
    time::{Instant, sleep, timeout_at},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY, HANDLE,
        LocalFree,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SE_FILE_OBJECT,
        },
        GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf,
        SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::{
        Pipes::{GetNamedPipeServerProcessId, ImpersonateNamedPipeClient},
        Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken},
    },
};

use crate::{Connection, identity::RuntimeHost};

use super::{
    CONNECT_TIMEOUT, LocalError, LocalOwner, Placement, RETRY_INTERVAL, agent_endpoint, owner,
};

#[path = "windows_owner.rs"]
mod windows_owner;
pub(in crate::local) use windows_owner::profile;
pub(super) use windows_owner::{Folder, StateDir};

struct Token(HANDLE);
impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: this guard owns the non-pseudo token handle.
        unsafe { CloseHandle(self.0) };
    }
}

struct LocalAllocation(*mut c_void);
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: the allocation was returned by a Win32 security API and is owned by this guard.
        unsafe { LocalFree(self.0) };
    }
}

fn checked(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn sid_string(sid: PSID) -> io::Result<String> {
    if sid.is_null() {
        return Err(io::Error::other("OS identity unavailable"));
    }
    let mut string = null_mut();
    // SAFETY: the caller keeps the OS allocation containing the SID alive.
    checked(unsafe { ConvertSidToStringSidW(sid, &mut string) })?;
    let _allocation = LocalAllocation(string.cast());
    let mut count = 0;
    // SAFETY: ConvertSidToStringSidW returned an allocated NUL-terminated UTF-16 string.
    unsafe {
        while *string.add(count) != 0 {
            count += 1;
        }
        String::from_utf16(std::slice::from_raw_parts(string, count)).map_err(io::Error::other)
    }
}

fn token_sid(token: Token) -> io::Result<String> {
    let mut length = 0;
    // SAFETY: this is the documented size query, with a valid output length pointer.
    let failed = unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut length) };
    if failed != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        || length < size_of::<TOKEN_USER>() as u32
    {
        return Err(io::Error::other("TokenUser size unavailable"));
    }
    // Native alignment and sufficient storage for the complete TOKEN_USER and SID.
    let mut words = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the allocation is aligned, writable and valid for the reported size.
    checked(unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            words.as_mut_ptr().cast(),
            size_of_val(&words[..]) as u32,
            &mut length,
        )
    })?;
    // SAFETY: GetTokenInformation initialized the aligned TOKEN_USER and its SID in words.
    sid_string(unsafe { (*(words.as_ptr().cast::<TOKEN_USER>())).User.Sid })
}

fn owner_sid() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: this queries the current process token and initializes the output handle.
    checked(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
    token_sid(Token(token))
}

fn peer_sid(pipe: &NamedPipeServer) -> io::Result<String> {
    // SAFETY: called synchronously after reading the client's first byte on this pipe.
    checked(unsafe { ImpersonateNamedPipeClient(pipe.as_raw_handle()) })?;
    let mut token = null_mut();
    // SAFETY: query, but do not execute work as, the impersonated peer.
    let result =
        checked(unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) });
    // SAFETY: this reverts the thread impersonation before any await, allocation
    // from the peer token, or product code can run. Fail closed if reverting fails.
    if unsafe { RevertToSelf() } == 0 {
        std::process::abort();
    }
    result?;
    token_sid(Token(token))
}

fn pipe_owner_sid(pipe: &NamedPipeClient) -> io::Result<String> {
    let mut sid = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the pipe handle is valid; the security APIs allocate the descriptor
    // and return the owner SID within that allocation.
    let result = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut sid,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result as i32));
    }
    let _allocation = LocalAllocation(descriptor);
    sid_string(sid)
}

fn require_sid(actual: &str, expected: &str) -> Result<(), LocalError> {
    if actual != expected {
        return Err(LocalError::WrongPeer);
    }
    Ok(())
}

struct Endpoint {
    name: String,
    owner: String,
    pending_limit: usize,
}

// An installed Interface client opens its pipe before verifying the server
// image. A Home refresh can start several such checks per project at once.
// Bound those in-flight reads separately from the Agent endpoint and from
// admitted clients. Each pipe still gets the original first-byte deadline.
const MAX_PENDING_INTERFACE_PEERS: usize = 16;
const MAX_PENDING_AGENT_PEERS: usize = 4;

impl Endpoint {
    async fn for_agent(config: &Path, placement: Placement) -> Result<Self, LocalError> {
        Self::new(config, agent_endpoint(placement), MAX_PENDING_AGENT_PEERS).await
    }

    async fn for_interface(config: &Path) -> Result<Self, LocalError> {
        Self::new(config, "s", MAX_PENDING_INTERFACE_PEERS).await
    }

    async fn new(
        config: &Path,
        role: &'static str,
        pending_limit: usize,
    ) -> Result<Self, LocalError> {
        let config = config.to_owned();
        tokio::task::spawn_blocking(move || {
            let config = config.canonicalize()?;
            let owner = owner_sid()?;
            let mut digest = Sha256::new();
            digest.update(owner.as_bytes());
            digest.update([0]);
            for unit in config.as_os_str().encode_wide() {
                digest.update(unit.to_le_bytes());
            }
            let name = format!(r"\\.\pipe\svode-r2-{role}-{:x}", digest.finalize());
            Ok(Self {
                name,
                owner,
                pending_limit,
            })
        })
        .await?
    }

    fn server(&self, first: bool) -> io::Result<NamedPipeServer> {
        // Specify the user SID as owner as well as the only DACL trustee. The
        // client can then verify the actual opened pipe object's OS owner even
        // when the owning account created the pipe with an elevated token.
        let sddl: Vec<u16> = format!("O:{}D:P(A;;GA;;;{})", self.owner, self.owner)
            .encode_utf16()
            .chain([0])
            .collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: the input is a NUL-terminated string; descriptor is an output allocation.
        checked(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        let _allocation = LocalAllocation(descriptor);
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: the descriptor and attributes stay live across the creation call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    &self.name,
                    (&mut attrs as *mut SECURITY_ATTRIBUTES).cast(),
                )
        }
    }
}

type PendingPeer =
    Pin<Box<dyn Future<Output = io::Result<Option<(NamedPipeServer, u8)>>> + Send + Sync>>;

struct PrivateListener {
    endpoint: Endpoint,
    next: NamedPipeServer,
    // These reads and their deadlines belong to the listener across select cancellation.
    pending: FuturesUnordered<PendingPeer>,
}

impl PrivateListener {
    fn bind(endpoint: Endpoint) -> Result<Self, LocalError> {
        let next = endpoint.server(true).map_err(|error| {
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                LocalError::OwnershipBusy
            } else {
                error.into()
            }
        })?;
        Ok(Self {
            endpoint,
            next,
            pending: FuturesUnordered::new(),
        })
    }

    async fn accept(&mut self) -> Result<LocalChannel, LocalError> {
        loop {
            let ready = tokio::select! {
                biased;
                Some(ready) = self.pending.next(), if !self.pending.is_empty() => ready?,
                connected = self.next.connect(), if self.pending.len() < self.endpoint.pending_limit => {
                    connected?;
                    // Bind the spare before releasing the connected instance.
                    // The original first-instance election still excludes another listener.
                    let new = self.endpoint.server(false)?;
                    let pipe = std::mem::replace(&mut self.next, new);
                    let deadline = Instant::now() + CONNECT_TIMEOUT;
                    self.pending.push(Box::pin(read_first_byte(pipe, deadline)));
                    continue;
                }
            };
            let Some((pipe, first)) = ready else {
                continue;
            };
            // Authenticate the last sender after reading one byte, then
            // replay that byte unchanged to the original R2 decoder.
            require_sid(&peer_sid(&pipe)?, &self.endpoint.owner)?;
            return Ok(LocalChannel {
                pipe,
                first: Some(first),
                _owner: None,
                _local_interface_acceptance: None,
            });
        }
    }
}

async fn read_first_byte(
    mut pipe: NamedPipeServer,
    deadline: Instant,
) -> io::Result<Option<(NamedPipeServer, u8)>> {
    match timeout_at(deadline, pipe.read_u8()).await {
        Err(_) => Ok(None),
        Ok(Err(error))
            if matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(None)
        }
        Ok(result) => result.map(|first| Some((pipe, first))),
    }
}

async fn connect_private(endpoint: Endpoint) -> Result<NamedPipeClient, LocalError> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        // Tokio's default SECURITY_IDENTIFICATION allows inspecting identity,
        // not running work as the client.
        match ClientOptions::new().open(&endpoint.name) {
            Ok(pipe) => {
                require_sid(&pipe_owner_sid(&pipe)?, &endpoint.owner)?;
                return Ok(pipe);
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                if Instant::now() >= deadline {
                    return Err(LocalError::Unavailable(error));
                }
                sleep(RETRY_INTERVAL).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub struct LocalChannel {
    pipe: NamedPipeServer,
    first: Option<u8>,
    // The elected server remains alive until its accepted channels drain.
    // Dormant transport-only Agent/Interface fixtures do not elect an owner.
    _owner: Option<LocalOwner>,
    // The accepted Connection only observes this exact stream lifetime.
    _local_interface_acceptance: Option<Arc<()>>,
}

impl AsyncRead for LocalChannel {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() != 0
            && let Some(first) = self.first.take()
        {
            buf.put_slice(&[first]);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.pipe).poll_read(cx, buf)
    }
}

impl AsyncWrite for LocalChannel {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.pipe).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

/// The OS-authenticated, standalone Interface listener. Only the serving
/// composition constructs it; this binds a transport, not a project owner.
pub struct InterfaceListener {
    listener: PrivateListener,
    host: Arc<RuntimeHost>,
}

impl InterfaceListener {
    pub async fn bind(host: Arc<RuntimeHost>) -> Result<Self, LocalError> {
        let endpoint = Endpoint::for_interface(host.config_dir()).await?;
        let listener = PrivateListener::bind(endpoint)?;
        Ok(Self { listener, host })
    }

    /// The receiver establishes the local Interface role and caller identity.
    pub async fn accept(&mut self) -> Result<(LocalChannel, Connection), LocalError> {
        let channel = self.listener.accept().await?;
        Ok((channel, self.host.embedded_connection()))
    }
}

/// Join an existing private Interface channel without creating anything,
/// electing a runtime, or falling back to the Agent role.
pub async fn connect(config: &Path) -> Result<NamedPipeClient, LocalError> {
    connect_private(Endpoint::for_interface(config).await?).await
}

/// Kernel-verified server process on the other end of an already authenticated
/// same-account private Interface named pipe.
pub(super) fn observe_native_server_peer(
    pipe: &NamedPipeClient,
) -> Option<svode_core::process::native_sources::NativeProcessObservation> {
    let mut pid = 0u32;
    // SAFETY: live named-pipe client handle and writable u32 PID output.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 || pid == 0 {
        return None;
    }
    svode_core::process::native_sources::observe_same_account_process(pid)
}

/// One elected local server. The same private Interface transport is used
/// whether a server is brought up in a foreground fixture or by a manager.
pub struct LocalListener {
    interface: InterfaceListener,
    owner: LocalOwner,
}

impl LocalListener {
    pub fn owner(&self) -> &LocalOwner {
        &self.owner
    }

    pub async fn accept(&mut self) -> Result<(LocalChannel, Connection), LocalError> {
        let (mut channel, _) = self.interface.accept().await?;
        let acceptance = Arc::new(());
        let caller = Connection::accepted_local_interface(&self.interface.host, &acceptance);
        channel._owner = Some(self.owner.clone());
        channel._local_interface_acceptance = Some(acceptance);
        Ok((channel, caller))
    }
}

pub enum LocalStart {
    Serve(Box<LocalListener>),
    Connected(NamedPipeClient),
}

/// Elect under the same OS lease as Unix, or connect to a still-elected
/// instance. A missing pipe is never by itself permission to take over.
pub async fn start_or_connect(host: Arc<RuntimeHost>) -> Result<LocalStart, LocalError> {
    let config = host.config_dir().to_owned();
    let dir = tokio::task::spawn_blocking(move || StateDir::open(&config)).await??;
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        let try_dir = dir.clone();
        let server = host.clone();
        if let Some(owner) =
            tokio::task::spawn_blocking(move || owner::try_elect(&server, &try_dir)).await??
        {
            let interface = InterfaceListener::bind(host.clone()).await?;
            return Ok(LocalStart::Serve(Box::new(LocalListener {
                interface,
                owner,
            })));
        }
        match connect(host.config_dir()).await {
            Ok(stream) => return Ok(LocalStart::Connected(stream)),
            Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                if Instant::now() >= deadline {
                    return Err(LocalError::Unavailable(error));
                }
                sleep(RETRY_INTERVAL).await;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) struct ObservationListener(PrivateListener);
pub(super) type ObservationStream = LocalChannel;

impl ObservationListener {
    pub(super) async fn bind(server: &LocalListener) -> Result<Self, LocalError> {
        Ok(Self(PrivateListener::bind(
            Endpoint::new(server.interface.host.config_dir(), "o", 4).await?,
        )?))
    }

    pub(super) async fn accept(&mut self) -> Result<ObservationStream, LocalError> {
        self.0.accept().await
    }
}

pub(super) async fn connect_observer(
    config: &Path,
) -> Result<
    (
        NamedPipeClient,
        svode_core::process::native_sources::NativeProcessObservation,
    ),
    LocalError,
> {
    let io = connect_private(Endpoint::new(config, "o", 4).await?).await?;
    let peer = observe_native_server_peer(&io).ok_or(LocalError::WrongPeer)?;
    Ok((io, peer))
}

pub(super) struct AgentListener(PrivateListener);
pub(super) type AgentStream = LocalChannel;

impl AgentListener {
    pub(super) async fn bind(config: &Path, placement: Placement) -> Result<Self, LocalError> {
        Ok(Self(PrivateListener::bind(
            Endpoint::for_agent(config, placement).await?,
        )?))
    }

    pub(super) async fn accept(&mut self) -> Result<AgentStream, LocalError> {
        self.0.accept().await
    }
}

pub(super) async fn connect_agent(
    config: &Path,
    placement: Placement,
) -> Result<NamedPipeClient, LocalError> {
    connect_private(Endpoint::for_agent(config, placement).await?).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AuthorSource, ChannelRegistry, channel::ChannelClient, channel::ChannelError,
        channel::ChannelResources, channel::serve_channel,
        local::AgentListener as DormantAgentListener,
        local::connect_agent as connect_dormant_agent,
    };
    use svode_protocol::{ClientClass, ClientHello, Projection, SUPPORTED_GENERATIONS};
    use tokio::task::JoinHandle;

    #[tokio::test]
    async fn authenticate_kernel_peer_before_trusting_local_channel() {
        let root = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::for_agent(root.path(), Placement::Desktop)
            .await
            .unwrap();
        let mut server = endpoint.server(true).unwrap();
        let client = ClientOptions::new().open(&endpoint.name).unwrap();
        assert!(require_sid(&pipe_owner_sid(&client).unwrap(), &endpoint.owner).is_ok());
        let mut client = client;
        tokio::try_join!(
            async {
                server.connect().await?;
                assert_eq!(server.read_u8().await?, b'a');
                let actual = peer_sid(&server)?;
                assert!(require_sid(&actual, &endpoint.owner).is_ok());
                assert!(matches!(
                    require_sid(&actual, "not-the-owner"),
                    Err(LocalError::WrongPeer)
                ));
                Ok::<_, io::Error>(())
            },
            async {
                use tokio::io::AsyncWriteExt;
                client.write_u8(b'a').await
            }
        )
        .unwrap();
    }

    #[tokio::test]
    async fn abandoned_pipe_before_hello_does_not_retire_listener() {
        use tokio::io::AsyncWriteExt;

        let root = tempfile::tempdir().unwrap();
        let placement = Placement::Desktop;
        let mut listener = AgentListener::bind(root.path(), placement).await.unwrap();
        let abandoned = connect_agent(root.path(), placement).await.unwrap();
        drop(abandoned);
        let (server, client) = tokio::join!(listener.accept(), async {
            let mut client = connect_agent(root.path(), placement).await.unwrap();
            client.write_u8(42).await.unwrap();
            client
        });
        let mut server = server.unwrap();
        assert_eq!(server.read_u8().await.unwrap(), 42);
        drop(client);
    }

    async fn interface_client(config: &Path) -> ChannelClient {
        ChannelClient::connect(
            connect(config).await.unwrap(),
            ClientHello {
                generations: SUPPORTED_GENERATIONS,
                client_class: ClientClass::Desktop,
                build: "test".into(),
            },
        )
        .await
        .unwrap()
    }

    async fn serve_interface(
        listener: &mut InterfaceListener,
        host: Arc<RuntimeHost>,
        build: &'static str,
    ) -> JoinHandle<Result<(), ChannelError>> {
        let (channel, connection) = listener.accept().await.unwrap();
        assert_eq!(connection.projection(), Projection::Interface);
        assert_eq!(connection.identity(), host.identity().owner());
        assert_eq!(connection.author_source(), AuthorSource::GitConfig);
        tokio::spawn(async move {
            serve_channel(
                channel,
                &host,
                &connection,
                &ChannelRegistry::new([]),
                build,
                |_, _, _| false,
                ChannelResources::default(),
            )
            .await
        })
    }

    #[tokio::test]
    async fn interface_parallel_join_and_retirement_preserve_exact_instance_and_role() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        // Passive connect before any installation or owner exists is side-effect free.
        assert!(connect(&config).await.is_err());
        assert!(!config.exists());
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        assert!(connect(&config).await.is_err());
        let mut listener = InterfaceListener::bind(host.clone()).await.unwrap();
        assert!(matches!(
            InterfaceListener::bind(host.clone()).await,
            Err(LocalError::OwnershipBusy)
        ));
        // Binding the Interface endpoint alone never advertises or starts an Agent endpoint.
        assert!(
            connect_dormant_agent(&config, Placement::Desktop, "test")
                .await
                .is_err()
        );

        let alias = config.join(".");
        let (first, second, (accept_one, accept_two)) =
            tokio::join!(interface_client(&config), interface_client(&alias), async {
                let one = serve_interface(&mut listener, host.clone(), "test-accept-1").await;
                let two = serve_interface(&mut listener, host.clone(), "test-accept-2").await;
                (one, two)
            });
        // The clients race to connect, so join order does not identify their server tasks.
        let (first_task, second_task) =
            match (first.hello().build.as_str(), second.hello().build.as_str()) {
                ("test-accept-1", "test-accept-2") => (accept_one, accept_two),
                ("test-accept-2", "test-accept-1") => (accept_two, accept_one),
                tags => panic!("unexpected Interface acceptance tags: {tags:?}"),
            };
        for client in [&first, &second] {
            assert_eq!(client.hello().projection, Projection::Interface);
            assert_eq!(client.hello().instance_id, host.identity().instance_id);
            assert_eq!(client.caller_identity(), host.identity().owner());
            assert!(client.hello().capabilities.is_empty());
        }

        // The existing dormant Agent role, if bound by a fixture, is independently restricted.
        let mut agent = DormantAgentListener::bind(host.clone(), Placement::Desktop)
            .await
            .unwrap();
        let (agent_client, agent_task) = tokio::join!(
            connect_dormant_agent(&config, Placement::Desktop, "test"),
            async {
                let accepted = agent.accept().await.unwrap();
                tokio::spawn(async move { accepted.serve_empty_projection_for_test("test").await })
            }
        );
        let agent_client = agent_client.unwrap();
        assert_eq!(agent_client.hello().projection, Projection::Agent);
        assert_eq!(
            agent_client.hello().instance_id,
            host.identity().instance_id
        );
        agent_client.close().await.unwrap();
        agent_task.await.unwrap().unwrap();
        drop(agent);

        drop(first);
        first_task.await.unwrap().unwrap();

        // Dropping the pending listener cannot enable another winner while a
        // connected client still owns an OS pipe instance.
        drop(listener);
        assert!(matches!(
            InterfaceListener::bind(host.clone()).await,
            Err(LocalError::OwnershipBusy)
        ));
        second.close().await.unwrap();
        second_task.await.unwrap().unwrap();
        assert!(connect(&config).await.is_err());

        let next = Arc::new(RuntimeHost::open(&config).unwrap());
        assert_ne!(next.identity().instance_id, host.identity().instance_id);
        assert_eq!(next.identity().machine.id, host.identity().machine.id);
        assert_eq!(next.identity().owner(), host.identity().owner());
        let mut listener = InterfaceListener::bind(next.clone()).await.unwrap();
        let (client, task) = tokio::join!(
            interface_client(&config),
            serve_interface(&mut listener, next.clone(), "test-replacement")
        );
        assert_eq!(client.hello().instance_id, next.identity().instance_id);
        client.close().await.unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn interface_peer_authentication_survives_accept_cancellation() {
        use std::time::Duration;
        use tokio::io::AsyncWriteExt;
        use tokio::time::timeout;

        let root = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::for_interface(root.path()).await.unwrap();
        let mut listener = PrivateListener::bind(endpoint).unwrap();
        let mut client = connect(root.path()).await.unwrap();
        // The runtime select loop can wake for another client or host event
        // before this peer sends its first byte.
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
        assert_eq!(listener.pending.len(), 1);
        client.write_u8(17).await.unwrap();
        let mut accepted = timeout(CONNECT_TIMEOUT, listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(accepted.read_u8().await.unwrap(), 17);
    }

    #[tokio::test]
    async fn interface_ready_peer_is_accepted_before_another_peers_first_byte() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, time::timeout};

        let root = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::for_interface(root.path()).await.unwrap();
        let mut listener = PrivateListener::bind(endpoint).unwrap();
        // Two inactive projects can each start three reads before any one
        // image check completes. A later ready peer must still get through.
        let mut quiet = Vec::new();
        for _ in 0..6 {
            quiet.push(connect(root.path()).await.unwrap());
            assert!(
                timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
            assert_eq!(listener.pending.len(), quiet.len());
        }
        let mut ready = connect(root.path()).await.unwrap();
        ready.write_u8(23).await.unwrap();

        // The ready peer can authenticate while the earlier peers are silent.
        let mut accepted = timeout(Duration::from_secs(1), listener.accept())
            .await
            .expect("ready peer waited behind the silent peer")
            .unwrap();
        assert_eq!(accepted.read_u8().await.unwrap(), 23);

        quiet[0].write_u8(17).await.unwrap();
        let mut accepted = timeout(Duration::from_secs(1), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(accepted.read_u8().await.unwrap(), 17);
    }

    #[tokio::test]
    async fn interface_pending_peers_keep_independent_deadlines_across_cancellation() {
        use std::time::Duration;
        use tokio::time::{advance, pause, timeout};

        let root = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::for_interface(root.path()).await.unwrap();
        let mut listener = PrivateListener::bind(endpoint).unwrap();
        let a = connect(root.path()).await.unwrap();
        let observation = Duration::from_millis(100);
        assert!(timeout(observation, listener.accept()).await.is_err());
        assert_eq!(listener.pending.len(), 1);
        let a_deadline_upper = Instant::now() + CONNECT_TIMEOUT;

        sleep(Duration::from_millis(400)).await;
        let b_deadline_lower = Instant::now() + CONNECT_TIMEOUT;
        let b = connect(root.path()).await.unwrap();
        assert!(timeout(observation, listener.accept()).await.is_err());
        assert_eq!(listener.pending.len(), 2);
        let b_deadline_upper = Instant::now() + CONNECT_TIMEOUT;

        // Both pipes are connected and remain open. Move the clock past each
        // original window independently, without waiting on any additional I/O.
        pause();
        let after_a = a_deadline_upper + Duration::from_millis(10);
        assert!(after_a + observation < b_deadline_lower);
        assert!(Instant::now() < after_a);
        advance(after_a - Instant::now()).await;
        assert!(timeout(observation, listener.accept()).await.is_err());
        assert_eq!(listener.pending.len(), 1);

        let after_b = b_deadline_upper + Duration::from_millis(10);
        advance(after_b - Instant::now()).await;
        assert!(timeout(observation, listener.accept()).await.is_err());
        assert!(listener.pending.is_empty());
        drop((a, b));
    }

    #[tokio::test]
    async fn interface_pending_peer_limit_keeps_one_spare() {
        use std::time::Duration;
        use tokio::{io::AsyncWriteExt, time::timeout};

        let root = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::for_interface(root.path()).await.unwrap();
        let mut listener = PrivateListener::bind(endpoint).unwrap();
        let mut clients = Vec::new();
        let observation = Duration::from_millis(100);
        for pending in 1..=MAX_PENDING_INTERFACE_PEERS {
            clients.push(connect(root.path()).await.unwrap());
            assert!(timeout(observation, listener.accept()).await.is_err());
            assert_eq!(listener.pending.len(), pending);
        }

        let mut spare = connect(root.path()).await.unwrap();
        spare.write_u8(23).await.unwrap();
        assert!(timeout(observation, listener.accept()).await.is_err());
        assert_eq!(listener.pending.len(), MAX_PENDING_INTERFACE_PEERS);
        assert_eq!(
            ClientOptions::new()
                .open(&listener.endpoint.name)
                .unwrap_err()
                .raw_os_error(),
            Some(ERROR_PIPE_BUSY as i32)
        );

        clients[0].write_u8(17).await.unwrap();
        let mut first = timeout(observation, listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.read_u8().await.unwrap(), 17);
        let mut second = timeout(observation, listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.read_u8().await.unwrap(), 23);
        assert_eq!(listener.pending.len(), MAX_PENDING_INTERFACE_PEERS - 1);
    }

    #[tokio::test]
    async fn interface_endpoint_is_installation_qualified_and_separate_from_agent() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let interface = Endpoint::for_interface(root.path()).await.unwrap();
        let alias = Endpoint::for_interface(&root.path().join("."))
            .await
            .unwrap();
        let agent = Endpoint::for_agent(root.path(), Placement::Desktop)
            .await
            .unwrap();
        let second = Endpoint::for_interface(other.path()).await.unwrap();
        assert!(interface.name.starts_with(r"\\.\pipe\svode-r2-s-"));
        assert_eq!(interface.name, alias.name);
        assert_eq!(interface.owner, second.owner);
        assert_eq!(interface.owner, agent.owner);
        assert_ne!(interface.name, second.name);
        assert_ne!(interface.name, agent.name);
        let mut listener = PrivateListener::bind(interface).unwrap();
        assert!(connect(other.path()).await.is_err());
        assert!(
            connect_agent(root.path(), Placement::Desktop)
                .await
                .is_err()
        );
        // Actual interface pipe owner and kernel peer SID, before R2 handshake.
        let (client, accepted) = tokio::join!(
            async {
                use tokio::io::AsyncWriteExt;
                let mut client = connect(root.path()).await.unwrap();
                assert_eq!(pipe_owner_sid(&client).unwrap(), owner_sid().unwrap());
                client.write_u8(29).await.unwrap();
                client
            },
            listener.accept()
        );
        let mut accepted = accepted.unwrap();
        assert_eq!(accepted.read_u8().await.unwrap(), 29);
        assert!(require_sid(&peer_sid(&accepted.pipe).unwrap(), &owner_sid().unwrap()).is_ok());
        assert!(matches!(
            require_sid(&peer_sid(&accepted.pipe).unwrap(), "not-the-owner"),
            Err(LocalError::WrongPeer)
        ));
        drop(client);
    }

    #[tokio::test]
    async fn internal_windows_name_is_qualified_by_installation_and_placement() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let desktop = Endpoint::for_agent(root.path(), Placement::Desktop)
            .await
            .unwrap();
        let alias = Endpoint::for_agent(&root.path().join("."), Placement::Desktop)
            .await
            .unwrap();
        let standalone = Endpoint::for_agent(root.path(), Placement::Standalone)
            .await
            .unwrap();
        let second = Endpoint::for_agent(other.path(), Placement::Standalone)
            .await
            .unwrap();
        assert_eq!(desktop.name, alias.name);
        assert_eq!(desktop.owner, standalone.owner);
        assert_eq!(desktop.owner, second.owner);
        assert_ne!(desktop.name, standalone.name);
        assert_ne!(standalone.name, second.name);
        assert!(standalone.name.starts_with(r"\\.\pipe\svode-r2-as-"));
    }
}
