//! Desktop settings adapter for the shared App process owner.

use crate::AppError;
use crate::space::app_variables::publish_variables_changed;
use crate::space::settings::AppSettingsState;
use std::path::Path;
use svode_core::apps::manifest::AppProcessRuntime;
use svode_runtime::variables::catalog::AppEnvironment;
use tauri::{AppHandle, Manager};

/// Environment of a process App from Variables, recording its usage.
pub(crate) async fn resolve_runtime_environment(
    app: &AppHandle,
    project_path: &Path,
    space_id: Option<&str>,
    owner_path: &Path,
    runtime: &AppProcessRuntime,
) -> Result<AppEnvironment, AppError> {
    let config_dir = app
        .path()
        .app_config_dir()
        .map_err(|error| AppError::General(error.to_string()))?;
    let settings = app.state::<AppSettingsState>();
    let resolved = svode_runtime::apps::launch::resolve_runtime_environment(
        settings.variables(),
        config_dir,
        project_path,
        space_id,
        owner_path,
        runtime,
    )
    .await?;
    if resolved.usage_changed {
        publish_variables_changed(app);
    }
    Ok(resolved.environment)
}
