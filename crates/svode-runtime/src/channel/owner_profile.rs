use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use svode_core::runtime::identity::{CallerIdentity, IdentityError};
use svode_protocol::ParticipantProfile;

use crate::identity::RuntimeHost;
use crate::registry::{ChannelReply, Invocation, decode_parameters};
use crate::{Capability, ChannelCapability, ChannelRegistry, Kind, RuntimeError, Scope};

use super::{CONFIRM_OWNER_PROFILE, READ_OWNER_PROFILE, ResolvedAddress, UPDATE_OWNER_PROFILE};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmProfile {
    profile: ParticipantProfile,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateProfile {
    expected_revision: uuid::Uuid,
    profile: ParticipantProfile,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadProfile {}

impl ChannelRegistry {
    /// Bind only for a connection whose owner device was registered at handshake.
    pub fn with_owner_profile(mut self, runtime: Arc<RuntimeHost>, caller: CallerIdentity) -> Self {
        self.push(ChannelCapability {
            capability: Capability::OwnerIdentity,
            select: crate::registry::OperationMembership::Interface(|name| match name {
                CONFIRM_OWNER_PROFILE | UPDATE_OWNER_PROFILE => Some((Scope::Host, Kind::Change)),
                READ_OWNER_PROFILE => Some((Scope::Host, Kind::Read)),
                _ => None,
            }),
            dispatch: Box::new(move |name, invocation| {
                let name = name.to_owned();
                let runtime = runtime.clone();
                Box::pin(async move {
                    let Invocation::Channel {
                        params,
                        address: ResolvedAddress::Host,
                        ..
                    } = invocation
                    else {
                        return Err(RuntimeError::AddressDenied);
                    };
                    let encoded = tokio::task::spawn_blocking(move || {
                        let identity = runtime.identity();
                        let config = runtime.config_dir();
                        let params = Value::Object(params);
                        let result = match name.as_str() {
                            CONFIRM_OWNER_PROFILE => {
                                let ConfirmProfile { profile } = decode_parameters(params)?;
                                serde_json::to_string(
                                    &identity
                                        .confirm_owner_profile(
                                            config,
                                            caller,
                                            super::identity::native_profile(profile),
                                        )
                                        .map_err(profile_error)
                                        .map(super::identity::profile)?,
                                )
                            }
                            READ_OWNER_PROFILE => {
                                let ReadProfile {} = decode_parameters(params)?;
                                serde_json::to_string(
                                    &identity
                                        .read_owner_profile(config, caller)
                                        .map_err(profile_error)
                                        .map(super::identity::snapshot)?,
                                )
                            }
                            UPDATE_OWNER_PROFILE => {
                                let UpdateProfile {
                                    expected_revision,
                                    profile,
                                } = decode_parameters(params)?;
                                serde_json::to_string(
                                    &identity
                                        .update_owner_profile(
                                            config,
                                            caller,
                                            expected_revision,
                                            super::identity::native_profile(profile),
                                        )
                                        .map_err(profile_error)
                                        .map(super::identity::mutation)?,
                                )
                            }
                            _ => unreachable!("only selected operations are dispatched"),
                        };
                        result.map_err(|error| RuntimeError::ResponseEncoding {
                            message: error.to_string(),
                        })
                    })
                    .await
                    .map_err(|_| RuntimeError::RuntimeUnavailable)??;
                    Ok(ChannelReply {
                        encoded,
                        stop: None,
                    })
                })
            }),
            routine_outcome: None,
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

pub(crate) fn profile_error(error: IdentityError) -> RuntimeError {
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
