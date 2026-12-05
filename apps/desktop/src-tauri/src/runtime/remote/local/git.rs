//! Host-level Git operations have no project address. The caller's
//! qualified copy session, not the selected window, selects their owner.

use serde_json::Value;
use svode_runtime::{Address, Capability, Kind, RuntimeError};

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
        if !self.is_client_only()
            || !matches!(
                operation,
                "get_git_identity"
                    | "set_git_identity"
                    | "git_check_availability"
                    | "git_agent_rules"
            )
        {
            return Ok(None);
        }
        let kind = svode_runtime::inspect_operation(operation, params, |address, route| {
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
        if let Some(host) = self.retained_local_home().await {
            return host.call(operation, params.clone()).await.map(Some);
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
            .map(Some)
    }
}
