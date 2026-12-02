//! Desktop event adapter for the common navigation state.
use std::path::{Path, PathBuf};
use svode_runtime::navigation::state::{
    describe, expanded_paths, forget, keep, keep_launched, pin, read_state, refresh, rekey_person,
    retarget, retitle, save_expanded_paths, unkeep, unpin,
};
use svode_runtime::navigation::{
    NavigationItem, NavigationKey, NavigationOperations, NavigationRoutine, NavigationState,
    ResolvedItem,
};
use svode_runtime::signals::Signal;
use tauri::{AppHandle, Manager};

use crate::commands::blocking;
use crate::error::AppError;
use crate::runtime::{LocalRuntime, RuntimeSignals};

fn notify(app: &AppHandle, changed: Result<Option<PathBuf>, AppError>) {
    match changed {
        Ok(Some(project)) => {
            if let Some(signals) = app.try_state::<RuntimeSignals>() {
                signals.publish(&Signal::navigation_changed(
                    svode_core::system_path::user_facing_path(&project),
                ));
            }
        }
        Ok(None) => {}
        Err(error) => tracing::warn!("navigation state not updated: {error}"),
    }
}

/// Keeps pinned and kept items on an in-app rename, move or change of form of
/// an artifact.
/// Navigation is recoverable UI state, so a failure never fails the change.
pub fn artifact_moved(app: &AppHandle, space: &str, from: &str, to: &str) {
    notify(app, retarget(Path::new(space), from, to));
}

/// Keeps a pinned or kept person on an in-app change of its canonical email
/// in the repository of `space`.
pub fn person_renamed(app: &AppHandle, space: &Path, from: &str, to: &str) {
    notify(app, rekey_person(space, from, to));
}

/// Drops the pinned and kept items an in-app deletion removed; the read of
/// their source confirms they are gone.
pub fn artifact_removed(app: &AppHandle, space: &str) {
    notify(app, refresh(Path::new(space)));
}

/// Keeps the session of a Routine launch in Now of its Project, whether a
/// window shows the Project or not (DF-210 R3), and tells the windows.
pub fn routine_launched(
    app: &AppHandle,
    project: &Path,
    item: NavigationItem,
    routine: NavigationRoutine,
    active: impl Fn(&NavigationKey) -> bool,
) {
    notify(
        app,
        keep_launched(project, item, routine, active)
            .map(|changed| changed.then(|| project.to_path_buf())),
    );
}

impl NavigationOperations for LocalRuntime<'_> {
    async fn navigation_read(&self, project_path: String) -> Result<NavigationState, AppError> {
        blocking(move || Ok(read_state(Path::new(&project_path)))).await
    }

    async fn navigation_pin(
        &self,
        project_path: String,
        item: NavigationItem,
    ) -> Result<NavigationState, AppError> {
        blocking(move || pin(Path::new(&project_path), item)).await
    }

    async fn navigation_keep(
        &self,
        project_path: String,
        item: NavigationItem,
        before: Option<NavigationKey>,
    ) -> Result<NavigationState, AppError> {
        blocking(move || keep(Path::new(&project_path), item, before)).await
    }

    async fn navigation_unpin(
        &self,
        project_path: String,
        keys: Vec<NavigationKey>,
    ) -> Result<NavigationState, AppError> {
        blocking(move || unpin(Path::new(&project_path), keys)).await
    }

    async fn navigation_unkeep(
        &self,
        project_path: String,
        keys: Vec<NavigationKey>,
    ) -> Result<NavigationState, AppError> {
        blocking(move || unkeep(Path::new(&project_path), keys)).await
    }

    async fn navigation_forget(
        &self,
        project_path: String,
        keys: Vec<NavigationKey>,
    ) -> Result<NavigationState, AppError> {
        blocking(move || forget(Path::new(&project_path), keys)).await
    }

    async fn navigation_retitle(
        &self,
        project_path: String,
        item: NavigationItem,
    ) -> Result<NavigationState, AppError> {
        blocking(move || retitle(Path::new(&project_path), item)).await
    }

    async fn navigation_describe(
        &self,
        project_path: String,
        item: NavigationItem,
    ) -> Result<Option<ResolvedItem>, AppError> {
        blocking(move || describe(Path::new(&project_path), item)).await
    }

    async fn navigation_expanded_paths(&self, space: String) -> Result<Vec<String>, AppError> {
        blocking(move || expanded_paths(Path::new(&space))).await
    }

    async fn navigation_save_expanded_paths(
        &self,
        space: String,
        paths: Vec<String>,
    ) -> Result<(), AppError> {
        blocking(move || save_expanded_paths(Path::new(&space), paths)).await
    }
}
