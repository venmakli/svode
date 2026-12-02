use std::path::{Path, PathBuf};

use tauri::Manager;

use crate::AppError;
use crate::git::{GitState, require_cli};
use crate::space::config;
use crate::space::types::SpaceGitType;
use svode_core::git::ops;
use svode_runtime::git::identity::{
    GlobalIdentityMutationPlan, IdentityState, apply_identity_to_project, get_effective_identity,
    get_global_identity_result, plan_global_identity_mutation, set_global_identity,
    set_local_identity, validate_email, validate_name,
};
use svode_runtime::git::{
    FanoutPreviewEntry, GitIdentity, GitIdentityOperations, GitSignal,
    GlobalIdentityMutationResult, GlobalIdentityResult, RepoIdentityResult,
};

use svode_runtime::signals::Signal;

impl GitIdentityOperations for crate::runtime::LocalRuntime<'_> {
    async fn get_git_identity(&self) -> Result<GlobalIdentityResult, AppError> {
        let state = self.app.state::<GitState>();
        let cli = require_cli(&state)?;
        get_global_identity_result(&cli).await
    }

    async fn set_git_identity(
        &self,
        name: String,
        email: String,
        expected_fingerprint: String,
    ) -> Result<GlobalIdentityMutationResult, AppError> {
        let app = self.app.clone();
        let git_state = self.app.state::<GitState>();
        let identity_state = self.app.state::<IdentityState>();
        let cli = require_cli(&git_state)?;
        let _guard = identity_state.lock().await;
        let current = get_global_identity_result(&cli).await?;
        let target = GitIdentity {
            name: validate_name(&name)?,
            email: validate_email(&email)?,
        };

        match plan_global_identity_mutation(&current, &expected_fingerprint, &target) {
            GlobalIdentityMutationPlan::Conflict => Ok(GlobalIdentityMutationResult {
                status: "conflict",
                canonical: current,
            }),
            GlobalIdentityMutationPlan::Unchanged => Ok(GlobalIdentityMutationResult {
                status: "unchanged",
                canonical: current,
            }),
            GlobalIdentityMutationPlan::Update => {
                set_global_identity(&cli, &target.name, &target.email).await?;
                let canonical = get_global_identity_result(&cli).await?;
                if canonical.global.as_ref() != Some(&target) {
                    return Err(AppError::General(
                        "global Git identity did not match the requested value after save"
                            .to_string(),
                    ));
                }
                app.state::<crate::runtime::RuntimeSignals>()
                    .publish(&Signal::Git(GitSignal::GlobalIdentityChanged(())));
                Ok(GlobalIdentityMutationResult {
                    status: "updated",
                    canonical,
                })
            }
        }
    }

    async fn get_repo_identity(&self, repo_path: String) -> Result<RepoIdentityResult, AppError> {
        let state = self.app.state::<GitState>();
        let cli = require_cli(&state)?;
        let path = PathBuf::from(&repo_path);
        get_effective_identity(&cli, &path).await
    }

    async fn set_repo_identity(
        &self,
        repo_path: String,
        name: Option<String>,
        email: Option<String>,
    ) -> Result<(), AppError> {
        let state = self.app.state::<GitState>();
        let cli = require_cli(&state)?;
        let path = PathBuf::from(&repo_path);
        set_local_identity(&cli, &path, name.as_deref(), email.as_deref()).await
    }

    async fn get_project_fanout_preview(
        &self,
        root_path: String,
    ) -> Result<Vec<FanoutPreviewEntry>, AppError> {
        let state = self.app.state::<GitState>();
        let cli = require_cli(&state)?;
        let root = PathBuf::from(&root_path);
        let cfg = config::read_space_config(&root)?;

        let mut out: Vec<FanoutPreviewEntry> = Vec::new();
        if let Some(spaces) = cfg.spaces.as_ref() {
            for sp in spaces {
                let space_dir = root.join(&sp.path);
                // Skip non-existent (ghost / missing) spaces — nothing to write to.
                if !space_dir.exists() {
                    continue;
                }
                // Only non-inline spaces have their own repo to receive identity.
                let git_type = match ops::detect_space_git_type(&cli, &root, &space_dir).await {
                    Ok(gt) => gt,
                    Err(_) => continue,
                };
                if matches!(git_type, SpaceGitType::Inline) {
                    continue;
                }

                let space_name = config::read_space_config(&space_dir)
                    .map(|c| c.name)
                    .unwrap_or_else(|_| {
                        space_dir
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| sp.path.clone())
                    });

                let identity = match get_effective_identity(&cli, &space_dir).await {
                    Ok(identity) => identity,
                    Err(_) => continue,
                };
                let will_replace = identity.local.is_some() || identity.source == "partial";

                out.push(FanoutPreviewEntry {
                    space_path: space_dir.to_string_lossy().to_string(),
                    space_name,
                    current_local: identity.local,
                    current_effective: identity.effective,
                    source: identity.source,
                    field_sources: identity.field_sources,
                    will_replace,
                });
            }
        }
        Ok(out)
    }

    async fn set_project_identity(
        &self,
        root_path: String,
        name: Option<String>,
        email: Option<String>,
        target_spaces: Vec<String>,
    ) -> Result<(), AppError> {
        let state = self.app.state::<GitState>();
        let cli = require_cli(&state)?;
        let root: &Path = Path::new(&root_path);
        apply_identity_to_project(
            &cli,
            root,
            name.as_deref(),
            email.as_deref(),
            &target_spaces,
        )
        .await
    }
}
