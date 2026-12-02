pub(crate) mod commands;

impl svode_runtime::agent_context::host::ContextHost for crate::runtime::LocalRuntime<'_> {
    fn context(&self) -> &svode_runtime::agent_context::state::AgentContextState {
        use tauri::Manager;
        self.app
            .state::<svode_runtime::agent_context::state::AgentContextState>()
            .inner()
    }
}
