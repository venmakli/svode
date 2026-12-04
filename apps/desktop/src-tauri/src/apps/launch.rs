//! Desktop settings adapter for the shared App process owner.

use crate::AppError;
use crate::space::app_variables::publish_variables_changed;
use crate::space::settings::AppSettingsState;
use std::path::Path;
use svode_core::apps::manifest::AppProcessRuntime;
use svode_core::system_path;
use svode_runtime::variables::VariableScope;
use svode_runtime::variables::catalog::{
    AppEnvironment, AppVariableOwnerContext, resolve_environment,
};
use tauri::{AppHandle, Manager};

/// Environment of a process App from Variables, recording its usage.
pub(crate) async fn resolve_runtime_environment(
    app: &AppHandle,
    project_path: &Path,
    space_id: Option<&str>,
    owner_path: &Path,
    runtime: &AppProcessRuntime,
) -> Result<AppEnvironment, AppError> {
    let owner_directory = system_path::user_facing_path(owner_path);
    let context = AppVariableOwnerContext {
        scope: VariableScope {
            project_path: project_path.to_string_lossy().into(),
            space_id: space_id.map(str::to_string),
        },
        owner_key: owner_directory.clone(),
        owner_directory,
        references: runtime.settings_references(),
    };
    let declaration = runtime.environment_declaration.clone();
    let config_dir = app
        .path()
        .app_config_dir()
        .map_err(|error| AppError::General(error.to_string()))?;
    let resolved = app
        .state::<AppSettingsState>()
        .variables()
        .run_locked(move || {
            Ok(resolve_environment(
                &config_dir,
                &context,
                &declaration,
                &svode_core::variables::DeviceSecretStore::new(&config_dir),
            ))
        })
        .await?;
    if resolved.usage_changed {
        publish_variables_changed(app);
    }
    Ok(resolved.environment)
}
