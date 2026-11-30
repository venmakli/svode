use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use svode_core::runtime::identity::{CallerIdentity, IdentityError, ParticipantProfile};

use crate::identity::RuntimeHost;
use crate::registry::{ChannelReply, Invocation, decode_parameters, encode_result};
use crate::{Capability, ChannelCapability, ChannelRegistry, Kind, RuntimeError, Scope};

use super::{CONFIRM_OWNER_PROFILE, ResolvedAddress};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmProfile {
    profile: ParticipantProfile,
}

impl ChannelRegistry {
    /// Bind only for a connection whose owner device was registered at handshake.
    pub fn with_owner_profile(mut self, runtime: Arc<RuntimeHost>, caller: CallerIdentity) -> Self {
        self.push(ChannelCapability {
            capability: Capability::OwnerIdentity,
            select: |name| (name == CONFIRM_OWNER_PROFILE).then_some((Scope::Host, Kind::Change)),
            dispatch: Box::new(move |_, invocation| {
                let runtime = runtime.clone();
                Box::pin(async move {
                    let Invocation::Channel {
                        params,
                        address: ResolvedAddress::Host,
                    } = invocation
                    else {
                        return Err(RuntimeError::AddressDenied);
                    };
                    let ConfirmProfile { profile } = decode_parameters(Value::Object(params))?;
                    let confirmed = tokio::task::spawn_blocking(move || {
                        runtime.identity().confirm_owner_profile(
                            runtime.config_dir(),
                            caller,
                            profile,
                        )
                    })
                    .await
                    .map_err(|_| RuntimeError::RuntimeUnavailable)?
                    .map_err(profile_error)?;
                    Ok(ChannelReply {
                        encoded: encode_result(confirmed, true).await?,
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
        });
        self
    }
}

fn profile_error(error: IdentityError) -> RuntimeError {
    match error {
        IdentityError::InvalidProfile => RuntimeError::InvalidParameters {
            message: error.to_string(),
        },
        IdentityError::UnregisteredDevice => RuntimeError::AddressDenied,
        IdentityError::ProfileAlreadyConfirmed => RuntimeError::operation(
            "owner_profile_already_confirmed",
            serde_json::json!({"message": error.to_string()}),
        ),
        _ => RuntimeError::RuntimeUnavailable,
    }
}
