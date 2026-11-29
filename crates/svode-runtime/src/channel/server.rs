use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::future::{AbortHandle, Abortable, BoxFuture};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{Map, Value};
use svode_core::project::registry::RegistryEntry;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::mpsc;

use crate::identity::RuntimeHost;
use crate::registry::Invocation;
use crate::subscriptions::SignalSubscriptions;
use crate::{Capability, ChannelRegistry, Connection, Kind, RuntimeError};

use super::events::{Interests, SignalQueue};
use super::flow::{ByteStream, MAX_JSON_BYTES};
use super::messages::{ClientMessage, Reply, ServerMessage};
use super::{
    ChannelError, ChannelStreamProvider, CloseLink, GENERATION, Link, Rejection, RequestAddress,
    SUPPORTED_GENERATIONS, ServerHello, StreamQuery, StreamSource, control_frame, decode,
    fits_control, read_control, reject, run_link, write_control,
};

pub(super) const MAX_REQUESTS: usize = 32;

#[derive(Default)]
pub struct ChannelResources<'a> {
    pub signals: Option<&'a SignalSubscriptions>,
    pub streams: Option<&'a dyn ChannelStreamProvider>,
}

/// Run one accepted connection. The transport adapter authenticates the peer
/// and supplies its serving policy and shared resource owners.
pub async fn serve_channel(
    mut io: impl AsyncRead + AsyncWrite + Unpin,
    runtime: &Arc<RuntimeHost>,
    connection: &Connection,
    registry: &ChannelRegistry<'_>,
    build: &str,
    may_serve: impl Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool + Sync,
    resources: ChannelResources<'_>,
) -> Result<(), ChannelError> {
    let hello = match read_control(&mut io).await {
        Ok(None) => return Ok(()),
        Ok(Some(ClientMessage::Hello(hello))) => hello,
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

    tracing::debug!(
        client = ?hello.client_class,
        build = ?hello.build,
        generation = GENERATION,
        "runtime byte channel negotiated"
    );
    let identity = runtime.identity();
    write_control(
        &mut io,
        &ServerMessage::Welcome(ServerHello {
            generation: GENERATION,
            machine: identity.machine.clone(),
            instance_id: identity.instance_id,
            build: build.to_owned(),
            capabilities: registry.capabilities(connection),
            projection: connection.projection(),
            caller: connection.identity(),
        }),
    )
    .await?;

    let (link, writer) = Link::new();
    let _closed = CloseLink(link.clone());
    let signals = Arc::new(SignalQueue::default());
    let host = Server {
        runtime,
        caller: connection,
        registry,
        may_serve: &may_serve,
        interests: resources
            .signals
            .map(|sources| Interests::connect(sources, signals.clone())),
        streams: resources.streams,
    };
    run_link(io, &link, writer, &signals, |inbox| {
        host.dispatch(inbox, &link)
    })
    .await
}

type ServingPolicy<'a> = dyn Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool + Sync + 'a;

struct Server<'a, 'registry> {
    runtime: &'a Arc<RuntimeHost>,
    caller: &'a Connection,
    registry: &'a ChannelRegistry<'registry>,
    may_serve: &'a ServingPolicy<'a>,
    interests: Option<Interests<'a>>,
    streams: Option<&'a dyn ChannelStreamProvider>,
}

enum Parameters {
    Inline(Map<String, Value>),
    Stream(ByteStream),
}

enum Request {
    Call {
        address: RequestAddress,
        operation: String,
        params: Parameters,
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
    Acknowledged,
    Stream(StreamSource),
}

impl Server<'_, '_> {
    async fn dispatch(
        &self,
        mut inbox: mpsc::Receiver<crate::framing::Frame>,
        link: &Arc<Link>,
    ) -> Result<(), ChannelError> {
        let mut active = HashMap::<u64, PendingCall>::new();
        let mut jobs = FuturesUnordered::<BoxFuture<'_, (u64, Result<(), ChannelError>)>>::new();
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
                        Ok(ClientMessage::Request { id, address, operation, params }) => (
                            id, Request::Call { address, operation, params: Parameters::Inline(params) }
                        ),
                        Ok(ClientMessage::StreamedRequest { id, address, operation, transfer }) => {
                            let bytes = link.begin_receive(transfer.stream_id, Some(transfer.length))?;
                            (id, Request::Call { address, operation, params: Parameters::Stream(bytes) })
                        }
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
                        send_reply(link, id, Reply::Error { error: RuntimeError::TransportBusy }).await?;
                        continue;
                    }
                    let (handle, register) = AbortHandle::new_pair();
                    let cancellable = Arc::new(AtomicBool::new(true));
                    active.insert(id, PendingCall { handle, cancellable: cancellable.clone() });
                    jobs.push(Box::pin(async move {
                        let result = Abortable::new(self.execute(request, &cancellable), register).await;
                        let result = match result {
                            Ok(Ok(Response::Encoded(value))) => send_encoded(link, id, value).await,
                            Ok(Ok(Response::Acknowledged)) => send_reply(link, id, Reply::Ok { value: Value::Null }).await,
                            Ok(Ok(Response::Stream(source))) => send_stream(link, id, source).await,
                            Ok(Err(error)) => send_reply(link, id, Reply::Error { error }).await,
                            Err(_) => send_reply(link, id, Reply::Cancelled).await,
                        };
                        (id, result)
                    }));
                }
            }
        }
    }

    async fn execute(
        &self,
        request: Request,
        cancellable: &AtomicBool,
    ) -> Result<Response, RuntimeError> {
        match request {
            Request::Call {
                address,
                operation,
                params,
            } => {
                let (scope, kind, group) = self.registry.admit(self.caller, &operation)?;
                let address = address
                    .resolve(scope, self.runtime, self.caller, self.may_serve)
                    .await?;
                let params = match params {
                    Parameters::Inline(params) => params,
                    Parameters::Stream(mut stream) => {
                        stream.read_json().await.map_err(parameter_error)?
                    }
                };
                // These owners can commit or start work before their future
                // returns. Once invoked, report their outcome even if the
                // caller requested cancellation.
                if kind != Kind::Read {
                    cancellable.store(false, Ordering::Relaxed);
                }
                let result =
                    (group.dispatch)(&operation, Invocation::Channel { params, address }).await?;
                Ok(Response::Encoded(result))
            }
            Request::Interest {
                address,
                capability,
                enabled,
            } => {
                self.registry.admit_capability(self.caller, capability)?;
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
                let resolved = address
                    .resolve(address.scope(), self.runtime, self.caller, self.may_serve)
                    .await?;
                let source = self
                    .streams
                    .as_ref()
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

async fn send_encoded(link: &Arc<Link>, id: u64, encoded: String) -> Result<(), ChannelError> {
    if encoded.len() <= crate::framing::MAX_PAYLOAD_LEN {
        let value = serde_json::from_str(&encoded).map_err(crate::framing::FrameError::Json)?;
        let inline = control_frame(&ServerMessage::Reply {
            id,
            outcome: Reply::Ok { value },
        })?;
        if fits_control(&inline)? {
            return link.send(inline).await;
        }
    }
    let prefix = br#"{"status":"ok","value":"#;
    let suffix = b"}";
    let length = prefix.len() + encoded.len() + suffix.len();
    let reader = Cursor::new(prefix)
        .chain(Cursor::new(encoded.into_bytes()))
        .chain(Cursor::new(suffix));
    send_body(link, id, reader, length).await
}

async fn send_reply(link: &Arc<Link>, id: u64, outcome: Reply) -> Result<(), ChannelError> {
    let encoded = serde_json::to_vec(&outcome).map_err(crate::framing::FrameError::Json)?;
    if encoded.len() <= crate::framing::MAX_PAYLOAD_LEN {
        let inline = control_frame(&ServerMessage::Reply { id, outcome })?;
        if fits_control(&inline)? {
            return link.send(inline).await;
        }
    }
    let length = encoded.len();
    send_body(link, id, Cursor::new(encoded), length).await
}

async fn send_body(
    link: &Arc<Link>,
    id: u64,
    reader: impl AsyncRead + Unpin,
    length: usize,
) -> Result<(), ChannelError> {
    if length > MAX_JSON_BYTES {
        return send_error(link, id, RuntimeError::TransportBusy).await;
    }
    let offered = link
        .offer(|transfer| {
            control_frame(&ServerMessage::Reply {
                id,
                outcome: Reply::Body {
                    transfer: transfer.transfer(length),
                },
            })
        })
        .await;
    let transfer = match offered {
        Ok(transfer) => transfer,
        Err(ChannelError::TransferLimit) => {
            return send_error(link, id, RuntimeError::TransportBusy).await;
        }
        Err(error) => return Err(error),
    };
    transfer.transmit(reader, Some(length as u64)).await;
    Ok(())
}

async fn send_error(link: &Arc<Link>, id: u64, error: RuntimeError) -> Result<(), ChannelError> {
    link.send(control_frame(&ServerMessage::Reply {
        id,
        outcome: Reply::Error { error },
    })?)
    .await
}

async fn send_stream(link: &Arc<Link>, id: u64, source: StreamSource) -> Result<(), ChannelError> {
    let offered = link
        .offer(|transfer| {
            control_frame(&ServerMessage::Reply {
                id,
                outcome: Reply::Stream {
                    stream_id: transfer.id(),
                    length: source.length,
                },
            })
        })
        .await;
    let transfer = match offered {
        Ok(transfer) => transfer,
        Err(ChannelError::TransferLimit) => {
            return send_error(link, id, RuntimeError::TransportBusy).await;
        }
        Err(error) => return Err(error),
    };
    transfer.transmit(source.reader, source.length).await;
    Ok(())
}
