//! Transport-independent user interface operations for the Svode runtime.

pub mod error;
pub mod pages;
pub mod signals;

use std::future::Future;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Projection {
    Interface,
    Agent,
}

/// Created by the accepting host from the caller it authenticated.
pub struct Connection {
    projection: Projection,
}

impl Connection {
    pub fn embedded_owner() -> Self {
        Self {
            projection: Projection::Interface,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    Pages,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Space,
    Project,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Read,
    Change,
    Create,
    Subscription,
}

/// Embedded addresses are the local handles already issued to the Desktop
/// platform layer. The host resolves them against its served projects.
pub enum Address<'a> {
    Space {
        space: &'a str,
        project: Option<&'a str>,
    },
    Project(&'a str),
    ReleaseSpace,
    DocumentPair {
        source: &'a str,
        target: &'a str,
    },
}

pub trait AddressResolver {
    fn admit(
        &self,
        address: Address<'_>,
    ) -> impl Future<Output = Result<(), error::AppError>> + Send;
}

#[derive(Debug, Serialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum RuntimeError {
    Operation { code: &'static str, evidence: Value },
    InvalidParameters { message: String },
    ProjectionDenied,
    CapabilityUnavailable,
    ResponseEncoding { message: String },
}

impl RuntimeError {
    pub(crate) fn operation(code: &'static str, evidence: impl Serialize) -> Self {
        match serde_json::to_value(evidence) {
            Ok(evidence) => Self::Operation { code, evidence },
            Err(error) => Self::ResponseEncoding {
                message: error.to_string(),
            },
        }
    }
}

impl From<error::AppError> for RuntimeError {
    fn from(error: error::AppError) -> Self {
        Self::operation(error.kind(), error)
    }
}

/// Values from the transport enter through the same registry on every host.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Call { operation: String, params: Value },
    ConnectSignals,
}

pub async fn dispatch(
    connection: &Connection,
    host: &(
         impl pages::PageOperations
         + pages::StructureOperations
         + pages::LinkOperations
         + pages::WatchOperations
         + AddressResolver
         + Sync
     ),
    capabilities: &[Capability],
    operation: &str,
    params: Value,
) -> Result<String, RuntimeError> {
    if connection.projection != Projection::Interface {
        return Err(RuntimeError::ProjectionDenied);
    }
    let operation =
        pages::Operation::lookup(operation).ok_or(RuntimeError::CapabilityUnavailable)?;
    if !capabilities.contains(&operation.capability()) {
        return Err(RuntimeError::CapabilityUnavailable);
    }
    operation.dispatch(host, params).await
}
