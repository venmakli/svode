//! Desktop entrypoint for the shared binary routing policy. The rules, the
//! generated blocks and the diagnostics live in `svode-core`; this exposes the
//! runtime operation over them.

use std::path::PathBuf;

use crate::runtime::LocalRuntime;
use svode_runtime::storage::LfsPolicyOperations;
use tauri::Manager;

use crate::error::AppError;
use crate::git::GitState;
use crate::index::IndexState;

use super::scope::resolve_effective_storage_scope;

use svode_core::storage::policy::{LfsPolicyDiagnostic, diagnose_repo_lfs_policy};

/// Report whether the generated routing block is current and which dirty
/// files are not covered by an effective Git LFS filter.
impl LfsPolicyOperations for LocalRuntime<'_> {
    async fn diagnose_lfs_policy(
        &self,
        project_path: String,
        space_id: Option<String>,
    ) -> Result<LfsPolicyDiagnostic, AppError> {
        let index_state = self.app.state::<IndexState>();
        let git_state = self.app.state::<GitState>();
        let project = PathBuf::from(&project_path);
        let scope =
            resolve_effective_storage_scope(&index_state, &project, space_id.as_deref()).await?;
        let cli = git_state.detected().cloned().ok_or(AppError::GitNotFound)?;
        let lock = git_state.get_lock(&scope.repo_dir).await;
        let _guard = lock.lock().await;

        Ok(diagnose_repo_lfs_policy(&cli, &scope.repo_dir, &scope.config).await?)
    }
}
