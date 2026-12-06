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
    type Claim: Send + 'static;
    fn navigation_changed(&self, project: &Path);

    /// Hold the physical source for a metadata read/write, even if the
    /// server has not opened its operational project stores.
    fn navigation_claim(
        &self,
        project: &Path,
    ) -> impl std::future::Future<Output = Result<Self::Claim, AppError>> + Send;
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
    let claim = host.navigation_claim(&project).await?;
    let target = project.clone();
    let (state, changed) = blocking(move || {
        let _claim = claim;
        work(&target)
    })
    .await?;
    if changed {
        host.navigation_changed(&project);
    }
    Ok(state)
}

impl<H: NavigationHost + Sync> NavigationOperations for H {
    async fn navigation_read(&self, project_path: String) -> Result<NavigationState, AppError> {
        let claim = self.navigation_claim(Path::new(&project_path)).await?;
        blocking(move || {
            let _claim = claim;
            Ok(state::read_state(Path::new(&project_path)))
        })
        .await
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
        let claim = self.navigation_claim(Path::new(&project_path)).await?;
        blocking(move || {
            let _claim = claim;
            state::describe(Path::new(&project_path), item)
        })
        .await
    }
}
