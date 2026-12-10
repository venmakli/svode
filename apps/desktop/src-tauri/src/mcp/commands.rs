use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, State, Window};

use super::active::ActiveProjectState;
use crate::AppError;
use crate::runtime::{LocalRuntime, RuntimeSignals};
use svode_runtime::mcp::context::{ActiveProjectContext, build_context};
use svode_runtime::mcp::host::{McpConfigState, McpHost};
use svode_runtime::signals::Signal;

#[tauri::command]
pub fn mcp_get_active_context(
    state: State<'_, ActiveProjectState>,
) -> Option<ActiveProjectContext> {
    state.get()
}

#[tauri::command]
pub fn mcp_clear_active_context(state: State<'_, ActiveProjectState>, window: Window) {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let routes = window.state::<crate::runtime::remote::RemoteRoutes>();
        if routes.is_client_only() {
            routes.clear_prepared_mcp_context(
                &state,
                window.label(),
                crate::app_windows::is_native_focused_window(window.app_handle(), window.label()),
            );
            crate::runtime::remote::local::schedule_active_context_publication(window.app_handle());
            return;
        }
    }
    state.clear_window(window.label());
}

#[tauri::command]
pub fn mcp_set_active_context(
    state: State<'_, ActiveProjectState>,
    window: Window,
    project_path: String,
    active_space_id: Option<String>,
    active_space_path: Option<String>,
) -> Result<ActiveProjectContext, AppError> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let routes = window.state::<crate::runtime::remote::RemoteRoutes>();
        if routes.is_client_only() {
            let result = routes.set_prepared_mcp_context(
                &state,
                window.label(),
                crate::app_windows::is_native_focused_window(window.app_handle(), window.label()),
                &project_path,
                active_space_id,
                active_space_path,
            );
            crate::runtime::remote::local::schedule_active_context_publication(window.app_handle());
            return result;
        }
    }
    if let Err(error) = crate::project_runtime::require_embedded_project(
        window.app_handle(),
        Path::new(&project_path),
    ) {
        state.clear_window(window.label());
        return Err(error);
    }
    let context = build_context(project_path, active_space_id, active_space_path)?;
    state.set_for_window(window.label(), context.clone());
    Ok(context)
}

impl McpHost for LocalRuntime<'_> {
    fn mcp_config(&self) -> &McpConfigState {
        self.app.state::<McpConfigState>().inner()
    }
    fn mcp_project(&self, selected: Option<&str>) -> Result<Option<PathBuf>, AppError> {
        Ok(selected.map(PathBuf::from).or_else(|| {
            self.app
                .state::<ActiveProjectState>()
                .get()
                .map(|context| PathBuf::from(context.project_path))
        }))
    }
    async fn mcp_desktop_bridge_probe(&self) -> Option<svode_connect::BridgeProbe> {
        Some(svode_mcp::bridge::probe().await)
    }
    fn emit_mcp_changed(&self) {
        self.app
            .state::<RuntimeSignals>()
            .publish(&Signal::mcp_status_changed());
    }
}

pub async fn reconcile_clients(app: &AppHandle, updated_from: Option<String>) {
    let state = app.state::<McpConfigState>();
    let project = app
        .state::<ActiveProjectState>()
        .get()
        .map(|context| PathBuf::from(context.project_path));
    svode_runtime::mcp::host::reconcile_clients(&state, project.as_deref(), updated_from, || {
        app.state::<RuntimeSignals>()
            .publish(&Signal::mcp_status_changed());
    })
    .await;
}
