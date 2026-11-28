use std::{future::Future, pin::Pin};

use crate::RuntimeError;

pub(crate) type OperationFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, RuntimeError>> + Send + 'a>>;

// Keep wire names, signatures, classification and dispatch in the same table.
macro_rules! operations {
    (capability $capability:ident; $(
        trait $host:ident {
            $($variant:ident => $method:ident($($param:ident: $ty:ty),*)
              -> $result:ty, $error:ty; $scope:ident, $kind:ident;
              |$args:ident| $address:expr;)*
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

            pub(crate) fn dispatch(
                self,
                host: &(impl $($host +)+ $crate::AddressResolver + Sync),
                params: serde_json::Value,
            ) -> $crate::registry::OperationFuture<'_> {
                match self {
                    $($(
                        Self::$variant => {
                            // Keep each host future and its construction out of the shared dispatcher frame.
                            #[inline(never)]
                            fn call(
                                host: &(impl $host + $crate::AddressResolver + Sync),
                                params: serde_json::Value,
                            ) -> $crate::registry::OperationFuture<'_> {
                                Box::pin(async move {
                                    #[derive(serde::Deserialize)]
                                    #[serde(rename_all = "camelCase")]
                                    struct Parameters { $($param: $ty),* }

                                    let $args: Parameters = serde_json::from_value(params)
                                        .map_err(|error| $crate::RuntimeError::InvalidParameters {
                                            message: error.to_string(),
                                        })?;
                                    host.admit($address).await?;
                                    let Parameters { $($param),* } = $args;
                                    let result = host.$method($($param),*).await?;
                                    serde_json::to_string(&result).map_err(|error| {
                                        $crate::RuntimeError::ResponseEncoding { message: error.to_string() }
                                    })
                                })
                            }

                            call(host, params)
                        }
                    )*)+
                }
            }
        }
    };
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

// Build the dispatcher from each registered group and its host traits.
macro_rules! register_operations {
    ($($group:ident: [$($host:ident),+]),+ $(,)?) => {
        pub async fn dispatch(
            connection: &Connection,
            host: &(impl $($($group::$host +)+)+ AddressResolver + Sync),
            capabilities: &[Capability],
            operation: &str,
            params: Value,
        ) -> Result<String, RuntimeError> {
            if connection.projection != Projection::Interface {
                return Err(RuntimeError::ProjectionDenied);
            }
            $(
                if let Some(operation) = $group::Operation::lookup(operation) {
                    if !capabilities.contains(&operation.capability()) {
                        return Err(RuntimeError::CapabilityUnavailable);
                    }
                    return operation.dispatch(host, params).await;
                }
            )+
            Err(RuntimeError::CapabilityUnavailable)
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

pub(crate) use {operations, register_operations, space_address};
