pub(crate) mod commands;

impl svode_runtime::agent_context::host::ContextHost for crate::runtime::LocalRuntime<'_> {
    fn context(&self) -> &svode_runtime::agent_context::state::AgentContextState {
        use tauri::Manager;
        self.app
            .state::<svode_runtime::agent_context::state::AgentContextState>()
            .inner()
    }
    fn context_handle_epoch(&self, project: &str) -> Option<u64> {
        use tauri::Manager;
        let epoch = self
            .app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .epoch(self.webview_label);
        if epoch != self.source_epoch {
            return None;
        }
        let project = std::fs::canonicalize(project).ok()?;
        self.app
            .state::<crate::app_windows::AppWindowState>()
            .admits_content_project(self.host, self.window_label, &project)
            .then_some(epoch)
    }
    fn publish_context_handles(
        &self,
        snapshot: &svode_core::agent_context::model::AgentContextSnapshot,
        epoch: u64,
    ) {
        use tauri::Manager;
        let Ok(project) = std::fs::canonicalize(&snapshot.content.project_root) else {
            return;
        };
        if self
            .app
            .state::<crate::app_windows::AppWindowState>()
            .admits_content_project(self.host, self.window_label, &project)
        {
            self.app
                .state::<svode_runtime::content_source::ContentSourceState>()
                .publish_skill_handles(self.webview_label, self.context(), snapshot, epoch);
        }
    }
    fn context_source_admission(
        &self,
        project: &std::path::Path,
        target: &std::path::Path,
        item_id: &str,
    ) -> Option<svode_runtime::agent_context::state::SkillReadAdmission> {
        use tauri::Manager;
        self.app
            .state::<svode_runtime::content_source::ContentSourceState>()
            .skill_handle(self.webview_label, project, target, item_id)
    }
}
