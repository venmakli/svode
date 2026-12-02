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
use crate::runtime::RuntimeSignals;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) type ProjectClaim = svode_runtime::local::ProjectLease;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[derive(Clone)]
pub(crate) struct ProjectClaim;

pub(crate) fn turn_hold(claim: Option<ProjectClaim>) -> Option<svode_agents::turns::TurnHold> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        claim.map(|claim| Arc::new(claim) as svode_agents::turns::TurnHold)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = claim;
        None
    }
}

pub(crate) async fn claim_project(
    app: &AppHandle,
    project: &Path,
) -> Result<ProjectClaim, AppError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        require_embedded_project(app, project)?;
        let state = app.state::<crate::runtime::identity::EmbeddedHost>();
        let owner = state.local_owner().await?.clone();
        let path = project.to_path_buf();
        let app = app.clone();
        crate::commands::blocking(move || {
            let canonical = std::fs::canonicalize(&path)?;
            require_embedded_project(&app, &canonical)?;
            Ok(owner.claim_project(&canonical)?)
        })
        .await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (app, project);
        Ok(ProjectClaim)
    }
}

/// Reject embedded project work while a window is using the separate owner,
/// including the interval after that process releases its lock.
pub(crate) fn require_embedded_project(_app: &AppHandle, _path: &Path) -> Result<(), AppError> {
    if _path
        .to_str()
        .is_some_and(crate::runtime::copy_address::is_remote_key)
    {
        return Err(AppError::RuntimeCapabilityUnavailable);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(routes) = _app.try_state::<crate::runtime::remote::RemoteRoutes>()
        && routes.separate(_path)
    {
        return Err(AppError::General(
            "The project is served by the separate runtime".into(),
        ));
    }
    Ok(())
}

/// Resolve the owning registered project for work that can outlive its window.
pub(crate) async fn claim_workdir(
    app: &AppHandle,
    cwd: &Path,
) -> Result<Option<ProjectClaim>, AppError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        require_embedded_project(app, cwd)?;
        if let Some(root) = app.state::<ProjectRuntimeState>().project_for_path(cwd) {
            return claim_project(app, &root).await.map(Some);
        }
        let state = app.state::<crate::runtime::identity::EmbeddedHost>();
        let owner = state.local_owner().await?.clone();
        let config = app
            .path()
            .app_config_dir()
            .map_err(|error| AppError::General(error.to_string()))?;
        let cwd = cwd.to_path_buf();
        let app = app.clone();
        crate::commands::blocking(move || {
            let cwd = std::fs::canonicalize(&cwd).map_err(|_| {
                AppError::PathNotAccessible(svode_core::system_path::user_facing_path(&cwd))
            })?;
            let registry = svode_core::project::registry::read(&config)?;
            let project = registry
                .spaces
                .into_iter()
                .filter_map(|entry| std::fs::canonicalize(entry.path).ok())
                .filter(|root| cwd.starts_with(root))
                .max_by_key(|root| root.components().count());
            project
                .map(|root| {
                    require_embedded_project(&app, &root)?;
                    Ok(owner.claim_project(&root)?)
                })
                .transpose()
        })
        .await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (app, cwd);
        Ok(None)
    }
}

#[derive(Default)]
pub struct ProjectRuntimeState(ProjectRuntime);

impl ProjectRuntimeState {
    pub(crate) fn runtime(&self) -> &ProjectRuntime {
        &self.0
    }

    pub(crate) async fn open_project(
        &self,
        app: &AppHandle,
        project: &Path,
        claim: ProjectClaim,
    ) -> Result<(), AppError> {
        let host = DesktopProjectHost(app.clone());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        self.0.open_claimed_project(&host, project, claim).await?;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = claim;
            self.0.open_project(&host, project).await?;
        }
        Ok(())
    }

    pub(crate) async fn close_project_if(
        &self,
        app: &AppHandle,
        project: &Path,
        should_close: impl FnOnce() -> bool + Send,
    ) {
        self.0
            .close_project_if(
                &DesktopProjectHost(app.clone()),
                project,
                true,
                should_close,
            )
            .await;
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
    fn git(&self) -> Option<&svode_runtime::git::service::GitService> {
        Some(crate::git::delivery::service(&self.0).inner().as_ref())
    }

    async fn repair_project(&self, project: &Path) {
        crate::git::delivery::repair_project(&self.0, project).await;
    }

    async fn repair_scope(&self, project: &Path, dir: &Path) {
        crate::git::delivery::repair_scope_best_effort(&self.0, project, dir).await;
    }

    async fn release_index_keys(&self, keys: Vec<IndexKey>) {
        self.0
            .state::<ProjectRuntimeState>()
            .runtime()
            .storage()
            .release_keys(keys)
            .await;
    }

    async fn space_unready(&self, key: IndexKey) {
        self.0
            .state::<ProjectRuntimeState>()
            .runtime()
            .storage()
            .set_lfs_state_with(
                &|signal| self.0.state::<RuntimeSignals>().publish(signal),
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
        let hold = self.project_runtime().hold_repository(project);
        let project = project.to_path_buf();
        tauri::async_runtime::spawn(async move {
            let _hold = hold;
            crate::git::delivery::commit_space_creations(&app, &project).await;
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

    fn context_targets(&self, path: &Path) -> Vec<(String, String)> {
        self.0
            .state::<svode_runtime::agent_context::state::AgentContextState>()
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
