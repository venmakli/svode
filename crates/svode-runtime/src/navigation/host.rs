//! Common participant navigation owner, used by the embedded and personal
//! standalone placements. Both serve exactly the installation's owner.
//! The local file belongs to that participant; the two placements cannot
//! serve the same project concurrently.
use std::path::{Path, PathBuf};

use crate::error::AppError;
use crate::navigation::{
    NavigationItem, NavigationKey, NavigationOperations, NavigationState, ResolvedItem, state,
};

pub trait NavigationHost: Sync {
    fn navigation_changed(&self, project: &Path);
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| AppError::General(error.to_string()))?
}

async fn mutate(
    host: &impl NavigationHost,
    project_path: String,
    work: impl FnOnce(&Path) -> Result<(NavigationState, bool), AppError> + Send + 'static,
) -> Result<NavigationState, AppError> {
    let project = PathBuf::from(project_path);
    let target = project.clone();
    let (state, changed) = blocking(move || work(&target)).await?;
    if changed {
        host.navigation_changed(&project);
    }
    Ok(state)
}

impl<H: NavigationHost + Sync> NavigationOperations for H {
    async fn navigation_read(&self, project_path: String) -> Result<NavigationState, AppError> {
        blocking(move || Ok(state::read_state(Path::new(&project_path)))).await
    }
    async fn navigation_pin(
        &self,
        project_path: String,
        item: NavigationItem,
    ) -> Result<NavigationState, AppError> {
        mutate(self, project_path, move |path| {
            state::pin_changed(path, item)
        })
        .await
    }
    async fn navigation_keep(
        &self,
        project_path: String,
        item: NavigationItem,
        before: Option<NavigationKey>,
    ) -> Result<NavigationState, AppError> {
        mutate(self, project_path, move |path| {
            state::keep_changed(path, item, before)
        })
        .await
    }
    async fn navigation_unpin(
        &self,
        project_path: String,
        keys: Vec<NavigationKey>,
    ) -> Result<NavigationState, AppError> {
        mutate(self, project_path, move |path| {
            state::unpin_changed(path, keys)
        })
        .await
    }
    async fn navigation_unkeep(
        &self,
        project_path: String,
        keys: Vec<NavigationKey>,
    ) -> Result<NavigationState, AppError> {
        mutate(self, project_path, move |path| {
            state::unkeep_changed(path, keys)
        })
        .await
    }
    async fn navigation_forget(
        &self,
        project_path: String,
        keys: Vec<NavigationKey>,
    ) -> Result<NavigationState, AppError> {
        mutate(self, project_path, move |path| {
            state::forget_changed(path, keys)
        })
        .await
    }
    async fn navigation_retitle(
        &self,
        project_path: String,
        item: NavigationItem,
    ) -> Result<NavigationState, AppError> {
        mutate(self, project_path, move |path| {
            state::retitle_changed(path, item)
        })
        .await
    }
    async fn navigation_describe(
        &self,
        project_path: String,
        item: NavigationItem,
    ) -> Result<Option<ResolvedItem>, AppError> {
        blocking(move || state::describe(Path::new(&project_path), item)).await
    }
}
