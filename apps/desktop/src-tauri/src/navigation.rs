//! Desktop event adapter for the common navigation state.
use std::path::{Path, PathBuf};
use svode_runtime::navigation::host::NavigationHost;
use svode_runtime::navigation::state::{
    expanded_paths_in_project, keep_launched, refresh_in_project, rekey_person_in_project,
    retarget, retarget_in_project, save_expanded_paths_in_project,
};
use svode_runtime::navigation::{NavigationItem, NavigationKey, NavigationRoutine};
use svode_runtime::navigation_expansion::NavigationExpansionOperations;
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

pub fn artifact_moved_in_project(
    app: &AppHandle,
    space: &str,
    project: Option<&str>,
    from: &str,
    to: &str,
) {
    notify(
        app,
        retarget_in_project(project.map(Path::new), Path::new(space), from, to),
    );
}

/// Keeps a pinned or kept person on an in-app change of its canonical email
/// in the repository of `space`.
pub fn person_renamed(app: &AppHandle, project: &Path, space: &Path, from: &str, to: &str) {
    notify(app, rekey_person_in_project(Some(project), space, from, to));
}

/// Drops the pinned and kept items an in-app deletion removed; the read of
/// their source confirms they are gone.
pub fn artifact_removed(app: &AppHandle, space: &str, project: Option<&str>) {
    notify(
        app,
        refresh_in_project(project.map(Path::new), Path::new(space)),
    );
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

impl NavigationHost for LocalRuntime<'_> {
    type Claim = ();

    async fn navigation_claim(&self, _: &Path) -> Result<(), AppError> {
        Ok(())
    }

    fn navigation_changed(&self, project: &Path) {
        notify(self.app, Ok(Some(project.to_path_buf())));
    }
}

impl NavigationExpansionOperations for LocalRuntime<'_> {
    async fn navigation_expanded_paths(
        &self,
        space: String,
        project_path: Option<String>,
    ) -> Result<Vec<String>, AppError> {
        blocking(move || {
            expanded_paths_in_project(project_path.as_deref().map(Path::new), Path::new(&space))
        })
        .await
    }

    async fn navigation_save_expanded_paths(
        &self,
        space: String,
        paths: Vec<String>,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        blocking(move || {
            save_expanded_paths_in_project(
                project_path.as_deref().map(Path::new),
                Path::new(&space),
                paths,
            )
        })
        .await
    }
}

impl svode_runtime::personal_view::PersonalViewOperations for LocalRuntime<'_> {
    async fn personal_view_read(
        &self,
        _: String,
        _: String,
        _: String,
        _: Option<String>,
    ) -> Result<svode_runtime::personal_view::PersonalViewState, AppError> {
        Ok(svode_runtime::personal_view::PersonalViewState::Client)
    }

    async fn personal_view_write(
        &self,
        _: String,
        _: String,
        _: String,
        _: Option<serde_json::Value>,
        _: Option<String>,
    ) -> Result<svode_runtime::personal_view::PersonalViewState, AppError> {
        Err(AppError::RuntimeCapabilityUnavailable)
    }
}
