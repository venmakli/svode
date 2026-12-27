//! Generation 1 handshake and registry calls over the runtime byte channel.

mod client;
mod events;
mod flow;
mod identity;
mod messages;
pub(crate) mod owner_profile;
mod positioned;
mod server;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use svode_core::page::resolve_space_target;
use svode_core::project::registry::RegistryEntry;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::framing::{Frame, FrameError, MAX_PAYLOAD_LEN, read_frame, write_frame};
use crate::identity::RuntimeHost;
use crate::signals::SignalScope;
use crate::{Address, Connection, RuntimeError, Scope};

pub use crate::outcomes::{OperationKey, OperationOutcome};
pub use client::ChannelClient;
pub use events::SignalNotification;
pub use flow::{ByteConfirmation, ByteStream, StreamEnd, TransferLifetime};
use flow::{Link, Writer};
pub use messages::AgentTool;
use messages::ServerMessage;
#[cfg(test)]
use messages::{ClientMessage, Reply};
pub use positioned::{
    ChannelStreamProvider, ChannelUploadProvider, PositionedItem, PositionedStream, ResumePosition,
    StreamQuery, StreamSource,
};
pub(crate) use server::serve_agent_channel;
pub use server::{ChannelResources, serve_channel, serve_channel_with_registry};
pub use svode_protocol::{
    AgentHelloContext, ClientClass, ClientHello, Generations, MachineIdentity, Rejection,
    RequestAddress, ServerHello, ShortTopologyContext,
};

const CONFIRM_OWNER_PROFILE: &str = "confirm_owner_profile";
const READ_OWNER_PROFILE: &str = "read_owner_profile";
const UPDATE_OWNER_PROFILE: &str = "update_owner_profile";

/// Resource budget of one existing byte connection in either direction.
pub const MAX_STREAMS_PER_DIRECTION: usize = flow::MAX_STREAMS;

pub use svode_protocol::{GENERATION, SUPPORTED_GENERATIONS};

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
    #[error("runtime transfer exceeds the connection's resource limits")]
    TransferLimit,
    #[error("invalid runtime stream offset, credit, or lifecycle")]
    InvalidFlow,
    #[error("runtime stream ended with {0:?}")]
    StreamClosed(StreamEnd),
    #[error("runtime request was cancelled")]
    Cancelled,
    #[error("runtime stream has a position gap")]
    PositionGap,
    #[error("runtime operation failed: {0:?}")]
    Operation(RuntimeError),
}

async fn run_link<S, F, Fut>(
    io: S,
    link: &Arc<Link>,
    writer: Writer,
    signals: &events::SignalQueue,
    dispatch: F,
) -> Result<(), ChannelError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(mpsc::Receiver<Frame>) -> Fut,
    Fut: Future<Output = Result<(), ChannelError>>,
{
    let (mut input, output) = tokio::io::split(io);
    let (received, inbox) = mpsc::channel(32);
    let reader = async {
        while let Some(frame) = read_frame(&mut input).await? {
            received
                .send(frame)
                .await
                .map_err(|_| ChannelError::Closed)?;
        }
        drop(received);
        Ok::<_, ChannelError>(())
    };
    let read_and_dispatch = async {
        let dispatcher = dispatch(inbox);
        tokio::pin!(reader, dispatcher);
        tokio::select! {
            result = &mut dispatcher => result,
            result = &mut reader => {
                result?;
                dispatcher.await
            }
        }
    };
    tokio::select! {
        result = read_and_dispatch => result,
        result = writer.run(output, link, signals) => result,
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
        Some(Frame::Json(object)) => decode(object).map(Some),
        Some(Frame::Binary { .. }) => Err(ChannelError::InvalidMessage),
    }
}

async fn write_control(
    io: &mut (impl AsyncWrite + Unpin),
    message: &impl Serialize,
) -> Result<(), ChannelError> {
    write_frame(io, &control_frame(message)?).await?;
    io.flush().await.map_err(FrameError::Io)?;
    Ok(())
}

fn decode<T: DeserializeOwned>(object: Map<String, Value>) -> Result<T, ChannelError> {
    serde_json::from_value(Value::Object(object)).map_err(|_| ChannelError::InvalidMessage)
}

fn control_frame(message: &impl Serialize) -> Result<Frame, ChannelError> {
    match serde_json::to_value(message).map_err(FrameError::Json)? {
        Value::Object(object) => Ok(Frame::Json(object)),
        _ => Err(ChannelError::InvalidMessage),
    }
}

fn fits_control(frame: &Frame) -> Result<bool, ChannelError> {
    let Frame::Json(object) = frame else {
        return Err(ChannelError::InvalidMessage);
    };
    Ok(serde_json::to_vec(object).map_err(FrameError::Json)?.len() <= MAX_PAYLOAD_LEN)
}

/// Drop all connection-owned transport resources, including if the host
/// cancels its connection task.
struct CloseLink(Arc<Link>);

impl Drop for CloseLink {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[derive(Clone)]
pub enum ResolvedAddress {
    Host,
    Project(PathBuf),
    Space {
        project: PathBuf,
        space: PathBuf,
    },
    /// Only the protected Agent registry can issue this address.
    /// The actual source is resolved from the current managed Work
    /// rather than from a caller-supplied project id or path.
    ManagedAgentProject,
}

trait ResolveAddress {
    fn scope(&self) -> Scope;
    async fn resolve(
        &self,
        scope: Scope,
        runtime: &Arc<RuntimeHost>,
        caller: &Connection,
        may_serve: impl Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool,
    ) -> Result<ResolvedAddress, RuntimeError>;
}

impl ResolveAddress for RequestAddress {
    fn scope(&self) -> Scope {
        match self {
            Self::Host => Scope::Host,
            Self::Project { .. } => Scope::Project,
            Self::Space { .. } => Scope::Space,
        }
    }

    async fn resolve(
        &self,
        scope: Scope,
        runtime: &Arc<RuntimeHost>,
        caller: &Connection,
        may_serve: impl Fn(&Connection, &RequestAddress, &RegistryEntry) -> bool,
    ) -> Result<ResolvedAddress, RuntimeError> {
        let project = match (scope, self) {
            (Scope::Host | Scope::HostOrProject, Self::Host) => return Ok(ResolvedAddress::Host),
            (Scope::Project | Scope::HostOrProject, Self::Project { project })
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
            return tokio::task::spawn_blocking(move || std::fs::canonicalize(project))
                .await
                .map_err(|_| RuntimeError::AddressDenied)?
                .map(ResolvedAddress::Project)
                .map_err(|_| RuntimeError::AddressDenied);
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
    pub(crate) fn read_scope(&self) -> Result<Address<'_>, RuntimeError> {
        match self {
            Self::Host => Ok(Address::Host),
            Self::Project(project) => Ok(Address::Project(
                project.to_str().ok_or(RuntimeError::AddressDenied)?,
            )),
            Self::ManagedAgentProject => Err(RuntimeError::AddressDenied),
            Self::Space { project, space } => Ok(Address::Space {
                project: Some(project.to_str().ok_or(RuntimeError::AddressDenied)?),
                space: space.to_str().ok_or(RuntimeError::AddressDenied)?,
            }),
        }
    }

    fn signal_scope(&self) -> Result<SignalScope, RuntimeError> {
        let as_string = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or(RuntimeError::AddressDenied)
        };
        match self {
            Self::Host => Ok(SignalScope::Host),
            Self::ManagedAgentProject => Err(RuntimeError::AddressDenied),
            Self::Project(project) => Ok(SignalScope::Project {
                project: as_string(project)?,
            }),
            Self::Space { project, space } => Ok(SignalScope::Space {
                project: as_string(project)?,
                space: as_string(space)?,
            }),
        }
    }

    pub(crate) fn project_path(&self) -> Result<Value, RuntimeError> {
        let path = match self {
            Self::Project(path) | Self::Space { project: path, .. } => path,
            Self::Host | Self::ManagedAgentProject => return Err(RuntimeError::AddressDenied),
        };
        path.to_str()
            .map(|path| Value::String(path.to_owned()))
            .ok_or(RuntimeError::AddressDenied)
    }

    pub(crate) fn optional_project_path(&self) -> Result<Value, RuntimeError> {
        match self {
            Self::Host => Ok(Value::Null),
            _ => self.project_path(),
        }
    }

    pub(crate) fn space_set(&self) -> Result<Value, RuntimeError> {
        Ok(Value::Array(vec![self.space_path()?]))
    }

    pub(crate) fn space_path(&self) -> Result<Value, RuntimeError> {
        let Self::Space { space, .. } = self else {
            return Err(RuntimeError::AddressDenied);
        };
        space
            .to_str()
            .map(|path| Value::String(path.to_owned()))
            .ok_or(RuntimeError::AddressDenied)
    }

    pub(crate) async fn check_contained_parameters(
        &self,
        params: &Map<String, Value>,
        fields: &[&str],
    ) -> Result<(), RuntimeError> {
        use svode_core::git::path::{RootMode, contained_file, normalize_repo_relative};

        let Self::Space { space, .. } = self else {
            return Err(RuntimeError::AddressDenied);
        };
        let paths = fields
            .iter()
            .filter_map(|field| params.get(*field).and_then(Value::as_str))
            .map(|path| normalize_repo_relative(path, RootMode::Allow))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| RuntimeError::AddressDenied)?;
        let root = space.clone();
        tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .filter(|path| path != ".")
                .try_for_each(|path| {
                    contained_file(&root, &path)
                        .map(|_| ())
                        .map_err(|_| RuntimeError::AddressDenied)
                })
        })
        .await
        .map_err(|_| RuntimeError::AddressDenied)?
    }

    pub(crate) fn document_pair_parameters(
        &self,
        mut params: Map<String, Value>,
        fields: &[&str],
    ) -> Result<Map<String, Value>, RuntimeError> {
        use svode_core::git::path::{RootMode, normalize_repo_relative};

        let Self::Project(project) = self else {
            return Err(RuntimeError::AddressDenied);
        };
        for field in fields {
            let path = params.get_mut(*field).ok_or(RuntimeError::AddressDenied)?;
            let relative = normalize_repo_relative(
                path.as_str().ok_or(RuntimeError::AddressDenied)?,
                RootMode::Allow,
            )
            .map_err(|_| RuntimeError::AddressDenied)?;
            let document = project.join(relative);
            *path = Value::String(
                document
                    .to_str()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned(),
            );
        }
        Ok(params)
    }

    // Recheck the address in the decoded owner arguments after binding the
    // wire target. A declaration cannot authorize a different local scope.
    pub(crate) fn check(&self, decode: &Address<'_>) -> Result<(), RuntimeError> {
        let same_path = match (self, decode) {
            (Self::Host, Address::Host) => true,
            (Self::Project(expected), Address::Project(project)) => expected == Path::new(project),
            (Self::Project(expected), Address::DocumentPair { source, target }) => {
                Path::new(source).starts_with(expected) && Path::new(target).starts_with(expected)
            }
            (Self::Space { .. }, Address::ReleaseSpace(_)) => true,
            (Self::Space { space, .. }, Address::SpaceSet(spaces)) => {
                matches!(spaces, [actual] if Path::new(actual) == space)
            }
            (Self::Space { space, .. }, Address::AgentWorkdir(cwd)) => space == cwd,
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
