//! Generation 1 handshake and registry calls over the runtime byte channel.

mod messages;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use svode_core::page::resolve_space_target;
use svode_core::project::registry::RegistryEntry;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::framing::{Frame, FrameError, read_frame, write_frame};
use crate::identity::RuntimeHost;
use crate::registry::Invocation;
use crate::{Address, ChannelRegistry, Connection, RuntimeError, Scope};

pub use messages::{ClientClass, ClientHello, Generations, Rejection, RequestAddress, ServerHello};
use messages::{ClientMessage, Reply, ServerMessage};

pub const GENERATION: u16 = 1;
pub const SUPPORTED_GENERATIONS: Generations = Generations {
    min: GENERATION,
    max: GENERATION,
};

#[derive(Debug, Error)]
pub enum ChannelError {
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("runtime byte channel is closed")]
    Closed,
    #[error("invalid runtime control message")]
    InvalidMessage,
    #[error("runtime replied to another request")]
    UnexpectedReply,
    #[error("runtime byte channel has used every request ID")]
    RequestIdsExhausted,
    #[error("runtime refused the handshake or message: {0:?}")]
    Rejected(Rejection),
    #[error("runtime operation failed: {0:?}")]
    Operation(RuntimeError),
}

/// The client uses one channel from hello through registry replies.
pub struct ChannelClient<S> {
    io: Option<S>,
    hello: ServerHello,
    next_id: u64,
}

impl<S: AsyncRead + AsyncWrite + Unpin> ChannelClient<S> {
    pub async fn connect(mut io: S, hello: ClientHello) -> Result<Self, ChannelError> {
        let generations = hello.generations;
        write_control(&mut io, &ClientMessage::Hello(hello)).await?;
        match read_control(&mut io).await?.ok_or(ChannelError::Closed)? {
            ServerMessage::Welcome(hello)
                if hello.generation == GENERATION && generations.includes(hello.generation) =>
            {
                Ok(Self {
                    io: Some(io),
                    hello,
                    next_id: 1,
                })
            }
            ServerMessage::Rejected { error } => Err(ChannelError::Rejected(error)),
            _ => Err(ChannelError::InvalidMessage),
        }
    }

    pub fn hello(&self) -> &ServerHello {
        &self.hello
    }

    pub async fn call(
        &mut self,
        address: RequestAddress,
        operation: impl Into<String>,
        params: Map<String, Value>,
    ) -> Result<Value, ChannelError> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(ChannelError::RequestIdsExhausted)?;
        let mut io = self.io.take().ok_or(ChannelError::Closed)?;
        let request = ClientMessage::Request {
            id,
            address,
            operation: operation.into(),
            params,
        };
        match write_control(&mut io, &request).await {
            Ok(()) => {}
            Err(error @ ChannelError::Frame(FrameError::JsonTooLarge)) => {
                self.io = Some(io);
                return Err(error);
            }
            Err(error) => return Err(error),
        }
        match read_control(&mut io).await?.ok_or(ChannelError::Closed)? {
            ServerMessage::Reply {
                id: reply_id,
                outcome,
            } if id == reply_id => {
                self.io = Some(io);
                outcome.into_result().map_err(ChannelError::Operation)
            }
            ServerMessage::Rejected { error } => Err(ChannelError::Rejected(error)),
            ServerMessage::Reply { .. } => Err(ChannelError::UnexpectedReply),
            ServerMessage::Welcome(_) => Err(ChannelError::InvalidMessage),
        }
    }
}

/// Run one accepted connection. The transport adapter establishes the peer's
/// identity, projection and serving policy before passing the stream here.
pub async fn serve_channel(
    mut io: impl AsyncRead + AsyncWrite + Unpin,
    runtime: &Arc<RuntimeHost>,
    connection: &Connection,
    registry: &ChannelRegistry<'_>,
    build: &str,
    may_serve: impl Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool + Sync,
) -> Result<(), ChannelError> {
    let hello = match read_control(&mut io).await {
        Ok(None) => return Ok(()),
        Ok(Some(ClientMessage::Hello(hello))) => hello,
        Ok(Some(ClientMessage::Request { .. })) => {
            return reject(&mut io, Rejection::HandshakeRequired).await;
        }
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
    let runtime_identity = runtime.identity();
    let welcome = ServerMessage::Welcome(ServerHello {
        generation: GENERATION,
        machine: runtime_identity.machine.clone(),
        instance_id: runtime_identity.instance_id,
        build: build.to_owned(),
        capabilities: registry.capabilities(connection),
        projection: connection.projection(),
        caller: connection.identity(),
    });
    write_control(&mut io, &welcome).await?;
    loop {
        let (id, address, operation, params) = match read_control(&mut io).await {
            Ok(None) => return Ok(()),
            Ok(Some(ClientMessage::Request {
                id,
                address,
                operation,
                params,
            })) => (id, address, operation, params),
            Ok(Some(ClientMessage::Hello(_))) | Err(ChannelError::InvalidMessage) => {
                return reject(&mut io, Rejection::InvalidMessage).await;
            }
            Err(error) => return Err(error),
        };

        let result = async {
            let (scope, group) = registry.admit(connection, &operation)?;
            let address = address
                .resolve(scope, runtime, connection, &may_serve)
                .await?;
            let result =
                (group.dispatch)(&operation, Invocation::Channel { params, address }).await?;
            serde_json::from_str(&result).map_err(|error| RuntimeError::ResponseEncoding {
                message: error.to_string(),
            })
        }
        .await;
        let reply = ServerMessage::Reply {
            id,
            outcome: Reply::from_result(result),
        };
        match write_control(&mut io, &reply).await {
            Err(ChannelError::Frame(FrameError::JsonTooLarge)) => {
                write_control(
                    &mut io,
                    &ServerMessage::Reply {
                        id,
                        outcome: Reply::Error {
                            error: RuntimeError::ControlMessageTooLarge,
                        },
                    },
                )
                .await?;
            }
            result => result?,
        }
    }
}

async fn reject(io: &mut (impl AsyncWrite + Unpin), error: Rejection) -> Result<(), ChannelError> {
    write_control(io, &ServerMessage::Rejected { error }).await
}

async fn read_control<T: DeserializeOwned>(
    io: &mut (impl AsyncRead + Unpin),
) -> Result<Option<T>, ChannelError> {
    match read_frame(io).await? {
        None => Ok(None),
        Some(Frame::Json(object)) => serde_json::from_value(Value::Object(object))
            .map(Some)
            .map_err(|_| ChannelError::InvalidMessage),
        Some(Frame::Binary { .. }) => Err(ChannelError::InvalidMessage),
    }
}

async fn write_control(
    io: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> Result<(), ChannelError> {
    let Value::Object(object) = serde_json::to_value(message).map_err(FrameError::Json)? else {
        return Err(ChannelError::InvalidMessage);
    };
    write_frame(io, &Frame::Json(object)).await?;
    io.flush().await.map_err(FrameError::Io)?;
    Ok(())
}

pub(crate) enum ResolvedAddress {
    Host,
    Project(PathBuf),
    Space { project: PathBuf, space: PathBuf },
}

impl RequestAddress {
    async fn resolve(
        &self,
        scope: Scope,
        runtime: &Arc<RuntimeHost>,
        caller: &Connection,
        may_serve: impl Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool,
    ) -> Result<ResolvedAddress, RuntimeError> {
        let project = match (scope, self) {
            (Scope::Host, Self::Host) => return Ok(ResolvedAddress::Host),
            (Scope::Project, Self::Project { project })
            | (Scope::Space, Self::Space { project, .. }) => project,
            _ => return Err(RuntimeError::AddressDenied),
        };
        let runtime = runtime.clone();
        let project = project.clone();
        let project = tokio::task::spawn_blocking(move || runtime.resolve_project(&project))
            .await
            .map_err(|_| RuntimeError::AddressDenied)?
            .map_err(|_| RuntimeError::AddressDenied)?;
        if !may_serve(caller, self, &project) {
            return Err(RuntimeError::AddressDenied);
        }

        let project = PathBuf::from(project.path);
        let Self::Space { space_id, .. } = self else {
            return Ok(ResolvedAddress::Project(project));
        };
        let space_id = space_id.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            resolve_space_target(&project, space_id.as_deref())
        })
        .await
        .map_err(|_| RuntimeError::AddressDenied)?
        .map_err(|_| RuntimeError::AddressDenied)?;
        Ok(ResolvedAddress::Space {
            project: resolved.project_path,
            space: resolved.space_path,
        })
    }
}

impl ResolvedAddress {
    pub(crate) fn project_path(&self) -> Result<Value, RuntimeError> {
        let path = match self {
            Self::Project(path) | Self::Space { project: path, .. } => path,
            Self::Host => return Err(RuntimeError::AddressDenied),
        };
        path.to_str()
            .map(|path| Value::String(path.to_owned()))
            .ok_or(RuntimeError::AddressDenied)
    }

    // Recheck the address in the decoded owner arguments after binding the
    // wire target. A declaration cannot authorize a different local scope.
    pub(crate) fn check(&self, decode: &Address<'_>) -> Result<(), RuntimeError> {
        let same_path = match (self, decode) {
            (Self::Host, Address::Host) => true,
            (Self::Project(expected), Address::Project(project)) => expected == Path::new(project),
            (
                Self::Space { project, space },
                Address::Space {
                    project: actual_project,
                    space: actual_space,
                }
                | Address::SpaceConfig {
                    project: actual_project,
                    space: actual_space,
                },
            ) => {
                space == Path::new(actual_space)
                    && actual_project.is_none_or(|path| project == Path::new(path))
            }
            _ => false,
        };
        same_path.then_some(()).ok_or(RuntimeError::AddressDenied)
    }
}

#[cfg(test)]
mod tests;
