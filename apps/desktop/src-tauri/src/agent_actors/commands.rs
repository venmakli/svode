use crate::runtime::RuntimeSignals;
use std::path::Path;
use tauri::{AppHandle, Manager};

pub(crate) fn emit_catalog_invalidation(app: &AppHandle, project: &Path, owner: &Path) {
    let (Some(signals), Some(projects)) = (
        app.try_state::<RuntimeSignals>(),
        app.try_state::<crate::project_runtime::ProjectRuntimeState>(),
    ) else {
        return;
    };
    for signal in projects
        .runtime()
        .agent_actor_invalidation_signals(project, owner)
    {
        signals.publish(&signal);
    }
}
