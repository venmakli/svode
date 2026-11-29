use std::collections::HashSet;
use std::path::{Path, PathBuf};

use svode_core::index::IndexKey;
use svode_core::index::project::SpacesChange;
use svode_runtime::project_runtime::{ProjectHost, ProjectRuntime};
use svode_runtime::signals::{ProjectSignal, Signal};
use tauri::{AppHandle, Manager};

use crate::AppError;
use crate::index::IndexState;
use crate::runtime::RuntimeSignals;

#[derive(Default)]
pub struct ProjectRuntimeState(ProjectRuntime);

impl ProjectRuntimeState {
    pub(crate) fn runtime(&self) -> &ProjectRuntime {
        &self.0
    }

    pub async fn open_project(
        &self,
        app: &AppHandle,
        project_path: PathBuf,
    ) -> Result<(), AppError> {
        Ok(self
            .0
            .open_project(&DesktopProjectHost(app), &project_path)
            .await?)
    }

    pub async fn close_project(&self, app: &AppHandle, project: &Path) {
        self.0
            .close_project(&DesktopProjectHost(app), project, true)
            .await;
    }

    pub async fn close_all(&self, app: &AppHandle) {
        self.0.close_all(&DesktopProjectHost(app)).await;
    }

    pub(crate) fn project_for_path(&self, path: &Path) -> Option<PathBuf> {
        self.0.project_for_path(path)
    }

    pub(crate) fn projects_sharing_repository(&self, repository: &Path) -> HashSet<String> {
        self.0.projects_sharing_repository(repository)
    }

    pub async fn reconcile_spaces(
        &self,
        app: &AppHandle,
        project: &Path,
    ) -> Result<SpacesChange, AppError> {
        Ok(self
            .0
            .reconcile_spaces(&DesktopProjectHost(app), project, false)
            .await?)
    }

    pub async fn pick_up_spaces(
        &self,
        app: &AppHandle,
        project: &Path,
    ) -> Result<SpacesChange, AppError> {
        Ok(self
            .0
            .reconcile_spaces(&DesktopProjectHost(app), project, true)
            .await?)
    }

    pub async fn refresh_after_root_pull(
        &self,
        app: &AppHandle,
        project: &Path,
    ) -> Result<(), AppError> {
        Ok(self
            .0
            .refresh_after_root_pull(&DesktopProjectHost(app), project)
            .await?)
    }
}

struct DesktopProjectHost<'a>(&'a AppHandle);

impl ProjectHost for DesktopProjectHost<'_> {
    async fn repair_project(&self, project: &Path) {
        crate::git::delivery::repair_project(self.0, project).await;
    }

    async fn repair_scope(&self, project: &Path, dir: &Path) {
        crate::git::delivery::repair_scope_best_effort(self.0, project, dir).await;
    }

    async fn release_index_keys(&self, keys: Vec<IndexKey>) {
        self.0.state::<IndexState>().release_lfs_keys(keys).await;
    }

    async fn space_unready(&self, key: IndexKey) {
        self.0
            .state::<IndexState>()
            .set_lfs_state_with(
                self.0,
                &key,
                svode_core::storage::lfs::LfsState::NotApplicable,
            )
            .await;
    }

    fn publish(&self, signal: ProjectSignal) {
        self.0
            .state::<RuntimeSignals>()
            .publish(&Signal::Project(signal));
    }

    fn commit_creations(&self, project: &Path) {
        let app = self.0.clone();
        let project = project.to_path_buf();
        tauri::async_runtime::spawn(async move {
            crate::git::auto_versions::commit_space_creations(&app, &project).await;
        });
    }
}
