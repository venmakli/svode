//! The local installation owns device settings, including OS Git identity.
//! A captured external session addresses that machine's settings instead.

use serde_json::Value;
use svode_client::host;
use svode_core::runtime::identity::ParticipantProfile;
use svode_protocol::{
    Capability, RuntimeError,
    routing::{OperationRouting, operations},
};
use svode_runtime::{Address, git::GitIdentity};

use super::LocalHostIntent;
use crate::runtime::remote::RemoteRoutes;

impl RemoteRoutes {
    pub(crate) async fn try_host_settings(
        &self,
        window: &str,
        operation: &str,
        params: &Value,
        copy_session: Option<u64>,
        package: &tauri::PackageInfo,
    ) -> Result<Option<Value>, RuntimeError> {
        if !host::setting(operation) {
            return Ok(None);
        }
        let Some(route) = svode_runtime::route_operation(operation, params, |address, route| {
            matches!(address, Address::Host).then_some(route)
        })?
        else {
            return Ok(None);
        };
        if let Some(remote) = self.host_target(window, copy_session)? {
            let params = host::external_params(route, params.clone(), || remote.root_key())?;
            let result = remote.call(operation, params, None).await;
            let result = remote.describe_action_error(result, package).await;
            if !self.current(window, &remote) {
                return Err(RuntimeError::RuntimeRestarted);
            }
            return result.map(Some);
        }
        let result = self.call_installation(route, params).await;
        if operation == "git_check_availability" {
            // A failed host join is not a GitAvailability report. Preserve
            // the same typed connection failure as the existing Home Retry.
            return result.map(Some).map_err(super::windows::home_failure);
        }
        result.map(Some)
    }

    /// The optional proposal for a remote participant is a read of our own
    /// Git config; it neither writes a remote profile nor acquires a project.
    pub(crate) async fn local_git_profile_proposal(
        &self,
    ) -> Result<Option<ParticipantProfile>, RuntimeError> {
        let value = self
            .call_installation(operations::get_git_identity, &serde_json::json!({}))
            .await?;
        let global = value
            .get("global")
            .ok_or_else(|| RuntimeError::ResponseEncoding {
                message: "Missing global Git identity".into(),
            })?;
        let identity: Option<GitIdentity> =
            serde_json::from_value(global.clone()).map_err(|error| {
                RuntimeError::ResponseEncoding {
                    message: error.to_string(),
                }
            })?;
        Ok(identity.map(|identity| ParticipantProfile {
            name: identity.name,
            email: identity.email,
        }))
    }

    async fn call_installation(
        &self,
        route: OperationRouting,
        params: &Value,
    ) -> Result<Value, RuntimeError> {
        if route.capability == Capability::Git {
            self.await_local_home_startup().await;
        }
        if let Some(host) = self.retained_local_home().await {
            return host.call(route.name, params.clone()).await;
        }
        if route.capability == Capability::Git
            && let Some(error) = self.local_start_failure.lock().unwrap().clone()
        {
            return Err(error);
        }
        host::permit_join(route)?;
        self.local_host(LocalHostIntent::JoinOnly)
            .await?
            .call(route.name, params.clone())
            .await
    }
}
