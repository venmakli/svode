use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use svode_core::actors::resolver::ActorCatalogState;
use svode_core::git::cli::GitCli;
use svode_core::index::IndexKey;
use svode_core::index::project::SpacesChange;
use svode_core::page::nonce::WriteNonceRegistry;
use svode_runtime::project_runtime::{ProjectHost, ProjectRuntime};
use svode_runtime::signals::{AttachmentsInvalidationPayload, ProjectSignal, Signal};
use svode_runtime::watcher::{ByteSourceChanges, WatchHost};
use tauri::{AppHandle, Emitter, Manager};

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
            .open_project(&DesktopProjectHost(app.clone()), &project_path)
            .await?)
    }

    pub async fn close_project(&self, app: &AppHandle, project: &Path) {
        self.0
            .close_project(&DesktopProjectHost(app.clone()), project, true)
            .await;
    }

    pub async fn close_all(&self, app: &AppHandle) {
        self.0.close_all(&DesktopProjectHost(app.clone())).await;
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
            .reconcile_spaces(&DesktopProjectHost(app.clone()), project, false)
            .await?)
    }

    pub async fn refresh_after_root_pull(
        &self,
        app: &AppHandle,
        project: &Path,
    ) -> Result<(), AppError> {
        Ok(self
            .0
            .refresh_after_root_pull(&DesktopProjectHost(app.clone()), project)
            .await?)
    }
}

#[derive(Clone)]
pub(crate) struct DesktopProjectHost(pub(crate) AppHandle);

impl ProjectHost for DesktopProjectHost {
    async fn repair_project(&self, project: &Path) {
        crate::git::delivery::repair_project(&self.0, project).await;
    }

    async fn repair_scope(&self, project: &Path, dir: &Path) {
        crate::git::delivery::repair_scope_best_effort(&self.0, project, dir).await;
    }

    async fn release_index_keys(&self, keys: Vec<IndexKey>) {
        self.0.state::<IndexState>().release_lfs_keys(keys).await;
    }

    async fn space_unready(&self, key: IndexKey) {
        self.0
            .state::<IndexState>()
            .set_lfs_state_with(
                &self.0,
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

impl WatchHost for DesktopProjectHost {
    fn project_runtime(&self) -> &ProjectRuntime {
        self.0.state::<ProjectRuntimeState>().inner().runtime()
    }

    fn write_nonces(&self) -> &WriteNonceRegistry {
        self.0.state::<Arc<WriteNonceRegistry>>().inner()
    }

    fn actor_catalog(&self) -> &ActorCatalogState {
        self.0.state::<ActorCatalogState>().inner()
    }

    fn watch_git_cli(&self) -> Result<GitCli, AppError> {
        self.0.state::<crate::git::GitState>().require_cli()
    }

    fn publish_signal(&self, signal: &Signal) {
        self.0.state::<RuntimeSignals>().publish(signal);
    }

    fn git_touched(&self, space: &Path) {
        crate::git::auto_versions::touched(&self.0, space);
    }

    fn repository_changed(&self, space: &Path, repository: &Path) {
        crate::git::delivery::emit_committed(&self.0, space, repository);
    }

    fn context_targets(&self, path: &Path) -> Vec<(String, String)> {
        self.0
            .state::<crate::agent_context::AgentContextState>()
            .targets_observing_project_path(path)
    }

    fn has_byte_sources(&self) -> bool {
        self.0.state::<crate::apps::AppSourceState>().is_serving()
    }

    fn collect_byte_source_changes(
        &self,
        path: &Path,
        removed_directory: bool,
        changes: &mut ByteSourceChanges,
    ) {
        let sources = self.0.state::<crate::apps::AppSourceState>();
        changes
            .apps
            .extend(sources.sources_changed_by(path, removed_directory));
        changes
            .documents
            .extend(sources.documents_changed_by(path, removed_directory));
    }

    fn publish_byte_source_changes(&self, changes: ByteSourceChanges) {
        for (event, tokens) in [
            (crate::apps::APP_SOURCE_CHANGED_EVENT, changes.apps),
            (
                crate::apps::DOCUMENT_SOURCE_CHANGED_EVENT,
                changes.documents,
            ),
        ] {
            for capability_token in tokens {
                let _ = self.0.emit(
                    event,
                    serde_json::json!({ "capabilityToken": capability_token }),
                );
            }
        }
    }

    fn invalidate_attachment_sources(&self, evidence: &AttachmentsInvalidationPayload) {
        crate::attachments::delivery::emit_source_invalidation(&self.0, evidence);
    }
}
