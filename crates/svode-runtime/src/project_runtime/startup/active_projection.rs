//! The elected runtime's local Interface active context. This is only an
//! internally observable candidate, never a claim, tool grant or Work.

use std::sync::{Arc, Mutex, Weak};

use serde::{Deserialize, Serialize};

use super::{ProjectRuntime, StartupGate, ephemeral::ObservedLocalActiveSource};
use crate::channel::ResolvedAddress;
use crate::identity::{ProjectAddress, RuntimeHost};
use crate::mcp::context::ActiveProjectContext;
use crate::registry::{ChannelReply, Invocation, decode_parameters, encode_result};
use crate::{
    Capability, ChannelCapability, ChannelRegistry, Connection, Kind, RuntimeError, Scope,
};

pub const PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT: &str = "publish_local_mcp_active_context";

/// No paths or connection identity can be supplied by the client. A
/// selection is typed; clear is distinct from selecting the root Space.
#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum LocalMcpActiveContextUpdate {
    Set {
        revision: u64,
        project: ProjectAddress,
        space_id: Option<String>,
    },
    Clear {
        revision: u64,
    },
}

impl LocalMcpActiveContextUpdate {
    fn revision(&self) -> u64 {
        match self {
            Self::Set { revision, .. } | Self::Clear { revision } => *revision,
        }
    }
}

#[derive(Default)]
pub(super) struct ActiveProjectionState {
    // Tombstone: older publishers can never resurrect after clear/drop.
    generation: u64,
    publication: Option<Arc<Publication>>,
}

struct Publication {
    stream: Weak<()>,
    source: ObservedLocalActiveSource,
}

struct Publisher {
    gate: Weak<StartupGate>,
    stream: Weak<()>,
    generation: u64,
    revision: Mutex<u64>,
}

impl Publisher {
    // Reserve before any source observation awaits. A previous selection
    // from this publisher is no longer the reported focus. Merely joining,
    // or an invalid first publication, cannot supersede another publisher.
    fn reserve(&self, revision: u64) -> Result<(), RuntimeError> {
        let gate = self.gate.upgrade().ok_or(RuntimeError::AddressDenied)?;
        let mut latest = self.revision.lock().unwrap();
        let mut state = gate.active_projection.lock().unwrap();
        if self.stream.strong_count() == 0
            || revision <= *latest
            || state.generation > self.generation
        {
            return Err(RuntimeError::AddressDenied);
        }
        *latest = revision;
        if state.generation == self.generation {
            state.publication = None;
        }
        Ok(())
    }

    fn commit(
        &self,
        revision: u64,
        source: Option<ObservedLocalActiveSource>,
    ) -> Result<(), RuntimeError> {
        let gate = self.gate.upgrade().ok_or(RuntimeError::AddressDenied)?;
        let latest = self.revision.lock().unwrap();
        let mut state = gate.active_projection.lock().unwrap();
        if self.stream.strong_count() == 0
            || revision != *latest
            || state.generation > self.generation
        {
            return Err(RuntimeError::AddressDenied);
        }
        state.generation = self.generation;
        state.publication = source.map(|source| {
            Arc::new(Publication {
                stream: self.stream.clone(),
                source,
            })
        });
        Ok(())
    }

    async fn update(
        &self,
        projects: &ProjectRuntime,
        update: LocalMcpActiveContextUpdate,
    ) -> Result<(), RuntimeError> {
        let revision = update.revision();
        self.reserve(revision)?;
        match update {
            LocalMcpActiveContextUpdate::Clear { .. } => self.commit(revision, None),
            LocalMcpActiveContextUpdate::Set {
                project, space_id, ..
            } => projects
                .with_observed_local_active_source(&project, space_id.as_deref(), None, |source| {
                    self.commit(revision, Some(source))
                })
                .await
                .map_err(|_| RuntimeError::AddressDenied)?,
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        if let Some(gate) = self.gate.upgrade() {
            let mut state = gate.active_projection.lock().unwrap();
            if state.generation == self.generation {
                state.publication = None;
            }
        }
    }
}

impl ProjectRuntime {
    /// In-process candidate only. Re-observe the original source and weak
    /// physical generation, and return it only while the exact publication
    /// and accepted stream are still current. No Interface or Agent read
    /// operation exposes the local paths.
    pub async fn current_local_mcp_active_context(&self) -> Option<ActiveProjectContext> {
        let gate = self.startup.as_ref()?;
        let publication = gate.active_projection.lock().unwrap().publication.clone()?;
        let result = self
            .with_observed_local_active_source(
                &publication.source.address,
                publication.source.target.active_space_id.as_deref(),
                Some(&publication.source),
                |current| {
                    let state = gate.active_projection.lock().unwrap();
                    (publication.stream.strong_count() != 0
                        && state
                            .publication
                            .as_ref()
                            .is_some_and(|actual| Arc::ptr_eq(actual, &publication)))
                    .then_some(current.target)
                },
            )
            .await
            .ok()
            .flatten();
        if result.is_none() {
            let mut state = gate.active_projection.lock().unwrap();
            if state
                .publication
                .as_ref()
                .is_some_and(|actual| Arc::ptr_eq(actual, &publication))
            {
                state.publication = None;
            }
        }
        result
    }
}

impl ChannelRegistry {
    /// Only the actual bare Interface R2 branch can attach the one-time
    /// native publisher to this exact prepared runtime. OwnerHello, Agent
    /// and caller-constructed connections have no native witness here.
    pub fn with_local_mcp_active_context(
        mut self,
        runtime: Arc<RuntimeHost>,
        projects: Arc<ProjectRuntime>,
        caller: &Connection,
    ) -> Self {
        let Some(gate) = projects
            .startup
            .as_ref()
            .filter(|gate| Arc::ptr_eq(&gate.host, &runtime))
        else {
            return self;
        };
        let Some((generation, stream)) = caller.take_local_active_publisher(&runtime) else {
            return self;
        };
        let publisher = Arc::new(Publisher {
            gate: Arc::downgrade(gate),
            stream,
            generation,
            revision: Mutex::new(0),
        });
        self.push(ChannelCapability {
            capability: Capability::LocalMcpActiveContext,
            select: crate::registry::OperationMembership::Interface(|name| {
                (name == PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT)
                    .then_some((Scope::Host, Kind::Subscription))
            }),
            dispatch: Box::new(move |_, invocation| {
                let publisher = publisher.clone();
                let projects = projects.clone();
                Box::pin(async move {
                    let Invocation::Channel {
                        params,
                        address: ResolvedAddress::Host,
                        ..
                    } = invocation
                    else {
                        return Err(RuntimeError::AddressDenied);
                    };
                    let update = decode_parameters(serde_json::Value::Object(params))?;
                    publisher.update(&projects, update).await?;
                    Ok(ChannelReply {
                        encoded: encode_result((), false).await?,
                        stop: None,
                    })
                })
            }),
            routine_outcome: None,
            authorize_outcome: Box::new(|_| {
                Box::pin(async { Err(RuntimeError::CapabilityUnavailable) })
            }),
        });
        self
    }
}
