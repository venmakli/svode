//! Windows local byte channels. Named pipes exist only in the OS namespace;
//! the installation path and account qualify this internal endpoint.
use std::{
    ffi::c_void,
    io,
    mem::{size_of, size_of_val},
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::Path,
    pin::Pin,
    ptr::null_mut,
    task::{Context, Poll},
    time::Duration,
};

use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions},
    time::{Instant, sleep, timeout},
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
        Pipes::ImpersonateNamedPipeClient,
        Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken},
    },
};

use super::{LocalError, Placement, agent_endpoint};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(10);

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
}

impl Endpoint {
    async fn for_agent(config: &Path, placement: Placement) -> Result<Self, LocalError> {
        // The Windows Desktop uses this primitive, but a standalone Windows
        // service is not part of the supported placement contract.
        if placement != Placement::Desktop {
            return Err(
                io::Error::new(io::ErrorKind::Unsupported, "unsupported local placement").into(),
            );
        }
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
            let name = format!(
                r"\\.\pipe\svode-r2-{}-{:x}",
                agent_endpoint(placement),
                digest.finalize(),
            );
            Ok(Self { name, owner })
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

pub(super) struct AgentListener {
    endpoint: Endpoint,
    next: NamedPipeServer,
}

impl AgentListener {
    pub(super) async fn bind(config: &Path, placement: Placement) -> Result<Self, LocalError> {
        let endpoint = Endpoint::for_agent(config, placement).await?;
        let next = endpoint.server(true).map_err(|error| {
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
                LocalError::OwnershipBusy
            } else {
                error.into()
            }
        })?;
        Ok(Self { endpoint, next })
    }

    pub(super) async fn accept(&mut self) -> Result<AgentStream, LocalError> {
        loop {
            self.next.connect().await?;
            // Keep an instance bound before transferring control to the accepted
            // connection; first-instance still excludes a competing placement.
            let new = self.endpoint.server(false)?;
            let mut pipe = std::mem::replace(&mut self.next, new);
            // Windows cannot authenticate the last sender until reading one byte.
            // Bound that read and replay it unchanged into the existing R2 codec.
            // No extra wire marker and no R2 authority before the SID check.
            let first = match timeout(CONNECT_TIMEOUT, pipe.read_u8()).await {
                Err(_) => continue, // The unauthenticated connection abandoned its hello.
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
                    continue;
                }
                Ok(result) => result?,
            };
            require_sid(&peer_sid(&pipe)?, &self.endpoint.owner)?;
            return Ok(AgentStream {
                pipe,
                first: Some(first),
            });
        }
    }
}

pub(super) async fn connect_agent(
    config: &Path,
    placement: Placement,
) -> Result<NamedPipeClient, LocalError> {
    let endpoint = Endpoint::for_agent(config, placement).await?;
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

pub(super) struct AgentStream {
    pipe: NamedPipeServer,
    first: Option<u8>,
}

impl AsyncRead for AgentStream {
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

impl AsyncWrite for AgentStream {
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[tokio::test]
    async fn internal_windows_name_is_qualified_by_installation_and_supports_desktop() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let placement = Placement::Desktop;
        let first = Endpoint::for_agent(root.path(), placement).await.unwrap();
        let alias = Endpoint::for_agent(&root.path().join("."), placement)
            .await
            .unwrap();
        let second = Endpoint::for_agent(other.path(), placement).await.unwrap();
        assert_eq!(first.name, alias.name);
        assert_eq!(first.owner, second.owner);
        assert_ne!(first.name, second.name);
        assert!(matches!(
            Endpoint::for_agent(root.path(), Placement::Standalone).await,
            Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::Unsupported
        ));
    }
}
