use tauri::{Manager, State, Window};

use super::active::ActiveProjectState;
use crate::AppError;
use svode_runtime::mcp::context::ActiveProjectContext;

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
        routes.clear_prepared_mcp_context(
            &state,
            window.label(),
            crate::app_windows::is_native_focused_window(window.app_handle(), window.label()),
        );
        crate::runtime::remote::local::schedule_active_context_publication(window.app_handle());
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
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
        let result = routes.set_prepared_mcp_context(
            &state,
            window.label(),
            crate::app_windows::is_native_focused_window(window.app_handle(), window.label()),
            &project_path,
            active_space_id,
            active_space_path,
        );
        crate::runtime::remote::local::schedule_active_context_publication(window.app_handle());
        result
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (
            state,
            window,
            project_path,
            active_space_id,
            active_space_path,
        );
        Err(AppError::RuntimeCapabilityUnavailable)
    }
}
