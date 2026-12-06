pub mod commands;

pub use svode_core::actors::resolver::ActorCatalogState;
pub(crate) use svode_core::actors::resolver::ActorInvalidationPayload;

fn emit_invalidation(
    app: &tauri::AppHandle,
    repository: &std::path::Path,
    payload: ActorInvalidationPayload,
) {
    use tauri::Manager;

    let (Some(signals), Some(projects)) = (
        app.try_state::<crate::runtime::RuntimeSignals>(),
        app.try_state::<crate::project_runtime::ProjectRuntimeState>(),
    ) else {
        return;
    };
    for signal in projects
        .runtime()
        .actor_invalidation_signals(repository, payload)
    {
        signals.publish(&signal);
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
    emit_invalidation(app, repository, payload);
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
    emit_invalidation(app, repository, payload);
}
