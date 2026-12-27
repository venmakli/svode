use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

use serde_json::{Map, Value};
use svode_tools::{
    catalog::is_mutating_tool,
    dispatch::{requires_project, served_definitions},
    host::ToolHost,
};

use crate::{
    Capability, Connection, Kind, Projection, RuntimeError, Scope,
    channel::{AgentTool, OperationKey, OperationOutcome, RequestAddress, ResolvedAddress},
};

pub(crate) type OperationFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, RuntimeError>> + Send + 'a>>;

/// Map domain failures at dispatch, keeping the protocol independent of domain types.
pub(crate) trait OperationError {
    fn into_runtime_error(self) -> RuntimeError;
}

impl OperationError for RuntimeError {
    fn into_runtime_error(self) -> RuntimeError {
        self
    }
}

impl OperationError for crate::error::AppError {
    fn into_runtime_error(self) -> RuntimeError {
        self.into()
    }
}

impl OperationError for crate::pages::TreeLoadError {
    fn into_runtime_error(self) -> RuntimeError {
        self.into()
    }
}

/// Authenticated outer channel input. It is not decoded from operation
/// parameters, and carries only a weak reference to native peer lifetime.
pub struct ChannelCallContext {
    caller: Connection,
    target: RequestAddress,
    key: Option<OperationKey>,
}

impl ChannelCallContext {
    pub(crate) fn new(
        caller: &Connection,
        target: RequestAddress,
        key: Option<OperationKey>,
    ) -> Self {
        Self {
            caller: caller.for_invocation(),
            target,
            key,
        }
    }

    pub fn caller(&self) -> &Connection {
        &self.caller
    }

    pub fn target(&self) -> &RequestAddress {
        &self.target
    }

    pub fn key(&self) -> Option<OperationKey> {
        self.key
    }
}

pub(crate) enum Invocation {
    Embedded(Value),
    Channel {
        params: Map<String, Value>,
        address: ResolvedAddress,
        context: Option<Box<ChannelCallContext>>,
    },
}

pub(crate) struct ChannelReply {
    pub(crate) encoded: String,
    pub(crate) stop: Option<crate::lifecycle::StopReceipt>,
}

type ChannelDispatch = dyn Fn(
        &str,
        Invocation,
    ) -> futures_util::future::BoxFuture<'static, Result<ChannelReply, RuntimeError>>
    + Send
    + Sync;
type ChannelAdmission = dyn Fn(ResolvedAddress) -> Pin<Box<dyn Future<Output = Result<(), RuntimeError>> + Send>>
    + Send
    + Sync;

pub(crate) type ChannelOutcome = dyn Fn(
        ChannelCallContext,
    ) -> futures_util::future::BoxFuture<'static, Result<OperationOutcome, RuntimeError>>
    + Send
    + Sync;

/// One complete capability with its owner on this byte-channel placement.
pub struct ChannelCapability {
    pub(crate) capability: Capability,
    pub(crate) select: OperationMembership,
    pub(crate) dispatch: Box<ChannelDispatch>,
    pub(crate) authorize_outcome: Box<ChannelAdmission>,
    pub(crate) routine_outcome: Option<Box<ChannelOutcome>>,
}

/// Operation names are local to a projection. Interface membership is its
/// existing typed registry; Agent membership is the exact served catalog.
pub(crate) enum OperationMembership {
    Interface(fn(&str) -> Option<(Scope, Kind)>),
    Agent(ServedAgentOperations),
}

/// Only the registry can construct this membership, from served definitions.
pub(crate) struct ServedAgentOperations(HashMap<&'static str, (Scope, Kind)>);

impl OperationMembership {
    fn projection(&self) -> Projection {
        match self {
            Self::Interface(_) => Projection::Interface,
            Self::Agent(_) => Projection::Agent,
        }
    }

    fn lookup(&self, name: &str) -> Option<(Scope, Kind)> {
        match self {
            Self::Interface(select) => select(name),
            Self::Agent(operations) => operations.0.get(name).copied(),
        }
    }
}

impl ChannelCapability {
    /// Prepare the Agent-only call group from an actual host's served tools.
    /// The placement must supply the invocation owner; this gate does not
    /// create a ToolHost, choose a RequestTarget, establish managed provenance
    /// or activate a listener. No tools are bound at ordinary startup yet.
    pub fn bind_agent_tools<H, F, T>(host: Arc<H>, invoke: F) -> Option<Self>
    where
        H: ToolHost + Send + 'static,
        F: Fn(Arc<H>, String, Map<String, Value>, ResolvedAddress) -> T + Send + Sync + 'static,
        T: Future<Output = Result<Value, RuntimeError>> + Send + 'static,
    {
        Self::bind_agent_tool_definitions(
            served_definitions(host.as_ref()),
            move |name, params, address| invoke(host.clone(), name, params, address),
        )
    }

    /// The prepared actual server freezes the current catalogue from its
    /// existing ToolHost policy before the per-call admitted host exists.
    /// This binds the same Agent operation group, not another tool route.
    pub fn bind_prepared_agent_tools<F, T>(serves: impl Fn(&str) -> bool, invoke: F) -> Option<Self>
    where
        F: Fn(String, Map<String, Value>, ResolvedAddress) -> T + Send + Sync + 'static,
        T: Future<Output = Result<Value, RuntimeError>> + Send + 'static,
    {
        Self::bind_agent_tool_definitions(
            svode_tools::catalog::definitions()
                .into_iter()
                .filter(|definition| serves(definition.name))
                .collect(),
            invoke,
        )
    }

    fn bind_agent_tool_definitions<F, T>(
        definitions: Vec<svode_tools::catalog::ToolDefinition>,
        invoke: F,
    ) -> Option<Self>
    where
        F: Fn(String, Map<String, Value>, ResolvedAddress) -> T + Send + Sync + 'static,
        T: Future<Output = Result<Value, RuntimeError>> + Send + 'static,
    {
        let operations: HashMap<_, _> = definitions
            .into_iter()
            .map(|definition| {
                let name = definition.name;
                let scope = if requires_project(name) {
                    Scope::Project
                } else {
                    Scope::Host
                };
                let kind = match is_mutating_tool(name) {
                    Some(true) => Kind::Change,
                    Some(false) => Kind::Read,
                    None => unreachable!("served definitions come from the tool catalog"),
                };
                (name, (scope, kind))
            })
            .collect();
        if operations.is_empty() {
            return None;
        }
        let invoke = Arc::new(invoke);
        Some(Self {
            capability: Capability::AgentTools,
            select: OperationMembership::Agent(ServedAgentOperations(operations)),
            dispatch: Box::new(move |name, invocation| {
                let Invocation::Channel {
                    params, address, ..
                } = invocation
                else {
                    return Box::pin(async { Err(RuntimeError::ProjectionDenied) });
                };
                let invoke = invoke.clone();
                let name = name.to_owned();
                Box::pin(async move {
                    Ok(ChannelReply {
                        encoded: encode_result(invoke(name, params, address).await?, true).await?,
                        stop: None,
                    })
                })
            }),
            routine_outcome: None,
            authorize_outcome: Box::new(|_| {
                Box::pin(async { Err(RuntimeError::ProjectionDenied) })
            }),
        })
    }
}

/// The placement binds owners for the capabilities it can actually serve.
enum AgentTarget {
    Frozen(Option<std::path::PathBuf>),
    Managed,
}

pub struct ChannelRegistry {
    groups: Vec<ChannelCapability>,
    pub(crate) local_registered_metadata: bool,
    agent_origin_error: Option<RuntimeError>,
    agent_project: Option<crate::identity::ProjectAddress>,
    // A contextual Agent address can represent an unsaved local project.
    // This path is selected once by the accepting owner, never decoded
    // from the request's address.
    agent_local_target: Option<AgentTarget>,
    pub(crate) lifecycle: Option<crate::lifecycle::Lifecycle>,
    pub(crate) git_runtime: Option<std::sync::Arc<svode_core::git::state::GitRuntime>>,
    pub(crate) streams:
        Option<std::sync::Arc<dyn crate::channel::ChannelStreamProvider + Send + Sync>>,
    pub(crate) uploads:
        Option<std::sync::Arc<dyn crate::channel::ChannelUploadProvider + Send + Sync>>,
}

impl ChannelRegistry {
    pub fn new(groups: impl IntoIterator<Item = ChannelCapability>) -> Self {
        let mut registry = Self {
            groups: Vec::new(),
            local_registered_metadata: false,
            agent_origin_error: None,
            agent_project: None,
            agent_local_target: None,
            lifecycle: None,
            git_runtime: None,
            streams: None,
            uploads: None,
        };
        for group in groups {
            registry.push(group);
        }
        registry
    }

    /// The actual native accepting owner has no positively matched
    /// producer. Do not resolve a project or advertise a tool capability.
    pub fn refused_agent_origin() -> Self {
        Self::refused_agent_context(RuntimeError::operation(
            "AGENT_CALLER_ORIGIN_UNVERIFIED",
            serde_json::json!({"message": "The origin of this automatic Agent call could not be verified."}),
        ))
    }

    pub fn refused_agent_context(error: RuntimeError) -> Self {
        let mut registry = Self::new([]);
        registry.agent_origin_error = Some(error);
        registry
    }

    /// The accepting native Agent owner has frozen this exact project. The
    /// client may discover its address, never select one using this metadata.
    pub fn with_agent_project(mut self, project: crate::identity::ProjectAddress) -> Self {
        self.agent_project = Some(project);
        self
    }

    /// Bind an exact connection-scoped opaque address to its frozen local
    /// target. It is not a project registration or a physical claim.
    pub fn with_agent_local_target(
        mut self,
        machine_id: uuid::Uuid,
        root: Option<std::path::PathBuf>,
    ) -> Self {
        self.agent_project = Some(crate::identity::ProjectAddress {
            machine_id,
            project_id: uuid::Uuid::new_v4().to_string(),
        });
        self.agent_local_target = Some(AgentTarget::Frozen(root));
        self
    }

    pub fn with_managed_agent_target(mut self, machine_id: uuid::Uuid) -> Self {
        self.agent_project = Some(crate::identity::ProjectAddress {
            machine_id,
            project_id: uuid::Uuid::new_v4().to_string(),
        });
        self.agent_local_target = Some(AgentTarget::Managed);
        self
    }

    pub(crate) fn resolve_agent_local_target(
        &self,
        caller: &Connection,
        scope: Scope,
        address: &RequestAddress,
    ) -> Option<Result<ResolvedAddress, RuntimeError>> {
        let target = self.agent_local_target.as_ref()?;
        if caller.projection() != Projection::Agent {
            return None;
        }
        Some(match (scope, address) {
            (Scope::Host, RequestAddress::Host) => Ok(ResolvedAddress::Host),
            (Scope::Project, RequestAddress::Project { project })
                if self.agent_project.as_ref() == Some(project) =>
            {
                match target {
                    AgentTarget::Managed => Ok(ResolvedAddress::ManagedAgentProject),
                    AgentTarget::Frozen(root) => root.clone().map(ResolvedAddress::Project).ok_or_else(|| {
                        RuntimeError::operation("PROJECT_REQUIRED",
                            serde_json::json!({"message":"No local project was selected for this Agent connection."}))
                    }),
                }
            }
            _ => Err(RuntimeError::AddressDenied),
        })
    }

    fn require_agent_origin(&self) -> Result<(), RuntimeError> {
        self.agent_origin_error.clone().map_or(Ok(()), Err)
    }

    pub(crate) fn agent_catalogue(
        &self,
        connection: &Connection,
    ) -> Result<Vec<AgentTool>, RuntimeError> {
        if connection.projection() != Projection::Agent {
            return Err(RuntimeError::ProjectionDenied);
        }
        self.require_agent_origin()?;
        let group = self
            .groups
            .iter()
            .find(|group| group.capability == Capability::AgentTools)
            .ok_or(RuntimeError::CapabilityUnavailable)?;
        let project = self
            .agent_project
            .as_ref()
            .ok_or(RuntimeError::AddressDenied)?;
        svode_tools::catalog::definitions()
            .into_iter()
            .filter_map(|definition| {
                let (scope, _) = group.select.lookup(definition.name)?;
                Some(
                    serde_json::to_value(&definition)
                        .map(|definition| AgentTool {
                            definition,
                            address: match scope {
                                Scope::Host => RequestAddress::Host,
                                Scope::Project => RequestAddress::Project {
                                    project: project.clone(),
                                },
                                Scope::Space | Scope::HostOrProject => {
                                    unreachable!("Agent catalogue has only host and project tools")
                                }
                            },
                        })
                        .map_err(|error| RuntimeError::ResponseEncoding {
                            message: error.to_string(),
                        }),
                )
            })
            .collect()
    }

    /// Only the authenticated local Interface may read saved session lists
    /// and maintain navigation for registered, unopened projects. This does
    /// not admit stores, watchers, arbitrary operations or another owner.
    pub fn with_local_registered_metadata(mut self) -> Self {
        self.local_registered_metadata = true;
        self
    }

    pub(crate) fn push(&mut self, group: ChannelCapability) {
        assert_eq!(
            group.capability == Capability::AgentTools,
            group.select.projection() == Projection::Agent,
            "the served tool catalog is Agent-only"
        );
        assert!(
            !self
                .groups
                .iter()
                .any(|bound| bound.capability == group.capability),
            "a runtime capability can only have one owner: {:?}",
            group.capability
        );
        self.groups.push(group);
    }

    pub fn with_lifecycle(mut self, lifecycle: crate::lifecycle::Lifecycle) -> Self {
        assert!(
            self.lifecycle.is_none(),
            "only one runtime lifecycle may be bound"
        );
        self.push(lifecycle.bind_channel());
        self.lifecycle = Some(lifecycle);
        self
    }

    /// Every writer in this connection uses the installation's existing
    /// Git runtime, not an authority owned by the channel.
    pub fn with_git_runtime(
        mut self,
        git: std::sync::Arc<svode_core::git::state::GitRuntime>,
    ) -> Self {
        assert!(self.git_runtime.is_none(), "one Git owner per placement");
        self.git_runtime = Some(git);
        self
    }

    /// A connection-owned stream provider can share per-call delivery state with its bound operations.
    pub fn with_streams(
        mut self,
        owner: std::sync::Arc<impl crate::channel::ChannelStreamProvider + Send + 'static>,
    ) -> Self {
        assert!(self.streams.is_none(), "one connection stream owner");
        self.streams = Some(owner);
        self
    }

    pub fn with_uploads(
        mut self,
        owner: std::sync::Arc<impl crate::channel::ChannelUploadProvider + Send + 'static>,
    ) -> Self {
        assert!(self.uploads.is_none(), "one connection upload owner");
        self.uploads = Some(owner);
        self
    }

    pub(crate) fn capabilities(&self, connection: &Connection) -> Vec<Capability> {
        self.groups
            .iter()
            .filter(|group| group.select.projection() == connection.projection())
            .map(|group| group.capability)
            .collect()
    }

    /// The existing upload, positioned stream and interest APIs are
    /// Interface-owned. An Agent call capability never grants these controls.
    pub(crate) fn admit_capability(
        &self,
        connection: &Connection,
        capability: Capability,
    ) -> Result<(), RuntimeError> {
        if connection.projection() != Projection::Interface {
            return Err(RuntimeError::ProjectionDenied);
        }
        if self.groups.iter().any(|group| {
            group.select.projection() == connection.projection() && group.capability == capability
        }) {
            Ok(())
        } else if self
            .groups
            .iter()
            .any(|group| group.capability == capability)
        {
            Err(RuntimeError::ProjectionDenied)
        } else {
            Err(RuntimeError::CapabilityUnavailable)
        }
    }

    pub(crate) fn admit(
        &self,
        connection: &Connection,
        name: &str,
    ) -> Result<(Scope, Kind, &ChannelCapability), RuntimeError> {
        let projection = connection.projection();
        if projection == Projection::Agent {
            self.require_agent_origin()?;
        }
        let mut owned = false;
        for group in &self.groups {
            if group.select.projection() == projection {
                owned = true;
                if let Some((scope, kind)) = group.select.lookup(name) {
                    return Ok((scope, kind, group));
                }
            }
        }
        if (projection == Projection::Agent && !owned)
            || self.groups.iter().any(|group| {
                group.select.projection() != projection && group.select.lookup(name).is_some()
            })
        {
            Err(RuntimeError::ProjectionDenied)
        } else {
            Err(RuntimeError::CapabilityUnavailable)
        }
    }
}

pub(crate) fn decode_parameters<T: serde::de::DeserializeOwned>(
    params: Value,
) -> Result<T, RuntimeError> {
    serde_json::from_value(params).map_err(|error| RuntimeError::InvalidParameters {
        message: error.to_string(),
    })
}

pub(crate) async fn encode_result<T: serde::Serialize + Send + 'static>(
    result: T,
    on_channel: bool,
) -> Result<String, RuntimeError> {
    let encode = move || {
        serde_json::to_string(&result).map_err(|error| RuntimeError::ResponseEncoding {
            message: error.to_string(),
        })
    };
    if on_channel {
        // Encoding large snapshots must not occupy the connection driver.
        tokio::task::spawn_blocking(encode).await.map_err(|error| {
            RuntimeError::ResponseEncoding {
                message: error.to_string(),
            }
        })?
    } else {
        encode()
    }
}

/// Placement information projected from the same declaration as dispatch.
#[derive(Clone, Copy)]
pub struct OperationRouting {
    pub capability: Capability,
    pub scope: Scope,
    pub kind: Kind,
    pub channel_fields: Option<&'static [&'static str]>,
    pub relative_fields: &'static [&'static str],
    pub channel_stream: bool,
}

// Keep wire names, signatures, classification and dispatch in the same table.
macro_rules! operations {
    (capability $capability:ident; $(
        trait $host:ident {
            $($variant:ident => $method:ident($($param:ident: $ty:ty),*)
              -> $result:ty, $error:ty; $scope:ident, $kind:ident;
              |$args:ident| $address:expr;
              $(@version $version:literal;)?
              $(@stream $stream:ident;)?
              $(@relative [$($relative:literal),+];)?
              $(@contained [$($contained:literal),+];)?
              $(@channel [$($field:literal => $context:ident),* $(,)?];)?
              $(@call_context $call_context:ident;)?
              $(@routine_outcome $routine_outcome:ident;)?)*
        }
    )+) => {
        $(#[allow(clippy::too_many_arguments)]
        pub trait $host {
            $(
                fn $method(&self, $($param: $ty),* $(, $call_context: Option<&$crate::registry::ChannelCallContext>)?)
                    -> impl std::future::Future<Output = Result<$result, $error>> + Send;
                $(
                    fn $routine_outcome(&self, context: $crate::registry::ChannelCallContext)
                        -> impl std::future::Future<Output = Result<$crate::channel::OperationOutcome, $crate::RuntimeError>> + Send;
                )?
            )*
        })+

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Operation { $($($variant,)*)+ }

        impl Operation {
            pub const ALL: &[Self] = &[$($(Self::$variant,)*)+];

            pub(crate) fn lookup(name: &str) -> Option<Self> {
                match name {
                    $($(stringify!($method) => Some(Self::$variant),)*)+
                    _ => None,
                }
            }

            pub fn name(self) -> &'static str {
                match self { $($(Self::$variant => stringify!($method),)*)+ }
            }

            pub fn capability(self) -> $crate::Capability {
                $crate::Capability::$capability
            }

            pub fn scope(self) -> $crate::Scope {
                match self {
                    $($(Self::$variant => $crate::Scope::$scope,)*)+
                }
            }

            pub fn kind(self) -> $crate::Kind {
                match self {
                    $($(Self::$variant => $crate::Kind::$kind,)*)+
                }
            }

            /// Bind this capability once every registered operation has a
            /// byte-channel address mapping and an owner in this placement.
            pub fn bind_channel(
                host: std::sync::Arc<impl $($host +)+ $crate::AddressResolver + Send + Sync + 'static>,
            ) -> Option<$crate::ChannelCapability> {
                if !Self::ALL.iter().all(|operation| match operation {
                    $($(Self::$variant => $crate::registry::channel_bound!($($stream)? $([$($field),*])?),)*)+
                }) {
                    return None;
                }
                let admission = host.clone();
                #[allow(unused_mut, unused_assignments)]
                let mut routine_outcome: Option<Box<$crate::registry::ChannelOutcome>> = None;
                $($($(
                    let outcome_host = host.clone();
                    routine_outcome = Some(Box::new(move |context| {
                        let host = outcome_host.clone();
                        Box::pin(async move { host.$routine_outcome(context).await })
                    }));
                )?)*)+
                Some($crate::ChannelCapability {
                    capability: $crate::Capability::$capability,
                    select: $crate::registry::OperationMembership::Interface(|name| Self::lookup(name)
                        .filter(|op| !op.uses_channel_stream())
                        .map(|op| (op.scope(), op.kind()))),
                    dispatch: Box::new(move |name, invocation| {
                        let operation = Self::lookup(name).expect("operation selected from this group");
                        let host = host.clone();
                        Box::pin(async move {
                            let encoded = operation.dispatch(host.as_ref(), invocation).await?;
                            Ok($crate::registry::ChannelReply { encoded, stop: None })
                        })
                    }),
                    routine_outcome,
                    authorize_outcome: Box::new(move |target| {
                        let host = admission.clone();
                        Box::pin(async move {
                            host.admit(target.read_scope()?).await?;
                            Ok(())
                        })
                    }),
                })
            }

            // Test-only registries do not need to classify embedded clients.
            #[cfg_attr(test, allow(dead_code))]
            pub(crate) fn inspect<T>(
                self,
                params: &serde_json::Value,
                inspect: impl FnOnce($crate::Address<'_>, $crate::OperationRouting) -> T,
            ) -> Result<T, $crate::RuntimeError> {
                match self {
                    $($(
                        Self::$variant => {
                            #[derive(serde::Deserialize)]
                            #[serde(rename_all = "camelCase")]
                            #[allow(dead_code)]
                            struct Parameters { $($param: $ty),* }
                            #[allow(unused_variables)]
                            let $args = <Parameters as serde::Deserialize>::deserialize(params)
                                .map_err(|error| $crate::RuntimeError::InvalidParameters {
                                    message: error.to_string(),
                                })?;
                            Ok(inspect($address, $crate::OperationRouting {
                                capability: self.capability(),
                                scope: self.scope(),
                                kind: self.kind(),
                                channel_fields: $crate::registry::channel_fields!($([$($field),*])?),
                                relative_fields: &[$($($relative),+)?],
                                channel_stream: self.uses_channel_stream(),
                            }))
                        }
                    )*)+
                }
            }

            /// Activities have a platform adapter on embedded IPC and use the
            /// channel's positioned stream controls on a byte connection.
            pub fn uses_channel_stream(self) -> bool {
                match self {
                    $($(Self::$variant => $crate::registry::is_stream!($($stream)?),)*)+
                }
            }

            pub(crate) fn dispatch(
                self,
                host: &(impl $($host +)+ $crate::AddressResolver + Sync),
                invocation: $crate::registry::Invocation,
            ) -> $crate::registry::OperationFuture<'_> {
                match self {
                    $($(
                        Self::$variant => {
                            // Keep each host future and its construction out of the shared dispatcher frame.
                            #[inline(never)]
                            fn call(
                                host: &(impl $host + $crate::AddressResolver + Sync),
                                invocation: $crate::registry::Invocation,
                            ) -> $crate::registry::OperationFuture<'_> {
                                Box::pin(async move {
                                    #[derive(serde::Deserialize)]
                                    #[serde(rename_all = "camelCase")]
                                    struct Parameters { $($param: $ty),* }

                                    #[allow(unused_variables)]
                                    let ($args, bound, context): (Parameters, Option<$crate::channel::ResolvedAddress>, Option<Box<$crate::registry::ChannelCallContext>>) = match invocation {
                                        $crate::registry::Invocation::Embedded(params) => (
                                            $crate::registry::decode_parameters(params)?,
                                            None,
                                            None,
                                        ),
                                        $crate::registry::Invocation::Channel { params, address, context } => {
                                            $(
                                                let params = address.document_pair_parameters(params, &[$($relative),+])?;
                                            )?
                                            $(
                                                address.check_contained_parameters(&params, &[$($contained),+]).await?;
                                            )?
                                            $(
                                                if !params.get($version).and_then(serde_json::Value::as_str)
                                                    .is_some_and(|value| !value.is_empty())
                                                {
                                                    return Err($crate::RuntimeError::InvalidParameters {
                                                        message: format!("{} must carry the version that was read", $version),
                                                    });
                                                }
                                            )?
                                            $crate::registry::decode_channel!(
                                                (params, address, context), Parameters, [$($param : $ty),*],
                                                $([$($field => $context),*])?
                                            )
                                        }
                                    };
                                    let on_channel = bound.is_some();
                                    let actual_address = $address;
                                    if let Some(bound) = bound {
                                        bound.check(&actual_address)?;
                                    }
                                    host.admit_operation(stringify!($method), actual_address).await?;
                                    let Parameters { $($param),* } = $args;
                                    $(let $call_context = context.as_deref();)?
                                    let result = host.$method($($param),* $(, $call_context)?).await
                                        .map_err($crate::registry::OperationError::into_runtime_error)?;
                                    $crate::registry::encode_result(result, on_channel).await
                                })
                            }

                            call(host, invocation)
                        }
                    )*)+
                }
            }
        }
    };
}

macro_rules! is_stream {
    (positioned) => {
        true
    };
    () => {
        false
    };
}

macro_rules! channel_fields {
    ([$($field:literal),*]) => { Some(&[$($field),*]) };
    () => { None };
}

macro_rules! channel_bound {
    (positioned) => {
        true
    };
    ([$($field:literal),*]) => {
        true
    };
    () => {
        false
    };
}

/// Bind path fields supplied only by the authenticated address. For a
/// nested optional owner, leave a missing/null owner absent; strict decoding
/// still requires every non-optional owner. A supplied address field is
/// always refused, including one nested in a DTO.
pub(crate) fn bind_address_parameter(
    params: &mut Map<String, Value>,
    field: &str,
    resolve: impl FnOnce() -> Result<Value, RuntimeError>,
) -> Result<(), RuntimeError> {
    let mut owner = params;
    let mut pieces = field.split('.').peekable();
    while let Some(piece) = pieces.next() {
        if pieces.peek().is_none() {
            if owner.contains_key(piece) {
                return Err(RuntimeError::AddressDenied);
            }
            owner.insert(piece.into(), resolve()?);
            return Ok(());
        }
        match owner.get_mut(piece) {
            Some(Value::Object(nested)) => owner = nested,
            None | Some(Value::Null) => return Ok(()),
            _ => return Err(RuntimeError::AddressDenied),
        }
    }
    Err(RuntimeError::AddressDenied)
}

macro_rules! decode_channel {
    (($params:ident, $address:ident, $call_context:ident), $parameters:ident, [$($name:ident : $ty:ty),*], [$($field:literal => $context:ident),*]) => {{
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct StrictParameters { $($name: $ty),* }

        #[allow(unused_mut)]
        let mut params = $params;
        $(
            $crate::registry::bind_address_parameter(&mut params, $field, || $address.$context())?;
        )*
        let StrictParameters { $($name),* } =
            $crate::registry::decode_parameters(serde_json::Value::Object(params))?;
        ($parameters { $($name),* }, Some($address), $call_context)
    }};
    (($params:ident, $address:ident, $call_context:ident), $parameters:ident, [$($name:ident : $ty:ty),*],) => {{
        let _ = ($params, $address, $call_context);
        return Err($crate::RuntimeError::CapabilityUnavailable);
    }};
}

macro_rules! space_address {
    ($args:ident) => {
        $crate::Address::Space {
            space: &$args.space,
            project: None,
        }
    };
    ($args:ident, project) => {
        $crate::Address::Space {
            space: &$args.space,
            project: $args.project_path.as_deref(),
        }
    };
}

macro_rules! register_operations {
    ($($group:ident: [$($host:ident),+]),+ $(,)?) => {
        #[allow(non_camel_case_types)]
        #[derive(Clone, Copy)]
        enum RegisteredOperation {
            $($group($group::Operation),)+
        }

        fn select_operation(
            connection: &Connection,
            name: &str,
            enabled: impl Fn(Capability) -> bool,
        ) -> Result<RegisteredOperation, RuntimeError> {
            if connection.projection() != Projection::Interface {
                return Err(RuntimeError::ProjectionDenied);
            }
            $(
                if let Some(operation) = $group::Operation::lookup(name) {
                    if !enabled(operation.capability()) {
                        return Err(RuntimeError::CapabilityUnavailable);
                    }
                    return Ok(RegisteredOperation::$group(operation));
                }
            )+
            Err(RuntimeError::CapabilityUnavailable)
        }

        /// Inspect the target of an existing embedded call before choosing
        /// the placement that will execute it.
        pub fn inspect_operation<T>(
            operation: &str,
            params: &Value,
            inspect: impl FnOnce(Address<'_>, OperationRouting) -> T,
        ) -> Result<T, RuntimeError> {
            $(
                if let Some(operation) = $group::Operation::lookup(operation) {
                    return operation.inspect(params, inspect);
                }
            )+
            Err(RuntimeError::CapabilityUnavailable)
        }

        pub async fn dispatch(
            connection: &Connection,
            host: &(impl $($($group::$host +)+)+ AddressResolver + Sync),
            capabilities: &[Capability],
            operation: &str,
            params: Value,
        ) -> Result<String, RuntimeError> {
            let invocation = registry::Invocation::Embedded(params);
            match select_operation(connection, operation, |capability| capabilities.contains(&capability))? {
                $(RegisteredOperation::$group(operation) => operation.dispatch(host, invocation).await,)+
            }
        }

        #[cfg(test)]
        #[test]
        fn operation_names_are_unique_across_groups() {
            let mut names = std::collections::HashSet::new();
            $(
                for operation in $group::Operation::ALL {
                    assert!(names.insert(operation.name()), "duplicate operation {}", operation.name());
                }
            )+
        }
    };
}

pub(crate) use {
    channel_bound, channel_fields, decode_channel, is_stream, operations, register_operations,
    space_address,
};
