//! Embedded placement of the shared Variables owner.
use crate::{
    AppError,
    runtime::{LocalRuntime, RuntimeSignals},
    space::settings::AppSettingsState,
};
use std::path::{Path, PathBuf};
use svode_core::git::state::GitRuntime;
use svode_runtime::signals::{Signal, VariablesChange};
use svode_runtime::variables::{VariableState, host::VariableHost};
use tauri::Manager;

impl VariableHost for LocalRuntime<'_> {
    fn variables_state(&self) -> &VariableState {
        self.app.state::<AppSettingsState>().inner().variables()
    }
    fn variables_config_dir(&self) -> Result<PathBuf, AppError> {
        self.app
            .path()
            .app_config_dir()
            .map_err(|e| AppError::General(e.to_string()))
    }
    fn variables_git(&self) -> &GitRuntime {
        self.app.state::<crate::git::GitState>().inner().runtime()
    }
    async fn repair_variable_owner(&self, project: &Path, owner: &Path) {
        crate::git::delivery::repair_scope_best_effort(self.app, project, owner).await;
    }
    fn variable_owner_committed(&self, owner: &Path, repository: &Path) {
        crate::git::delivery::publish_commit(self.app, owner, repository);
    }
    fn publish_variable_signal(&self, change: VariablesChange) {
        self.app
            .state::<RuntimeSignals>()
            .publish(&Signal::variables(change));
    }
}

pub(crate) fn publish_variables_changed(app: &tauri::AppHandle) {
    app.state::<RuntimeSignals>()
        .publish(&Signal::variables(VariablesChange::Unspecified(())));
}
