use std::borrow::Borrow;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::future::{AbortHandle, Abortable, BoxFuture};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{Map, Value};
use svode_core::project::registry::RegistryEntry;
use svode_core::runtime::identity::{CallerIdentity, IdentityError};
use svode_protocol::{
    Capability, ClientMessage, GENERATION, MAX_REQUESTS, OperationKey, OperationOutcome,
    REPLY_OK_PREFIX, REPLY_OK_SUFFIX, Rejection, Reply, RequestAddress, RuntimeError,
    SUPPORTED_GENERATIONS, ServerHello, ServerMessage, StreamQuery,
    framing::{Frame, MAX_PAYLOAD_LEN, control_frame, decode_control as decode, fits_control},
    routing::Kind,
    stream::MAX_JSON_BYTES,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::identity::{RuntimeHost, scope_version_work};
use crate::lifecycle::{Work, WorkLease};
use crate::outcomes;
use crate::registry::{
    ChannelCallContext, ChannelReply, Invocation, OperationMembership, encode_result,
};
use crate::subscriptions::{SignalSubscriber, SignalSubscriptions};
use crate::{ChannelRegistry, Connection};

use super::events::{Interests, SignalQueue};
use super::flow::ByteStream;
use super::{
    ChannelError, ChannelStreamProvider, CloseLink, Link, ResolveAddress, ResolvedAddress,
    StreamSource, read_control, reject, run_link, write_control,
};

/// The issued project stays with the accepted Work, including a keyed
/// outcome or disconnected operation. Derived Gitlink ownership must never
/// follow a physical parent outside that project.
async fn scope_project_work<F: std::future::Future>(
    project: Option<std::path::PathBuf>,
    work: Option<svode_core::git::version_context::VersionWork>,
    future: F,
) -> F::Output {
    let call = Box::pin(scope_version_work(work, future));
    match project {
        Some(project) => svode_core::git::version_context::scope_project(project, call).await,
        None => call.await,
    }
}

#[derive(Default)]
pub struct ChannelResources<'a> {
    pub signals: Option<&'a SignalSubscriptions>,
    pub streams: Option<&'a dyn ChannelStreamProvider>,
    /// Set only after authenticating the installation's own OS account.
    pub allow_owner_devices: bool,
}

/// Run one accepted connection. The transport adapter authenticates the peer
/// and supplies its serving policy and shared resource owners.
pub async fn serve_channel(
    io: impl AsyncRead + AsyncWrite + Unpin,
    runtime: &Arc<RuntimeHost>,
    connection: &Connection,
    registry: &ChannelRegistry,
    build: &str,
    may_serve: impl Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool + Sync,
    resources: ChannelResources<'_>,
) -> Result<(), ChannelError> {
    serve_channel_with_registry(
        io,
        runtime,
        connection,
        move |_, _| registry,
        build,
        may_serve,
        resources,
    )
    .await
}

/// Build the channel's capability owners after authenticating its handshake.
/// Watch calls and invalidation interests share the same subscriber lifetime.
pub async fn serve_channel_with_registry<R: Borrow<ChannelRegistry>>(
    io: impl AsyncRead + AsyncWrite + Unpin,
    runtime: &Arc<RuntimeHost>,
    connection: &Connection,
    build_registry: impl FnOnce(Option<Arc<SignalSubscriber>>, Option<CallerIdentity>) -> R,
    build: &str,
    may_serve: impl Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool + Sync,
    resources: ChannelResources<'_>,
) -> Result<(), ChannelError> {
    serve_channel_inner(
        io,
        runtime,
        connection,
        move |signals, caller, _| std::future::ready(build_registry(signals, caller)),
        build,
        may_serve,
        resources,
        false,
    )
    .await
}

/// Only a private, OS-authenticated Agent listener selects this path. A
/// caller's context selects no projection or identity.
pub(crate) async fn serve_agent_channel<F: std::future::Future<Output = ChannelRegistry>>(
    io: impl AsyncRead + AsyncWrite + Unpin,
    runtime: &Arc<RuntimeHost>,
    connection: &Connection,
    build: &str,
    build_registry: impl FnOnce(svode_protocol::AgentHelloContext) -> F,
) -> Result<(), ChannelError> {
    serve_channel_inner(
        io,
        runtime,
        connection,
        move |_, _, context| build_registry(context.expect("validated Agent hello")),
        build,
        |_, _, _| false,
        ChannelResources::default(),
        true,
    )
    .await
}

async fn serve_channel_inner<R: Borrow<ChannelRegistry>, F: std::future::Future<Output = R>>(
    mut io: impl AsyncRead + AsyncWrite + Unpin,
    runtime: &Arc<RuntimeHost>,
    connection: &Connection,
    build_registry: impl FnOnce(
        Option<Arc<SignalSubscriber>>,
        Option<CallerIdentity>,
        Option<svode_protocol::AgentHelloContext>,
    ) -> F,
    build: &str,
    may_serve: impl Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool + Sync,
    resources: ChannelResources<'_>,
    agent_context: bool,
) -> Result<(), ChannelError> {
    let (hello, owner_device, context) = match read_control(&mut io).await {
        Ok(None) => return Ok(()),
        Ok(Some(ClientMessage::Hello(hello))) if !agent_context => (hello, None, None),
        Ok(Some(ClientMessage::AgentHello { hello, context }))
            if agent_context
                && connection.projection() == svode_protocol::Projection::Agent
                && hello.client_class == svode_protocol::ClientClass::AgentBridge =>
        {
            (hello, None, Some(context))
        }
        Ok(Some(ClientMessage::OwnerHello {
            hello,
            device,
            expected_machine_id,
        })) if !agent_context => (hello, Some((device, expected_machine_id)), None),
        Ok(Some(_)) => return reject(&mut io, Rejection::HandshakeRequired).await,
        Err(ChannelError::InvalidMessage) => {
            return reject(&mut io, Rejection::InvalidMessage).await;
        }
        Err(error) => return Err(error),
    };

    if hello.generations.min > hello.generations.max {
        return reject(&mut io, Rejection::InvalidGenerations).await;
    }
    if !hello.generations.includes(GENERATION) {
        return reject(
            &mut io,
            Rejection::IncompatibleGenerations {
                client: hello.generations,
                runtime: SUPPORTED_GENERATIONS,
            },
        )
        .await;
    }

    let identity = runtime.identity();
    let device_name = owner_device
        .as_ref()
        .map(|(device, _)| device.name.trim().to_owned());
    let registered = if let Some((device, expected_machine_id)) = owner_device {
        if !resources.allow_owner_devices
            || connection.identity() != identity.owner()
            || connection.projection() != svode_protocol::Projection::Interface
            || hello.client_class != svode_protocol::ClientClass::Desktop
        {
            return reject(&mut io, Rejection::OwnerIdentityUnavailable).await;
        }
        if let Some(expected) = expected_machine_id
            && expected != identity.machine.id
        {
            return reject(
                &mut io,
                Rejection::MachineChanged {
                    expected,
                    actual: identity.machine.id,
                },
            )
            .await;
        }
        let runtime = runtime.clone();
        match tokio::task::spawn_blocking(move || {
            runtime
                .identity()
                .register_owner_device(runtime.config_dir(), super::identity::native_device(device))
        })
        .await
        {
            Ok(Ok(registered)) => Some(registered),
            Ok(Err(IdentityError::InvalidDevice)) => {
                return reject(&mut io, Rejection::InvalidOwnerDevice).await;
            }
            _ => return reject(&mut io, Rejection::OwnerIdentityUnavailable).await,
        }
    } else {
        None
    };
    let registered_connection = registered.as_ref().map(|(caller, _)| {
        Connection::authenticated_owner_device(connection.projection(), *caller)
            .with_device_name(device_name)
    });
    let connection = registered_connection.as_ref().unwrap_or(connection);

    tracing::debug!(
        client = ?hello.client_class,
        build = ?hello.build,
        generation = GENERATION,
        "runtime byte channel negotiated"
    );
    let signals = Arc::new(SignalQueue::default());
    let interests = (connection.projection() == svode_protocol::Projection::Interface)
        .then_some(resources.signals)
        .flatten()
        .map(|sources| Interests::connect(sources, signals.clone()));
    let registry = build_registry(
        interests.as_ref().map(Interests::subscriber),
        registered_connection.as_ref().map(Connection::identity),
        context,
    )
    .await;
    let registry = registry.borrow();
    let mut capabilities = registry.capabilities(connection);
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let routine_confirmation = hello.client_class == svode_protocol::ClientClass::Desktop
        && connection.is_current_local_interface(runtime)
        && capabilities.contains(&Capability::Routines);
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let routine_confirmation = false;
    if routine_confirmation {
        capabilities.push(Capability::RoutineRestartConfirmation);
    }
    if hello.client_class == svode_protocol::ClientClass::Desktop
        && capabilities.contains(&Capability::Git)
    {
        capabilities.push(Capability::GitAutoVersion);
    }
    if hello.client_class == svode_protocol::ClientClass::Desktop
        && capabilities.contains(&Capability::AgentSessions)
    {
        capabilities.push(Capability::AgentDelegation);
        capabilities.push(Capability::AgentDelegationActivation);
    }
    let hello = ServerHello {
        generation: GENERATION,
        machine: super::identity::machine(&identity.machine),
        instance_id: identity.instance_id,
        build: build.to_owned(),
        capabilities,
        projection: connection.projection(),
        caller: super::identity::caller(connection.identity()),
    };
    let welcome = match registered {
        Some((_, profile)) => ServerMessage::OwnerWelcome {
            hello,
            profile: profile.map(super::identity::profile),
        },
        None => ServerMessage::Welcome(hello),
    };
    write_control(&mut io, &welcome).await?;

    let (link, writer) = Link::new();
    let _closed = CloseLink(link.clone());
    let host = Server {
        routine_confirmation,
        runtime,
        caller: connection,
        registry,
        may_serve: &may_serve,
        interests,
        streams: resources.streams,
    };
    run_link(io, &link, writer, &signals, |inbox| {
        host.dispatch(inbox, &link)
    })
    .await
}

type ServingPolicy<'a> = dyn Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool + Sync + 'a;

struct Server<'a> {
    routine_confirmation: bool,
    runtime: &'a Arc<RuntimeHost>,
    caller: &'a Connection,
    registry: &'a ChannelRegistry,
    may_serve: &'a ServingPolicy<'a>,
    interests: Option<Interests<'a>>,
    streams: Option<&'a dyn ChannelStreamProvider>,
}

enum Parameters {
    Inline(Map<String, Value>),
    Stream(ByteStream),
}

enum Request {
    AgentCatalogue,
    Call {
        address: RequestAddress,
        operation: String,
        params: Parameters,
        key: Option<OperationKey>,
    },
    Upload {
        address: RequestAddress,
        capability: Capability,
        object: String,
        bytes: ByteStream,
    },
    Outcome {
        address: RequestAddress,
        operation: String,
        key: OperationKey,
    },
    Interest {
        address: RequestAddress,
        capability: Capability,
        enabled: bool,
    },
    Open {
        address: RequestAddress,
        capability: Capability,
        query: StreamQuery,
    },
}

struct PendingCall {
    handle: AbortHandle,
    cancellable: Arc<AtomicBool>,
}

enum Response {
    Encoded(String),
    Stop(ChannelReply),
    Acknowledged,
    Stream(StreamSource),
}

impl Server<'_> {
    fn admit_work(
        &self,
        work: Work,
        membership: &OperationMembership,
    ) -> Result<Option<WorkLease>, RuntimeError> {
        self.registry
            .lifecycle
            .as_ref()
            .map(|owner| owner.admit_channel_work(work, membership))
            .transpose()
    }

    async fn dispatch(
        &self,
        mut inbox: mpsc::Receiver<Frame>,
        link: &Arc<Link>,
    ) -> Result<(), ChannelError> {
        let mut active = HashMap::<u64, PendingCall>::new();
        let mut jobs = FuturesUnordered::<BoxFuture<'_, (u64, Result<(), ChannelError>)>>::new();
        let replies = Replies {
            link,
            instance_id: self.runtime.identity().instance_id,
        };
        loop {
            tokio::select! {
                Some((id, result)) = jobs.next() => {
                    active.remove(&id);
                    result?;
                }
                message = inbox.recv() => {
                    let Some(frame) = message else { return Ok(()) };
                    let Some(message) = link.receive(frame)? else { continue };
                    let (id, request) = match decode::<ClientMessage>(message) {
                        Ok(ClientMessage::Request { id, address, operation, params, key }) => (
                            id, Request::Call { address, operation, params: Parameters::Inline(params), key }
                        ),
                        Ok(ClientMessage::StreamedRequest { id, address, operation, transfer, key }) => {
                            let bytes = link.begin_receive(transfer.stream_id, Some(transfer.length))?;
                            (id, Request::Call { address, operation, params: Parameters::Stream(bytes), key })
                        }
                        Ok(ClientMessage::Upload { id, address, capability, object, transfer }) => {
                            let bytes = link.begin_receive(transfer.stream_id, Some(transfer.length))?;
                            (id, Request::Upload { address, capability, object, bytes })
                        }
                        Ok(ClientMessage::AgentCatalogue { id }) => (id, Request::AgentCatalogue),
                        Ok(ClientMessage::OperationOutcome { id, address, operation, key }) => (
                            id, Request::Outcome { address, operation, key }
                        ),
                        Ok(ClientMessage::Interest { id, address, capability, enabled }) => (
                            id, Request::Interest { address, capability, enabled }
                        ),
                        Ok(ClientMessage::OpenStream { id, address, capability, query }) => (
                            id, Request::Open { address, capability, query }
                        ),
                        Ok(ClientMessage::Cancel { id }) => {
                            if let Some(job) = active.get(&id)
                                && job.cancellable.load(Ordering::Relaxed)
                            {
                                job.handle.abort();
                            }
                            continue;
                        }
                        _ => {
                            return link.send_and_flush(control_frame(&ServerMessage::Rejected { error: Rejection::InvalidMessage })?).await;
                        }
                    };
                    if id == 0 || active.contains_key(&id) {
                        return Err(ChannelError::InvalidMessage);
                    }
                    if active.len() >= MAX_REQUESTS {
                        replies.send(id, Reply::Error { error: RuntimeError::TransportBusy }).await?;
                        continue;
                    }
                    let (handle, register) = AbortHandle::new_pair();
                    let cancellable = Arc::new(AtomicBool::new(true));
                    active.insert(id, PendingCall { handle, cancellable: cancellable.clone() });
                    jobs.push(Box::pin(async move {
                        let result = Abortable::new(self.execute(request, &cancellable), register).await;
                        let result = match result {
                            Ok(Ok(Response::Encoded(value))) => replies.encoded(id, value).await,
                            Ok(Ok(Response::Stop(reply))) => replies.stopping(id, reply).await,
                            Ok(Ok(Response::Acknowledged)) => replies.send(id, Reply::Ok { value: Value::Null }).await,
                            Ok(Ok(Response::Stream(source))) => replies.stream(id, source).await,
                            Ok(Err(error)) => replies.send(id, Reply::Error { error }).await,
                            Err(_) => replies.send(id, Reply::Cancelled).await,
                        };
                        (id, result)
                    }));
                }
            }
        }
    }

    fn request_version_work(
        &self,
        kind: Kind,
    ) -> Result<Option<svode_core::git::version_context::VersionWork>, RuntimeError> {
        if self.caller.projection() != svode_protocol::Projection::Interface {
            return Ok(None);
        }
        match self.registry.git_runtime.as_deref() {
            Some(git) => self.runtime.request_version_work(git, self.caller, kind),
            None => Ok(None),
        }
    }

    async fn execute(
        &self,
        request: Request,
        cancellable: &AtomicBool,
    ) -> Result<Response, RuntimeError> {
        match request {
            Request::AgentCatalogue => {
                encode_result(self.registry.agent_catalogue(self.caller)?, true)
                    .await
                    .map(Response::Encoded)
            }
            Request::Call {
                address,
                operation,
                params,
                key,
            } => {
                let (scope, kind, group) = self.registry.admit(self.caller, &operation)?;
                let interface = self.caller.projection() == svode_protocol::Projection::Interface;
                let registered_metadata = interface
                    && self.registry.local_registered_metadata
                    && scope == svode_protocol::routing::Scope::Project
                    && crate::project_open::registered_metadata_operation(&operation);
                let resolved = if let Some(result) =
                    self.registry
                        .resolve_agent_local_target(self.caller, scope, &address)
                {
                    result?
                } else {
                    address
                        .resolve(
                            scope,
                            self.runtime,
                            self.caller,
                            |caller, address, entry| {
                                registered_metadata || (self.may_serve)(caller, address, entry)
                            },
                        )
                        .await?
                };
                // The Interface's automatic project/version context and Work
                // admission are not Agent provenance. The prepared Agent
                // group classifies calls only; its later actual ToolHost must
                // establish the target and Work at its own accepting boundary.
                let project = if interface {
                    match &resolved {
                        ResolvedAddress::Host => None,
                        ResolvedAddress::ManagedAgentProject => {
                            return Err(RuntimeError::AddressDenied);
                        }
                        ResolvedAddress::Project(project)
                        | ResolvedAddress::Space { project, .. } => Some(project.clone()),
                    }
                } else {
                    None
                };
                match (kind, key) {
                    (Kind::Create, None) => return Err(RuntimeError::OperationKeyRequired),
                    (Kind::Create, Some(key))
                        if key.instance_id != self.runtime.identity().instance_id =>
                    {
                        return Err(RuntimeError::OperationInstanceChanged);
                    }
                    (Kind::Create, Some(_)) | (_, None) => {}
                    (_, Some(_)) => {
                        return Err(RuntimeError::InvalidParameters {
                            message: "Only creation and launch operations carry a key".into(),
                        });
                    }
                }
                let params = match params {
                    Parameters::Inline(params) => params,
                    Parameters::Stream(mut stream) => {
                        stream.read_json().await.map_err(parameter_error)?
                    }
                };
                if let Some(key) = key {
                    let routine_manual = group.routine_outcome.is_some()
                        && operation == crate::routine_execution::Operation::DispatchManual.name();
                    if routine_manual {
                        if !self.routine_confirmation
                            && (params.contains_key("confirmedPreviousRunId")
                                || params.contains_key("supportsConfirmation"))
                        {
                            return Err(RuntimeError::ProjectionDenied);
                        }
                        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                        if !self.caller.is_current_local_interface(self.runtime) {
                            return Err(RuntimeError::ProjectionDenied);
                        }
                        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                        return Err(RuntimeError::ProjectionDenied);
                    }
                    // Match retries to the runtime's existing per-participant,
                    // in-memory outcome. A second key cannot replay a row.
                    if group.capability == Capability::AgentSessions
                        && operation == crate::agent_sessions::Operation::Queue.name()
                        && params
                            .get("request")
                            .and_then(|request| request.get("operation"))
                            .and_then(Value::as_str)
                            .and_then(|value| uuid::Uuid::parse_str(value).ok())
                            != Some(key.key)
                    {
                        return Err(RuntimeError::OperationKeyMismatch);
                    }
                    // A session attachment attempt is the durable Send key,
                    // not an independently replayable staging token.
                    if group.capability == Capability::SessionAttachments
                        && operation == "session_attachments_send"
                        && params
                            .get("attempt")
                            .and_then(Value::as_str)
                            .and_then(|value| uuid::Uuid::parse_str(value).ok())
                            != Some(key.key)
                    {
                        return Err(RuntimeError::OperationKeyMismatch);
                    }
                    (group.authorize_outcome)(resolved.clone()).await?;
                    let (params, digest) = outcomes::fingerprint(params).await?;
                    let work = Work::Operation {
                        operation: operation.clone(),
                        address: address.clone(),
                    };
                    let call = (group.dispatch)(
                        &operation,
                        Invocation {
                            params,
                            address: resolved,
                            context: routine_manual.then(|| {
                                Box::new(ChannelCallContext::new(
                                    self.caller,
                                    address.clone(),
                                    Some(key),
                                ))
                            }),
                        },
                    );
                    let creating_space = operation == crate::spaces::Operation::CreateSpace.name();
                    // Order new local folder admissions with publication. A topology
                    // writer holds this guard from before setting changing through
                    // clearing it. Keep it through the ordinary atomic admission,
                    // never through execution (the handler needs it too).
                    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                    let publication = if operation
                        == svode_protocol::routing::names::OPEN_FOLDER_OPERATION
                        && self.caller.is_current_local_interface(self.runtime)
                        && let Some(gate) = self
                            .registry
                            .lifecycle
                            .as_ref()
                            .and_then(|owner| owner.startup_gate())
                        && !self.runtime.outcomes.contains(self.caller, key)
                    {
                        Some(gate.catalogue_publication().await)
                    } else {
                        None
                    };
                    let result = self.runtime.outcomes.accept(
                        self.caller,
                        key,
                        address,
                        operation,
                        digest,
                        || {
                            // Keep the common request hold until its original
                            // admission or definite refusal. Routine owns its
                            // separate exact AgentTurn and Git authority.
                            let lease = self.admit_work(work, &group.select)?;
                            let version = if routine_manual {
                                None
                            } else {
                                self.request_version_work(kind)?
                            };
                            Ok(Box::pin(async move {
                                let _lease = lease;
                                Ok(scope_project_work(project, version, call).await?.encoded)
                            }))
                        },
                    )?;
                    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                    drop(publication);
                    cancellable.store(false, Ordering::Relaxed);
                    return match outcomes::wait(result).await {
                        Err(RuntimeError::OperationOutcomeUnknown) if creating_space => {
                            Err(RuntimeError::CreationOutcomeUnknown { key })
                        }
                        result => result.map(Response::Encoded),
                    };
                }
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                let routine_catalog = group.capability == Capability::AgentSessions
                    && operation == crate::agent_sessions::Operation::Refresh.name()
                    && matches!(&address, RequestAddress::Project { .. })
                    && params
                        .get("routineTarget")
                        .is_some_and(|value| !value.is_null())
                    && self.caller.is_current_local_interface(self.runtime);
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                let routine_catalog = false;
                let routine_context = (routine_catalog
                    || (group.capability == Capability::Routines
                        && (operation == crate::routine_execution::Operation::ReadHistory.name()
                            || operation == crate::routine_execution::Operation::StopRun.name())))
                .then(|| Box::new(ChannelCallContext::new(self.caller, address.clone(), None)));
                // These owners can commit or start work before their future
                // returns. Once invoked, report their outcome even if the
                // caller requested cancellation.
                let lease = if interface
                    && group.capability != Capability::Lifecycle
                    && group.capability != Capability::ProjectRemoval
                    && (kind == Kind::Change || !matches!(address, RequestAddress::Host))
                {
                    self.registry
                        .lifecycle
                        .as_ref()
                        .map(|owner| match kind {
                            Kind::Read | Kind::Subscription => {
                                owner.admit_project_observation(operation.clone(), address)
                            }
                            Kind::Change | Kind::Create => owner.admit_channel_work(
                                Work::Operation {
                                    operation: operation.clone(),
                                    address,
                                },
                                &group.select,
                            ),
                        })
                        .transpose()?
                } else {
                    None
                };
                let call = (group.dispatch)(
                    &operation,
                    Invocation {
                        params,
                        address: resolved,
                        context: routine_context,
                    },
                );
                let call = scope_project_work(project, self.request_version_work(kind)?, call);
                let result = if lease.is_some() || group.capability == Capability::ProjectRemoval {
                    // Accepted project work can touch the index and host files
                    // even after the transport disappears. Its lease and owner
                    // must outlive the waiter, including on disconnect.
                    cancellable.store(false, Ordering::Relaxed);
                    tokio::spawn(async move {
                        let _lease = lease;
                        call.await
                    })
                    .await
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)??
                } else {
                    if kind != Kind::Read {
                        cancellable.store(false, Ordering::Relaxed);
                    }
                    call.await?
                };
                if result.stop.is_some() {
                    Ok(Response::Stop(result))
                } else {
                    Ok(Response::Encoded(result.encoded))
                }
            }
            Request::Upload {
                address,
                capability,
                object,
                bytes,
            } => {
                self.registry.admit_capability(self.caller, capability)?;
                if let Some(lifecycle) = &self.registry.lifecycle {
                    lifecycle.check_project(&address)?;
                }
                let resolved = address
                    .resolve(address.scope(), self.runtime, self.caller, self.may_serve)
                    .await?;
                let provider = self
                    .registry
                    .uploads
                    .as_deref()
                    .ok_or(RuntimeError::CapabilityUnavailable)?;
                provider
                    .receive(self.caller, &resolved, capability, &object, bytes)
                    .await?;
                Ok(Response::Acknowledged)
            }
            Request::Outcome {
                address,
                operation,
                key,
            } => {
                // Agent calls use only ordinary Read/Change admission in this
                // prepared gate, not Interface's keyed outcome API.
                if self.caller.projection() != svode_protocol::Projection::Interface {
                    return Err(RuntimeError::ProjectionDenied);
                }
                let (scope, kind, group) = self.registry.admit(self.caller, &operation)?;
                let routine_read = group.routine_outcome.as_ref().filter(|_| {
                    operation == crate::routine_execution::Operation::DispatchManual.name()
                });
                // Routine's durable history is the sole exception to the
                // instance-local outcome table. Only the actual native
                // Interface may query an existing registered source not
                // yet served after recovery. The same protected lookup
                // must verify physical claim, scope, key and caller.
                if routine_read.is_some() {
                    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                    if !self.caller.is_current_local_interface(self.runtime) {
                        return Err(RuntimeError::ProjectionDenied);
                    }
                    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                    return Err(RuntimeError::ProjectionDenied);
                }
                let resolved = address
                    .resolve(
                        scope,
                        self.runtime,
                        self.caller,
                        |caller, address, entry| {
                            routine_read.is_some() || (self.may_serve)(caller, address, entry)
                        },
                    )
                    .await?;
                let authorized = (group.authorize_outcome)(resolved).await;
                if routine_read.is_none()
                    && let Err(error) = authorized.as_ref()
                {
                    return Err(error.clone());
                }
                let mut outcome = if authorized.is_ok()
                    && kind == Kind::Create
                    && key.instance_id == self.runtime.identity().instance_id
                {
                    outcomes::snapshot(self.runtime.outcomes.find(
                        self.caller,
                        key,
                        &address,
                        &operation,
                    ))
                    .await?
                } else {
                    OperationOutcome::Unknown
                };
                if matches!(
                    outcome,
                    OperationOutcome::Unknown
                        | OperationOutcome::Failed {
                            error: RuntimeError::OperationOutcomeUnknown
                        }
                ) && let Some(read) = routine_read
                {
                    outcome =
                        read(ChannelCallContext::new(self.caller, address, Some(key))).await?;
                }
                encode_result(outcome, true).await.map(Response::Encoded)
            }
            Request::Interest {
                address,
                capability,
                enabled,
            } => {
                self.registry.admit_capability(self.caller, capability)?;
                if let Some(lifecycle) = &self.registry.lifecycle {
                    lifecycle.check_project(&address)?;
                }
                let resolved = address
                    .resolve(address.scope(), self.runtime, self.caller, self.may_serve)
                    .await?;
                self.interests
                    .as_ref()
                    .ok_or(RuntimeError::CapabilityUnavailable)?
                    .set(address, &resolved, capability, enabled)?;
                Ok(Response::Acknowledged)
            }
            Request::Open {
                address,
                capability,
                query,
            } => {
                self.registry.admit_capability(self.caller, capability)?;
                if let Some(lifecycle) = &self.registry.lifecycle {
                    lifecycle.check_project(&address)?;
                }
                let resolved = address
                    .resolve(address.scope(), self.runtime, self.caller, self.may_serve)
                    .await?;
                let source = self
                    .registry
                    .streams
                    .as_deref()
                    .map(|source| source as &dyn ChannelStreamProvider)
                    .or(self.streams)
                    .ok_or(RuntimeError::CapabilityUnavailable)?;
                source
                    .open(self.caller, &resolved, capability, &query)
                    .await
                    .map(Response::Stream)
            }
        }
    }
}

fn parameter_error(error: ChannelError) -> RuntimeError {
    if matches!(error, ChannelError::TransferLimit) {
        RuntimeError::TransportBusy
    } else {
        RuntimeError::InvalidParameters {
            message: error.to_string(),
        }
    }
}

#[derive(Clone, Copy)]
struct Replies<'a> {
    link: &'a Arc<Link>,
    instance_id: Uuid,
}

impl Replies<'_> {
    fn frame(self, id: u64, outcome: Reply) -> Result<Frame, ChannelError> {
        Ok(control_frame(&ServerMessage::Reply {
            id,
            instance_id: self.instance_id,
            outcome,
        })?)
    }

    async fn encoded(self, id: u64, encoded: String) -> Result<(), ChannelError> {
        if encoded.len() <= MAX_PAYLOAD_LEN {
            let value = serde_json::from_str(&encoded).map_err(crate::framing::FrameError::Json)?;
            let inline = self.frame(id, Reply::Ok { value })?;
            if fits_control(&inline)? {
                return self.link.send(inline).await;
            }
        }
        let prefix = REPLY_OK_PREFIX;
        let suffix = REPLY_OK_SUFFIX;
        let length = prefix.len() + encoded.len() + suffix.len();
        let reader = Cursor::new(prefix)
            .chain(Cursor::new(encoded.into_bytes()))
            .chain(Cursor::new(suffix));
        self.body(id, reader, length).await
    }

    async fn stopping(self, id: u64, reply: ChannelReply) -> Result<(), ChannelError> {
        let _receipt = reply.stop;
        let value =
            serde_json::from_str(&reply.encoded).map_err(crate::framing::FrameError::Json)?;
        self.link
            .send_and_flush(self.frame(id, Reply::Ok { value })?)
            .await
    }

    async fn send(self, id: u64, outcome: Reply) -> Result<(), ChannelError> {
        let encoded = serde_json::to_vec(&outcome).map_err(crate::framing::FrameError::Json)?;
        if encoded.len() <= MAX_PAYLOAD_LEN {
            let inline = self.frame(id, outcome)?;
            if fits_control(&inline)? {
                return self.link.send(inline).await;
            }
        }
        let length = encoded.len();
        self.body(id, Cursor::new(encoded), length).await
    }

    async fn body(
        self,
        id: u64,
        reader: impl AsyncRead + Unpin,
        length: usize,
    ) -> Result<(), ChannelError> {
        if length > MAX_JSON_BYTES {
            return self.error(id, RuntimeError::TransportBusy).await;
        }
        let offered = self
            .link
            .offer(Some(length as u64), |transfer| {
                self.frame(
                    id,
                    Reply::Body {
                        transfer: transfer.transfer(length),
                    },
                )
            })
            .await;
        let transfer = match offered {
            Ok(transfer) => transfer,
            Err(ChannelError::TransferLimit) => {
                return self.error(id, RuntimeError::TransportBusy).await;
            }
            Err(error) => return Err(error),
        };
        transfer.transmit(reader).await;
        Ok(())
    }

    async fn error(self, id: u64, error: RuntimeError) -> Result<(), ChannelError> {
        self.link
            .send(self.frame(id, Reply::Error { error })?)
            .await
    }

    async fn stream(self, id: u64, source: StreamSource) -> Result<(), ChannelError> {
        let offered = self
            .link
            .offer(source.length, |transfer| {
                self.frame(
                    id,
                    Reply::Stream {
                        stream_id: transfer.id(),
                        length: source.length,
                    },
                )
            })
            .await;
        let transfer = match offered {
            Ok(transfer) => transfer,
            Err(ChannelError::TransferLimit) => {
                return self.error(id, RuntimeError::TransportBusy).await;
            }
            Err(error) => return Err(error),
        };
        transfer
            .transmit_cancellable(source.reader, source.cancellation)
            .await;
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
mod folder_tests;
