pub mod commands;
mod mutations;

pub(crate) use svode_core::actors::resolver::ActorInvalidationPayload;
pub use svode_core::actors::resolver::{
    ActorActivity, ActorCandidate, ActorCatalog, ActorCatalogState,
};

fn emit_invalidation(app: &tauri::AppHandle, payload: ActorInvalidationPayload) {
    use std::path::Path;
    use svode_runtime::signals::{ActorSignal, Signal};
    use tauri::Manager;

    let Some(signals) = app.try_state::<crate::runtime::RuntimeSignals>() else {
        return;
    };
    let repository = Path::new(&payload.repository_id);
    let projects = app
        .try_state::<crate::project_runtime::ProjectRuntimeState>()
        .map(|runtime| runtime.projects_sharing_repository(repository))
        .unwrap_or_default();
    for project_path in projects {
        signals.publish(&Signal::Actors(ActorSignal::CatalogInvalidated {
            project_path,
            evidence: payload.clone(),
        }));
    }
}

pub(crate) fn invalidate_repository(
    app: &tauri::AppHandle,
    repository: &std::path::Path,
) -> Result<(), crate::AppError> {
    use tauri::Manager;

    let payload = app
        .state::<ActorCatalogState>()
        .mark_repository_dirty(repository)?;
    emit_invalidation(app, payload);
    Ok(())
}

pub(crate) async fn invalidate_space(
    app: &tauri::AppHandle,
    space_path: &std::path::Path,
) -> Result<(), crate::AppError> {
    use tauri::Manager;

    let git_state = app.state::<crate::git::GitState>();
    let cli = crate::git::require_cli(&git_state)?;
    let repository = svode_core::actors::resolver::resolve_repository(&cli, space_path).await?;
    invalidate_repository(app, &repository)
}

pub(crate) fn emit_published(
    app: &tauri::AppHandle,
    repository: &std::path::Path,
    generation: u64,
) {
    use tauri::Manager;

    let payload = match app
        .state::<ActorCatalogState>()
        .published_invalidation(repository, generation)
    {
        Ok(payload) => payload,
        Err(error) => {
            tracing::warn!(
                repository = %repository.display(),
                "failed to prepare published actor invalidation: {error}"
            );
            return;
        }
    };
    emit_invalidation(app, payload);
}
