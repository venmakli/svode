//! Desktop schedules the same LFS jobs as the standalone placement.
use crate::runtime::RuntimeSignals;
use std::path::Path;
use svode_core::index::IndexKey;
use tauri::{AppHandle, Manager};

pub fn download_in_background(app: &AppHandle, key: IndexKey) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let projects = app.state::<crate::project_runtime::ProjectRuntimeState>();
        let runtime = projects.runtime();
        runtime
            .storage()
            .download_missing(
                runtime.index(),
                &crate::git::delivery::runtime(&app),
                crate::git::delivery::service(&app).inner().clone(),
                key,
                &|signal| app.state::<RuntimeSignals>().publish(signal),
            )
            .await;
    });
}

pub fn refresh_unsent_in_background(app: &AppHandle, repository: &Path) {
    let app = app.clone();
    let repository = repository.to_path_buf();
    tauri::async_runtime::spawn(async move {
        let projects = app.state::<crate::project_runtime::ProjectRuntimeState>();
        let runtime = projects.runtime();
        runtime
            .storage()
            .refresh_repository_unsent(
                runtime.index(),
                &crate::git::delivery::runtime(&app),
                &repository,
                &|signal| app.state::<RuntimeSignals>().publish(signal),
            )
            .await;
    });
}
