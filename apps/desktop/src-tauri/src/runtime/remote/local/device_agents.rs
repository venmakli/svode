//! Device-level settings use the explicitly selected installation. Never
//! derive host authority from an unqualified window or local path.

use serde_json::{Value, json};
use svode_runtime::{Address, Capability, Kind, RuntimeError};

use super::LocalHostIntent;
use crate::runtime::remote::RemoteRoutes;

impl RemoteRoutes {
    pub(crate) async fn try_prepared_host_device_agents(
        &self,
        window: &str,
        operation: &str,
        params: &Value,
        copy_session: Option<u64>,
        package: &tauri::PackageInfo,
    ) -> Result<Option<Value>, RuntimeError> {
        if !self.is_client_only()
            || !(svode_runtime::device_agents::Operation::ALL
                .iter()
                .any(|op| op.name() == operation)
                || svode_runtime::mcp::Operation::ALL
                    .iter()
                    .any(|op| op.name() == operation)
                || matches!(
                    operation,
                    "agent_runtime_check" | "agent_runtime_last_declarations"
                ))
        {
            return Ok(None);
        }
        let (host, kind, capability) =
            svode_runtime::inspect_operation(operation, params, |address, route| {
                (
                    matches!(address, Address::Host),
                    route.kind,
                    route.capability,
                )
            })?;
        if !host {
            return Ok(None);
        }
        if let Some(session) = copy_session {
            let remote = self
                .window(window)
                .filter(|route| route.copy_session() == Some(session))
                .ok_or(RuntimeError::RuntimeRestarted)?;
            // Preserve the existing MCP project context for a selected
            // external copy. A device-host request must never substitute Home.
            let mut params = params.clone();
            if capability == Capability::Mcp {
                params["projectPath"] = json!(remote.root_key());
            }
            let result = remote.call(operation, params, None).await;
            let result = remote.describe_action_error(result, package).await;
            if !self.current(window, &remote) {
                return Err(RuntimeError::RuntimeRestarted);
            }
            return result.map(Some);
        }
        if let Some(host) = self.retained_local_home().await {
            return host.call(operation, params.clone()).await.map(Some);
        }
        // Status may reconcile the host's previously connected clients.
        // It is accepted Change work, but a passive status inspection may
        // join an already running installation (never launch a fresh one).
        if kind != Kind::Read && operation != "mcp_get_status" {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        self.local_host(LocalHostIntent::JoinOnly)
            .await?
            .call(operation, params.clone())
            .await
            .map(Some)
    }
}

impl RemoteRoutes {
    /// The active context is a window-selected presentation hint, not MCP
    /// authorization. In the prepared placement use the exact source already
    /// issued by the host, never read an equivalent client filesystem tree.
    pub(crate) fn set_prepared_mcp_context(
        &self,
        state: &crate::mcp::active::ActiveProjectState,
        window: &str,
        native_focused: bool,
        project: &str,
        space_id: Option<String>,
        space_path: Option<String>,
    ) -> Result<svode_runtime::mcp::context::ActiveProjectContext, crate::AppError> {
        use std::path::Path;
        use svode_runtime::mcp::context::ActiveProjectContext;
        let windows = self.windows.lock().unwrap();
        let result = (|| {
            let route = windows
                .get(window)
                .filter(|route| {
                    matches!(&route.placement, super::super::ProjectPlacement::Local { control, compatibility_owner: None, .. } if self.local_control.as_ref().is_some_and(|owner| std::sync::Arc::ptr_eq(owner, control)))
                        && route.live().is_ok()
                        && route.is_root(Path::new(project))
                })
                .ok_or(crate::AppError::RuntimeCapabilityUnavailable)?;
            let target = match &space_id {
                None => route.root_key(),
                Some(id) => route
                    .spaces
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .ok_or(crate::AppError::RuntimeCapabilityUnavailable)?,
            };
            if let Some(path) = space_path.filter(|path| !path.trim().is_empty()) {
                if route.relative(Path::new(&path)).ok() != route.relative(Path::new(&target)).ok()
                {
                    return Err(crate::AppError::RuntimeCapabilityUnavailable);
                }
            }
            let context = ActiveProjectContext {
                project_path: route.root_key(),
                active_space_id: space_id,
                active_space_path: target,
            };
            state.set_prepared_window(window, context.clone(), route.address.clone(), route);
            Ok(context)
        })();
        if result.is_err() {
            state.invalidate_window(window, native_focused);
        }
        result
    }

    pub(crate) fn clear_prepared_mcp_context(
        &self,
        state: &crate::mcp::active::ActiveProjectState,
        window: &str,
        native_focused: bool,
    ) {
        let windows = self.windows.lock().unwrap();
        if windows
            .get(window)
            .is_some_and(|route| route.is_prepared_local() && route.live().is_ok())
        {
            state.clear_window(window);
        } else {
            state.invalidate_window(window, native_focused);
        }
    }
}
