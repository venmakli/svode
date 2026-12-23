//! OS-private transport for the shared R2 channel. The existing standalone
//! interface listener stays in service; the Agent endpoint is not started or
//! advertised by either placement until the bridge migration.

use std::fmt;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Projection;
use crate::channel::{
    ChannelClient, ChannelError, ClientClass, ClientHello, SUPPORTED_GENERATIONS,
};
#[cfg(any(test, feature = "test-support"))]
use crate::channel::{ChannelResources, serve_channel};
use crate::identity::RuntimeHost;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::lifecycle::{AgentLifecycleWitness, Lifecycle};
use crate::{ChannelRegistry, Connection};

pub mod control;
#[cfg(any(target_os = "macos", windows))]
pub mod observation;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use unix as platform;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::{LocalChannel, LocalListener, LocalStart, connect, start_or_connect};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;
#[cfg(windows)]
pub use windows::{
    InterfaceListener, LocalChannel, LocalListener, LocalStart, connect, start_or_connect,
};

mod owner;
pub(crate) use owner::ProjectLeaseWitness;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) use owner::{HeldRoutineDiscovery, RoutineDiscoveryCut};
pub use owner::{
    LocalOwner, LocalStartup, ProjectLease, lock_startup, server_lease_held, try_lock_startup,
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) use owner::{MarkedPropertySettlement, MarkedRemoteResolution};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use owner::{
    RoutineDiscoveryDiagnostics, RoutineDiscoveryError, RoutineDiscoveryIntent,
    RoutineDiscoveryMarker,
};
pub(crate) use owner::{ShortTopology, has_protected_state, short_topology};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use owner::{
    FirstOpenMode, prepare_controlled_installed_generation, prepare_installed_first_open,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(10);

fn try_exclusive(file: &File) -> Result<bool, LocalError> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Desktop,
    Standalone,
}

impl fmt::Display for Placement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Desktop => "Svode Desktop on this machine",
            Self::Standalone => "the local standalone runtime",
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerIdentity {
    pub placement: Placement,
    pub instance_id: Uuid,
}

#[derive(Debug, thiserror::Error)]
pub enum LocalError {
    #[error("Local runtime I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("The local runtime path is not private to this account: {0}")]
    UnsafePath(PathBuf),
    #[error("The local runtime socket path is invalid or exceeds the OS pathname limit: {0}")]
    SocketPath(PathBuf),
    #[error("The local runtime channel peer belongs to a different OS account")]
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

// Internal names, not a published discovery policy. Distinguish placements
// without altering the existing standalone interface endpoint ("s").
fn agent_endpoint(placement: Placement) -> &'static str {
    match placement {
        Placement::Desktop => "ad",
        Placement::Standalone => "as",
    }
}

/// Dormant OS-private Agent transport shared by the two runtime placements.
/// Construction belongs to the placement, not to a client-provided class,
/// participant or project. There is deliberately no startup/registration here.
pub struct AgentListener {
    listener: platform::AgentListener,
    host: Arc<RuntimeHost>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    prepared: Option<Arc<PreparedAgentAcceptingOwner>>,
}

/// Only evidence of the existing owners, not a second Lifecycle or
/// physical owner. This will also be the accepting boundary for the other
/// producer kinds when their publications are ready.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct PreparedAgentAcceptingOwner {
    lifecycle: AgentLifecycleWitness,
    owner: owner::AgentOwnerWitness,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
struct AcceptedPeerEvidence {
    accepting: Arc<PreparedAgentAcceptingOwner>,
}

impl AgentListener {
    pub async fn bind(host: Arc<RuntimeHost>, placement: Placement) -> Result<Self, LocalError> {
        let listener = platform::AgentListener::bind(host.config_dir(), placement).await?;
        Ok(Self {
            listener,
            host,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            prepared: None,
        })
    }

    /// Bind the same private Agent endpoint of the actual standalone
    /// accepting owner. No alternate listener or startup/serving path.
    /// The placement is derived from the existing elected owner, and only
    /// this exact Lifecycle generation supplies later accept snapshots.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) async fn bind_prepared(
        host: Arc<RuntimeHost>,
        owner: &LocalOwner,
        lifecycle: &Lifecycle,
    ) -> Result<Self, LocalError> {
        let lifecycle = lifecycle
            .observe_agent_accepting_owner(host.identity().instance_id)
            .ok_or_else(|| LocalError::UnknownOwner(host.config_dir().to_owned()))?;
        let accepting = Arc::new(PreparedAgentAcceptingOwner {
            lifecycle,
            owner: owner.observe_agent_accepting_owner(&host)?,
        });
        let mut listener = Self::bind(host, owner.identity().placement).await?;
        // Do not attach a prepared observation across an installation
        // replacement during actual native socket/lease construction.
        owner.observe_agent_accepting_owner(&listener.host)?;
        listener.prepared = Some(accepting);
        Ok(listener)
    }

    pub async fn accept(&mut self) -> Result<AcceptedAgent, LocalError> {
        let stream = self.listener.accept().await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let evidence = self.prepared.as_ref().and_then(|accepting| {
            (accepting.owner.is_present() && accepting.lifecycle.is_present()).then(|| {
                AcceptedPeerEvidence {
                    accepting: accepting.clone(),
                }
            })
        });
        Ok(AcceptedAgent {
            stream: Some(stream),
            host: self.host.clone(),
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            evidence,
        })
    }
}

/// The accepting host obtained the stream only after verifying the OS peer.
/// No caller can supply an identity or request the Interface projection.
pub struct AcceptedAgent {
    stream: Option<platform::AgentStream>,
    host: Arc<RuntimeHost>,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    evidence: Option<AcceptedPeerEvidence>,
}

impl AcceptedAgent {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn matches_prepared_owner(
        &self,
        host: &RuntimeHost,
        lifecycle: &Lifecycle,
        owner: &LocalOwner,
    ) -> bool {
        std::ptr::eq(self.host.as_ref(), host)
            && self.evidence.as_ref().is_some_and(|evidence| {
                evidence.accepting.lifecycle.same_owner(lifecycle)
                    && evidence.accepting.owner.same_owner(owner)
                    && evidence.accepting.owner.is_present()
            })
    }

    /// Serve a contextual Agent handshake over this already authenticated
    /// native stream. The registry owner must freeze and guard the
    /// supplied context before publishing any tool capability.
    pub async fn serve_contextual<F: std::future::Future<Output = ChannelRegistry>>(
        mut self,
        build: &str,
        registry: impl FnOnce(crate::channel::AgentHelloContext) -> F,
    ) -> Result<(), ChannelError> {
        let stream = self.stream.take().expect("accepted stream");
        let connection = Connection::authenticated(Projection::Agent, self.host.identity().owner());
        crate::channel::serve_agent_channel(stream, &self.host, &connection, build, registry).await
    }

    /// Exercise the dormant byte-channel transport with an empty Agent
    /// projection. Never classifies origin or grants a caller any authority.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn serve_empty_projection_for_test(self, build: &str) -> Result<(), ChannelError> {
        let connection = Connection::authenticated(Projection::Agent, self.host.identity().owner());
        serve_channel(
            self.stream.expect("accepted stream"),
            &self.host,
            &connection,
            &ChannelRegistry::new([]),
            build,
            |_, _, _| false,
            ChannelResources::default(),
        )
        .await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AgentConnectError {
    #[error(transparent)]
    Transport(#[from] LocalError),
    #[error(transparent)]
    Channel(#[from] ChannelError),
    #[error("The local runtime did not authenticate an Agent connection")]
    WrongProjection,
}

/// Connect only to an existing private Agent endpoint; never elect, start or
/// fall back to another role. This entry point is not used by the legacy bridge.
pub async fn connect_agent(
    config: &Path,
    placement: Placement,
    build: &str,
) -> Result<ChannelClient, AgentConnectError> {
    connect_agent_inner(config, placement, build, None).await
}

pub async fn connect_agent_with_context(
    config: &Path,
    placement: Placement,
    build: &str,
    context: crate::channel::AgentHelloContext,
) -> Result<ChannelClient, AgentConnectError> {
    connect_agent_inner(config, placement, build, Some(context)).await
}

async fn connect_agent_inner(
    config: &Path,
    placement: Placement,
    build: &str,
    context: Option<crate::channel::AgentHelloContext>,
) -> Result<ChannelClient, AgentConnectError> {
    let stream = platform::connect_agent(config, placement).await?;
    let hello = ClientHello {
        generations: SUPPORTED_GENERATIONS,
        client_class: ClientClass::AgentBridge,
        build: build.to_owned(),
    };
    let client = match context {
        Some(context) => ChannelClient::connect_agent(stream, hello, context).await?,
        None => ChannelClient::connect(stream, hello).await?,
    };
    if client.hello().projection != Projection::Agent {
        return Err(AgentConnectError::WrongProjection);
    }
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Capability, RuntimeError,
        channel::{Rejection, RequestAddress},
    };
    use serde_json::Map;
    use svode_core::runtime::identity::DeviceIdentity;
    use tokio::task::JoinHandle;

    fn fixture() -> tempfile::TempDir {
        // Keep the Unix socket pathname short enough for macOS sockaddr_un.
        #[cfg(unix)]
        return tempfile::Builder::new()
            .prefix("agent-r2-")
            .tempdir_in("/tmp")
            .unwrap();
        #[cfg(windows)]
        tempfile::tempdir().unwrap()
    }

    fn placements() -> &'static [Placement] {
        &[Placement::Desktop, Placement::Standalone]
    }

    async fn accept_one(listener: &mut AgentListener) -> JoinHandle<Result<(), ChannelError>> {
        let accepted = listener.accept().await.unwrap();
        tokio::spawn(async move { accepted.serve_empty_projection_for_test("test").await })
    }

    async fn assert_agent(client: &ChannelClient, host: &RuntimeHost) {
        assert_eq!(client.hello().projection, Projection::Agent);
        assert_eq!(client.hello().caller, host.identity().owner());
        assert_eq!(client.hello().instance_id, host.identity().instance_id);
        assert!(client.hello().capabilities.is_empty());
        for operation in ["attachments_list", "get_svode_guide", "write_page"] {
            assert!(matches!(
                client
                    .call(RequestAddress::Host, operation, Map::new())
                    .await,
                Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
            ));
        }
        assert!(matches!(
            client
                .set_signal_interest(RequestAddress::Host, Capability::Attachments, true)
                .await,
            Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
        ));
        assert!(matches!(
            client
                .open_bytes(
                    RequestAddress::Host,
                    Capability::Attachments,
                    "object".into()
                )
                .await,
            Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
        ));
    }

    #[tokio::test]
    async fn contextual_agent_hello_is_frozen_and_redacted() {
        use crate::channel::AgentHelloContext;
        for &placement in placements() {
            let dir = fixture();
            let config = dir.path().join("c");
            let host = Arc::new(RuntimeHost::open(&config).unwrap());
            let mut listener = AgentListener::bind(host.clone(), placement).await.unwrap();
            let context = AgentHelloContext {
                managed_token: Some("fixture-managed".into()),
                project_path: Some("fixture-project".into()),
                caller_cwd: Some("fixture-cwd".into()),
                ..Default::default()
            };
            assert!(!format!("{context:?}").contains("fixture-managed"));
            let configuration = config.clone();
            let connecting = tokio::spawn(async move {
                connect_agent_with_context(&configuration, placement, "test", context)
                    .await
                    .unwrap()
            });
            let accepted = listener.accept().await.unwrap();
            let server = tokio::spawn(async move {
                accepted
                    .serve_contextual("test", |context| async move {
                        assert_eq!(context.managed_token.as_deref(), Some("fixture-managed"));
                        assert_eq!(context.project_path.as_deref(), Some("fixture-project"));
                        assert_eq!(context.caller_cwd.as_deref(), Some("fixture-cwd"));
                        ChannelRegistry::refused_agent_origin()
                    })
                    .await
            });
            let client = connecting.await.unwrap();
            assert_eq!(client.hello().projection, Projection::Agent);
            assert!(matches!(client.agent_catalogue().await,
                Err(ChannelError::Operation(RuntimeError::Operation { code, .. }))
                if code == "AGENT_CALLER_ORIGIN_UNVERIFIED"));
            client.close().await.unwrap();
            server.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn dormant_local_agent_is_owner_scoped_and_supports_concurrent_clients_and_reconnect() {
        for &placement in placements() {
            let dir = fixture();
            let config = dir.path().join("c");
            let host = Arc::new(RuntimeHost::open(&config).unwrap());
            // Mere runtime identity initialization does not expose a bridge.
            assert!(connect_agent(&config, placement, "test").await.is_err());
            let mut listener = AgentListener::bind(host.clone(), placement).await.unwrap();
            assert!(matches!(
                AgentListener::bind(host.clone(), placement).await,
                Err(LocalError::OwnershipBusy)
            ));

            let (first, task1) = tokio::join!(
                connect_agent(&config, placement, "test"),
                accept_one(&mut listener)
            );
            let first = first.unwrap();
            assert_agent(&first, &host).await;
            let (second, task2) = tokio::join!(
                connect_agent(&config, placement, "test"),
                accept_one(&mut listener)
            );
            let second = second.unwrap();
            assert_agent(&second, &host).await;
            // Abrupt client disconnect cannot take the other link or listener down.
            drop(first);
            task1.await.unwrap().unwrap();
            assert_agent(&second, &host).await;
            second.close().await.unwrap();
            task2.await.unwrap().unwrap();

            let (reconnected, task3) = tokio::join!(
                connect_agent(&config, placement, "test"),
                accept_one(&mut listener)
            );
            let reconnected = reconnected.unwrap();
            assert_agent(&reconnected, &host).await;
            drop(listener);
            // Retirement retains the endpoint lease while an accepted channel drains.
            assert!(matches!(
                AgentListener::bind(host.clone(), placement).await,
                Err(LocalError::OwnershipBusy)
            ));
            reconnected.close().await.unwrap();
            task3.await.unwrap().unwrap();
            assert!(connect_agent(&config, placement, "test").await.is_err());

            let restarted = Arc::new(RuntimeHost::open(&config).unwrap());
            assert_ne!(
                host.identity().instance_id,
                restarted.identity().instance_id
            );
            let mut listener = AgentListener::bind(restarted.clone(), placement)
                .await
                .unwrap();
            let (client, server) = tokio::join!(
                connect_agent(&config, placement, "test"),
                accept_one(&mut listener)
            );
            let client = client.unwrap();
            assert_agent(&client, &restarted).await;
            client.close().await.unwrap();
            server.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn local_agent_role_cannot_be_upgraded_by_client_hello() {
        let dir = fixture();
        let config = dir.path().join("c");
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let placement = Placement::Desktop;
        let mut listener = AgentListener::bind(host.clone(), placement).await.unwrap();

        let desktop_hello = || ClientHello {
            generations: SUPPORTED_GENERATIONS,
            client_class: ClientClass::Desktop,
            build: "pretend-desktop".into(),
        };
        let (client, served) = tokio::join!(
            async {
                let stream = platform::connect_agent(&config, placement).await.unwrap();
                ChannelClient::connect(stream, desktop_hello())
                    .await
                    .unwrap()
            },
            accept_one(&mut listener)
        );
        assert_agent(&client, &host).await;
        client.close().await.unwrap();
        served.await.unwrap().unwrap();

        let (attempt, served) = tokio::join!(
            async {
                let stream = platform::connect_agent(&config, placement).await.unwrap();
                ChannelClient::connect_owner(
                    stream,
                    desktop_hello(),
                    DeviceIdentity {
                        id: Uuid::new_v4(),
                        name: "pretend-device".into(),
                    },
                    None,
                )
                .await
            },
            accept_one(&mut listener)
        );
        assert!(matches!(
            attempt,
            Err(ChannelError::Rejected(Rejection::OwnerIdentityUnavailable))
        ));
        served.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn agent_client_rejects_an_interface_welcome() {
        let dir = fixture();
        let config = dir.path().join("c");
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let placement = Placement::Desktop;
        let mut listener = platform::AgentListener::bind(&config, placement)
            .await
            .unwrap();
        let (attempt, served) = tokio::join!(connect_agent(&config, placement, "test"), async {
            let io = listener.accept().await.unwrap();
            serve_channel(
                io,
                &host,
                &host.embedded_connection(),
                &ChannelRegistry::new([]),
                "test",
                |_, _, _| false,
                ChannelResources::default(),
            )
            .await
        });
        assert!(matches!(attempt, Err(AgentConnectError::WrongProjection)));
        served.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn embedded_and_standalone_dormant_agent_endpoints_can_coexist() {
        let dir = fixture();
        let config = dir.path().join("c");
        let embedded = Arc::new(RuntimeHost::open(&config).unwrap());
        let standalone = Arc::new(RuntimeHost::open(&config).unwrap());
        let mut desktop = AgentListener::bind(embedded.clone(), Placement::Desktop)
            .await
            .unwrap();
        let mut server = AgentListener::bind(standalone.clone(), Placement::Standalone)
            .await
            .unwrap();
        // Existing standalone Interface placement retains and independently
        // binds the original "s" socket (no migration of current consumers).
        let LocalStart::Serve(interface) = start_or_connect(standalone.clone()).await.unwrap()
        else {
            panic!("standalone interface listener could not bind");
        };
        let (desktop_client, desktop_task) = tokio::join!(
            connect_agent(&config, Placement::Desktop, "test"),
            accept_one(&mut desktop)
        );
        let (server_client, server_task) = tokio::join!(
            connect_agent(&config, Placement::Standalone, "test"),
            accept_one(&mut server)
        );
        assert_agent(desktop_client.as_ref().unwrap(), &embedded).await;
        assert_agent(server_client.as_ref().unwrap(), &standalone).await;

        let (interface_client, interface_task) = tokio::join!(
            async {
                ChannelClient::connect(
                    connect(&config).await.unwrap(),
                    ClientHello {
                        generations: SUPPORTED_GENERATIONS,
                        client_class: ClientClass::Desktop,
                        build: "test".into(),
                    },
                )
                .await
                .unwrap()
            },
            async {
                let (io, connection) = interface.accept().await.unwrap();
                let host = standalone.clone();
                tokio::spawn(async move {
                    serve_channel(
                        io,
                        &host,
                        &connection,
                        &ChannelRegistry::new([]),
                        "test",
                        |_, _, _| false,
                        ChannelResources::default(),
                    )
                    .await
                })
            }
        );
        assert_eq!(interface_client.hello().projection, Projection::Interface);
        interface_client.close().await.unwrap();
        interface_task.await.unwrap().unwrap();
        desktop_client.unwrap().close().await.unwrap();
        server_client.unwrap().close().await.unwrap();
        desktop_task.await.unwrap().unwrap();
        server_task.await.unwrap().unwrap();
    }
}
