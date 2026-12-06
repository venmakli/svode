use crate::project_runtime::ProjectRuntimeState;
use crate::runtime::LocalRuntime;
use svode_runtime::index::IndexHost;
use tauri::Manager;

impl IndexHost for LocalRuntime<'_> {
    type Claim = ();

    async fn index_claim(&self, _: &std::path::Path) -> Result<(), crate::AppError> {
        Ok(())
    }

    fn index_project_runtime(&self) -> &svode_runtime::project_runtime::ProjectRuntime {
        self.app.state::<ProjectRuntimeState>().inner().runtime()
    }
}
