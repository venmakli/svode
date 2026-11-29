use std::{future::Future, pin::Pin};

use serde_json::{Map, Value};

use crate::{
    Capability, Connection, Kind, Projection, RuntimeError, Scope, channel::ResolvedAddress,
    select_operation,
};

pub(crate) type OperationFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, RuntimeError>> + Send + 'a>>;

pub(crate) enum Invocation {
    Embedded(Value),
    Channel {
        params: Map<String, Value>,
        address: ResolvedAddress,
    },
}

type ChannelDispatch<'host> =
    dyn Fn(&str, Invocation) -> OperationFuture<'host> + Send + Sync + 'host;

/// One complete capability with its owner on this byte-channel placement.
pub struct ChannelCapability<'host> {
    pub(crate) capability: Capability,
    pub(crate) dispatch: Box<ChannelDispatch<'host>>,
}

/// The placement binds owners for the capabilities it can actually serve.
pub struct ChannelRegistry<'host> {
    groups: Vec<ChannelCapability<'host>>,
}

impl<'host> ChannelRegistry<'host> {
    pub fn new(groups: impl IntoIterator<Item = ChannelCapability<'host>>) -> Self {
        let mut registered: Vec<ChannelCapability<'_>> = Vec::new();
        for group in groups {
            assert!(
                !registered
                    .iter()
                    .any(|bound| bound.capability == group.capability),
                "a runtime capability can only have one owner: {:?}",
                group.capability
            );
            registered.push(group);
        }
        Self { groups: registered }
    }

    pub(crate) fn capabilities(&self, connection: &Connection) -> Vec<Capability> {
        match connection.projection() {
            Projection::Interface => self.groups.iter().map(|group| group.capability).collect(),
            Projection::Agent => Vec::new(),
        }
    }

    pub(crate) fn admit_capability(
        &self,
        connection: &Connection,
        capability: Capability,
    ) -> Result<(), RuntimeError> {
        if connection.projection() != Projection::Interface {
            return Err(RuntimeError::ProjectionDenied);
        }
        if self
            .groups
            .iter()
            .any(|group| group.capability == capability)
        {
            Ok(())
        } else {
            Err(RuntimeError::CapabilityUnavailable)
        }
    }

    pub(crate) fn admit(
        &self,
        connection: &Connection,
        name: &str,
    ) -> Result<(Scope, Kind, &ChannelCapability<'host>), RuntimeError> {
        let operation = select_operation(connection, name, |capability| {
            self.groups
                .iter()
                .any(|group| group.capability == capability)
        })?;
        let group = self
            .groups
            .iter()
            .find(|group| group.capability == operation.capability())
            .ok_or(RuntimeError::CapabilityUnavailable)?;
        Ok((operation.scope(), operation.kind(), group))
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

// Keep wire names, signatures, classification and dispatch in the same table.
macro_rules! operations {
    (capability $capability:ident; $(
        trait $host:ident {
            $($variant:ident => $method:ident($($param:ident: $ty:ty),*)
              -> $result:ty, $error:ty; $scope:ident, $kind:ident;
              |$args:ident| $address:expr;
              $(@channel [$($field:literal => $context:ident),* $(,)?];)?)*
        }
    )+) => {
        $(#[allow(clippy::too_many_arguments)]
        pub trait $host {
            $(
                fn $method(&self, $($param: $ty),*)
                    -> impl std::future::Future<Output = Result<$result, $error>> + Send;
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
                host: &(impl $($host +)+ $crate::AddressResolver + Sync),
            ) -> Option<$crate::ChannelCapability<'_>> {
                if !Self::ALL.iter().all(|operation| match operation {
                    $($(Self::$variant => $crate::registry::channel_bound!($([$($field),*])?),)*)+
                }) {
                    return None;
                }
                Some($crate::ChannelCapability {
                    capability: $crate::Capability::$capability,
                    dispatch: Box::new(move |name, invocation| {
                        Self::lookup(name).expect("operation selected from this group")
                            .dispatch(host, invocation)
                    }),
                })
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

                                    let ($args, bound): (Parameters, Option<$crate::channel::ResolvedAddress>) = match invocation {
                                        $crate::registry::Invocation::Embedded(params) => (
                                            $crate::registry::decode_parameters(params)?,
                                            None,
                                        ),
                                        $crate::registry::Invocation::Channel { params, address } =>
                                            $crate::registry::decode_channel!(
                                                (params, address), Parameters, [$($param : $ty),*],
                                                $([$($field => $context),*])?
                                            ),
                                    };
                                    let on_channel = bound.is_some();
                                    let actual_address = $address;
                                    if let Some(bound) = bound {
                                        bound.check(&actual_address)?;
                                    }
                                    host.admit(actual_address).await?;
                                    let Parameters { $($param),* } = $args;
                                    let result = host.$method($($param),*).await?;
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

macro_rules! channel_bound {
    ([$($field:literal),*]) => {
        true
    };
    () => {
        false
    };
}

macro_rules! decode_channel {
    (($params:ident, $address:ident), $parameters:ident, [$($name:ident : $ty:ty),*], [$($field:literal => $context:ident),*]) => {{
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct StrictParameters { $($name: $ty),* }

        let mut params = $params;
        $(
            if params.contains_key($field) {
                return Err($crate::RuntimeError::AddressDenied);
            }
            params.insert($field.into(), $address.$context()?);
        )*
        let StrictParameters { $($name),* } =
            $crate::registry::decode_parameters(serde_json::Value::Object(params))?;
        ($parameters { $($name),* }, Some($address))
    }};
    (($params:ident, $address:ident), $parameters:ident, [$($name:ident : $ty:ty),*],) => {{
        let _ = ($params, $address);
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

        impl RegisteredOperation {
            fn capability(self) -> Capability {
                match self {
                    $(Self::$group(operation) => operation.capability(),)+
                }
            }

            fn scope(self) -> Scope {
                match self {
                    $(Self::$group(operation) => operation.scope(),)+
                }
            }

            fn kind(self) -> $crate::Kind {
                match self {
                    $(Self::$group(operation) => operation.kind(),)+
                }
            }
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

pub(crate) use {channel_bound, decode_channel, operations, register_operations, space_address};
