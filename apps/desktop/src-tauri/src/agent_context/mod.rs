pub(crate) mod commands;

impl svode_runtime::agent_context::host::ContextHost for crate::runtime::LocalRuntime<'_> {
    fn context(&self) -> &svode_runtime::agent_context::state::AgentContextState {
        use tauri::Manager;
        self.app
            .state::<svode_runtime::agent_context::state::AgentContextState>()
            .inner()
    }
    fn publish_context_handles(
        &self,
        snapshot: &svode_core::agent_context::model::AgentContextSnapshot,
    ) {
        use tauri::Manager;
        self.app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .publish_skill_handles(self.webview_label, snapshot);
    }
    fn admits_context_handle_for_project(&self, project: &std::path::Path, item_id: &str) -> bool {
        use tauri::Manager;
        self.app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .admits_skill_handle(self.webview_label, project, item_id)
    }
}
