use crate::runtime::remote::RemoteRoutes;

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
    ) -> Result<svode_protocol::ActiveProjectContext, crate::AppError> {
        use std::path::Path;
        use svode_protocol::ActiveProjectContext;
        let windows = self.windows.lock().unwrap();
        let result = (|| {
            let route = windows
                .get(window)
                .filter(|route| {
                    matches!(&route.placement, super::super::ProjectPlacement::Local { control, .. } if std::sync::Arc::ptr_eq(&self.local_control, control))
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
