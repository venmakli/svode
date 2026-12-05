//! Variables are owned by the selected execution host, including the
//! Global catalog and the location of the active secret store.

use serde_json::Value;
use svode_runtime::variables::Operation;
use svode_runtime::{Address, Capability, Kind, RuntimeError};

use super::LocalHostIntent;
use crate::runtime::remote::RemoteRoutes;

impl RemoteRoutes {
    /// The absence of a project address has two explicit client intents:
    /// the captured external copy session, or this device's installation.
    /// Never infer Global/secret-store authority from a window that may
    /// have been retargeted. Project and contextual calls use the normal
    /// exact project route instead.
    pub(crate) async fn try_prepared_host_variables(
        &self,
        window: &str,
        operation: &str,
        params: &Value,
        copy_session: Option<u64>,
        package: &tauri::PackageInfo,
    ) -> Result<Option<Value>, RuntimeError> {
        if !self.is_client_only() || !Operation::ALL.iter().any(|op| op.name() == operation) {
            return Ok(None);
        }
        let (host, kind) =
            svode_runtime::inspect_operation(operation, params, |address, route| {
                debug_assert_eq!(route.capability, Capability::Variables);
                (matches!(address, Address::Host), route.kind)
            })?;
        if !host {
            return Ok(None);
        }
        if let Some(session) = copy_session {
            let remote = self
                .window(window)
                .filter(|route| route.copy_session() == Some(session))
                .ok_or(RuntimeError::RuntimeRestarted)?;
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
        // A passive inspection may join a live, verified local owner.
        // Creating/editing/removing/recovering Variables requires the
        // lifecycle's retained Home connection, not short-lived admission.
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
