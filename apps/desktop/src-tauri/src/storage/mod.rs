pub mod assets;
pub mod commands;
pub mod lfs;

impl svode_runtime::storage::host::StorageHost for crate::runtime::LocalRuntime<'_> {
    fn storage_project_runtime(&self) -> &svode_runtime::project_runtime::ProjectRuntime {
        self.app
            .state::<crate::project_runtime::ProjectRuntimeState>()
            .inner()
            .runtime()
    }
    fn storage_git_service(&self) -> std::sync::Arc<svode_runtime::git::service::GitService> {
        crate::git::delivery::service(self.app).inner().clone()
    }
    fn publish_storage_signal(&self, signal: &svode_runtime::signals::Signal) {
        self.app
            .state::<crate::runtime::RuntimeSignals>()
            .publish(signal);
    }
}

use tauri::Manager;
