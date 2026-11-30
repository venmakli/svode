//! Explicit opening of an existing folder by the local installation owner.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use crate::channel::ResolvedAddress;
use crate::identity::ProjectAddress;
use crate::registry::{ChannelReply, Invocation, decode_parameters, encode_result};
use crate::{Capability, ChannelCapability, Kind, RuntimeError, Scope};

pub const OPEN_OPERATION: &str = "local_project_open";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenParameters {
    path: PathBuf,
}

/// Only the standalone local placement binds this operation. Its socket
/// authenticates the operating-system account before requesting a registry.
pub fn bind<F, T>(owner: F) -> ChannelCapability
where
    F: Fn(PathBuf) -> T + Send + Sync + 'static,
    T: Future<Output = Result<ProjectAddress, RuntimeError>> + Send + 'static,
{
    let owner = Arc::new(owner);
    ChannelCapability {
        capability: Capability::LocalProjectOpen,
        select: |name| (name == OPEN_OPERATION).then_some((Scope::Host, Kind::Create)),
        dispatch: Box::new(move |_, invocation| {
            let owner = owner.clone();
            Box::pin(async move {
                let Invocation::Channel {
                    params,
                    address: ResolvedAddress::Host,
                } = invocation
                else {
                    return Err(RuntimeError::AddressDenied);
                };
                let params: OpenParameters = decode_parameters(Value::Object(params))?;
                if !params.path.is_absolute() {
                    return Err(RuntimeError::AddressDenied);
                }
                let encoded = encode_result(owner(params.path).await?, true).await?;
                Ok(ChannelReply {
                    encoded,
                    stop: None,
                })
            })
        }),
        authorize_outcome: Box::new(|address| {
            Box::pin(async move {
                if matches!(address, ResolvedAddress::Host) {
                    Ok(())
                } else {
                    Err(RuntimeError::AddressDenied)
                }
            })
        }),
    }
}
