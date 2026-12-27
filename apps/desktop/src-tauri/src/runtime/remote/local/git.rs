//! Host-level Git operations have no project address. The caller's
//! qualified copy session, not the selected window, selects their owner.

use serde_json::Value;
use svode_core::runtime::identity::ParticipantProfile;
use svode_protocol::{Capability, RuntimeError, routing::Kind};
use svode_runtime::{Address, git::GitIdentity};

use super::LocalHostIntent;
use crate::runtime::remote::RemoteRoutes;

impl RemoteRoutes {
    pub(crate) async fn try_prepared_host_git(
        &self,
        window: &str,
        operation: &str,
        params: &Value,
        copy_session: Option<u64>,
        package: &tauri::PackageInfo,
    ) -> Result<Option<Value>, RuntimeError> {
        if !matches!(
            operation,
            "get_git_identity" | "set_git_identity" | "git_check_availability" | "git_agent_rules"
        ) {
            return Ok(None);
        }
        let kind = svode_runtime::route_operation(operation, params, |address, route| {
            debug_assert_eq!(route.capability, Capability::Git);
            debug_assert!(matches!(address, Address::Host));
            route.kind
        })?;
        if let Some(session) = copy_session {
            let remote = self
                .window(window)
                .filter(|route| route.copy_session() == Some(session))
                .ok_or(RuntimeError::RuntimeRestarted)?;
            // Git config belongs only to the OS-local caller. The paired
            // participant profile is a different, authenticated workflow.
            if matches!(operation, "get_git_identity" | "set_git_identity") {
                return Err(RuntimeError::CapabilityUnavailable);
            }
            let result = remote.call(operation, params.clone(), None).await;
            let result = remote.describe_action_error(result, package).await;
            if !self.current(window, &remote) {
                return Err(RuntimeError::RuntimeRestarted);
            }
            return result.map(Some);
        }
        let result = self.call_local_git(operation, params, kind).await;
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
            .call_local_git("get_git_identity", &serde_json::json!({}), Kind::Read)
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

    async fn call_local_git(
        &self,
        operation: &str,
        params: &Value,
        kind: Kind,
    ) -> Result<Value, RuntimeError> {
        self.await_local_home_startup().await;
        if let Some(host) = self.retained_local_home().await {
            return host.call(operation, params.clone()).await;
        }
        if let Some(error) = self.local_start_failure.lock().unwrap().clone() {
            return Err(error);
        }
        // Reads may join an already verified owner. A global config write
        // needs the retained Home channel. No call starts a new installation.
        if kind != Kind::Read {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        self.local_host(LocalHostIntent::JoinOnly)
            .await?
            .call(operation, params.clone())
            .await
    }
}
