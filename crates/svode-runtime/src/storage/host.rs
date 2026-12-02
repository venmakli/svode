//! Shared Storage operations for embedded and standalone placements.
use super::scope::resolve_effective_storage_scope;
use super::{Asset, EffectiveAssetsConfig, StorageOperations};
use crate::error::AppError;
use crate::git::service::GitService;
use crate::pages::operations_host::PageHost;
use crate::project_runtime::ProjectRuntime;
use crate::signals::{Signal, VariablesChange};
use crate::variables::host::VariableHost;
use sqlx::{Row, SqlitePool};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use svode_core::git::autocommit::SystemCommitKind;
use svode_core::git::cli::GitCli;
use svode_core::storage::config::{AssetsS3Config, AssetsStrategy, BinaryRoutingConfig};
use svode_core::storage::strategy::{
    self, ApplyStrategyResult, StrategyRequest, StrategyScope, StrategyWarning, StrategyWarningCode,
};

pub trait StorageHost: PageHost + VariableHost + Sync {
    fn storage_project_runtime(&self) -> &ProjectRuntime;
    fn storage_git_service(&self) -> Arc<GitService>;
    fn publish_storage_signal(&self, signal: &Signal);
}

pub fn space_id_for_key(key: &svode_core::index::IndexKey) -> Option<String> {
    match key {
        svode_core::index::IndexKey::Root(_) => None,
        svode_core::index::IndexKey::Space { space_id, .. } => Some(space_id.clone()),
    }
}

fn system_autocommit_enabled(config_dir: &Path) -> bool {
    svode_core::git::policy::effective_user_policy(config_dir).auto_commit_system
}

async fn system_paths_dirty_before_strategy_apply(
    cli: &GitCli,
    repo: &Path,
    paths: &[&str],
) -> Result<bool, AppError> {
    // `paths` is the fixed set of system paths a strategy change writes.
    let mut args = vec!["status", "--porcelain=v1", "-z", "--"];
    args.extend_from_slice(paths);
    let out = cli.exec(repo, &args).await?;
    if out.exit_code != 0 {
        return Err(AppError::GitCommandFailed(format!(
            "git status failed: {}",
            out.stderr
        )));
    }
    Ok(!out.stdout.is_empty())
}

async fn strategy_autocommit_blocker(
    cli: &GitCli,
    repo: &Path,
    paths: &[&str],
) -> Result<Option<StrategyWarningCode>, AppError> {
    if system_paths_dirty_before_strategy_apply(cli, repo, paths).await? {
        return Ok(Some(StrategyWarningCode::CommitSkippedChangedFiles));
    }
    Ok(None)
}

/// List all assets registered in this pool, newest first.
pub async fn list_asset_rows(pool: &SqlitePool) -> Result<Vec<Asset>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT id, rel_path, file_name, document_id, mime, size_bytes, created_at
        FROM assets
        ORDER BY created_at DESC
        "#,
    )
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(Asset {
            id: row.try_get("id")?,
            rel_path: row.try_get("rel_path")?,
            file_name: row.try_get("file_name")?,
            document_id: row.try_get("document_id")?,
            mime: row.try_get("mime")?,
            size_bytes: row.try_get("size_bytes")?,
            created_at: row.try_get("created_at")?,
        });
    }
    Ok(out)
}

impl<T: StorageHost> StorageOperations for T {
    async fn list_assets(
        &self,
        project_path: String,
        space_id: Option<String>,
    ) -> Result<Vec<Asset>, AppError> {
        let index_state = self.page_index();
        let project = PathBuf::from(&project_path);
        let scope =
            resolve_effective_storage_scope(index_state, &project, space_id.as_deref()).await?;
        let pool = index_state.get_or_create(&scope.pool_key).await?;
        list_asset_rows(&pool).await
    }

    async fn get_assets_config(
        &self,
        project_path: String,
        space_id: Option<String>,
    ) -> Result<EffectiveAssetsConfig, AppError> {
        let index_state = self.page_index();
        let project = PathBuf::from(&project_path);
        let scope =
            resolve_effective_storage_scope(index_state, &project, space_id.as_deref()).await?;
        let binary_routing = svode_core::storage::policy::effective_binary_routing(&scope.config);
        Ok(EffectiveAssetsConfig {
            unknown_strategy: matches!(scope.config.strategy, AssetsStrategy::Unknown(_)),
            strategy: scope.config.strategy,
            s3: scope.config.s3,
            default_s3_prefix: scope.default_s3_prefix,
            inherited_from_project: scope.inherited_from_project,
            owner_space_id: space_id_for_key(&scope.pool_key),
            binary_routing,
        })
    }

    async fn set_assets_strategy(
        &self,
        project_path: String,
        space_id: Option<String>,
        strategy: AssetsStrategy,
        binary_routing: BinaryRoutingConfig,
        s3_config: Option<AssetsS3Config>,
        s3_bindings: Option<svode_core::storage::s3::SecretBindings>,
    ) -> Result<ApplyStrategyResult, AppError> {
        let git_state = self.variables_git();
        let index_state = self.page_index();
        let autocommit = self.page_autocommit();
        let project = PathBuf::from(&project_path);
        let scope =
            resolve_effective_storage_scope(index_state, &project, space_id.as_deref()).await?;
        self.authorize_mutation(&scope.repo_dir).await?;
        let cli = git_state.require_cli()?;

        let planned = strategy::plan(
            StrategyScope {
                config_dir: &scope.config_dir,
                inherited_from_project: scope.inherited_from_project,
                default_s3_prefix: &scope.default_s3_prefix,
            },
            StrategyRequest {
                strategy: strategy.clone(),
                binary_routing,
                s3: s3_config,
            },
        )?;

        let should_autocommit_strategy = system_autocommit_enabled(&scope.config_dir);
        let autocommit_blocker = if should_autocommit_strategy {
            strategy_autocommit_blocker(
                &cli,
                &scope.repo_dir,
                SystemCommitKind::AssetsStrategy.paths(),
            )
            .await?
        } else {
            None
        };

        let catalog_dir = self.variables_config_dir()?;
        let mut next_agent_config = None;
        let svode_lfs_path = if matches!(strategy, AssetsStrategy::LfsS3) {
            let cfg = planned.assets().s3.as_ref().ok_or_else(|| {
                AppError::Storage("lfs-s3 requires endpoint/bucket/region".into())
            })?;
            let saved = svode_core::storage::s3::AgentConfig::read(&scope.repo_dir).ok();
            let bindings = match s3_bindings {
                Some(bindings) => bindings,
                None => match saved {
                    Some(saved)
                        if saved.endpoint == cfg.endpoint
                            && saved.bucket == cfg.bucket
                            && saved.region == cfg.region =>
                    {
                        saved.bindings
                    }
                    Some(_) => {
                        return Err(AppError::Storage(
                            "Select S3 Secrets explicitly for the new target".into(),
                        ));
                    }
                    None => {
                        return Err(AppError::Storage(
                            svode_core::storage::s3::SETUP_REQUIRED.into(),
                        ));
                    }
                },
            };
            let directory = catalog_dir.clone();
            let target = cfg.clone();
            let variables_project = project.clone();
            let variables_space = space_id.clone();
            next_agent_config = Some(
                self.variables_state()
                    .run_locked(move || {
                        svode_core::storage::s3::AgentConfig::prepare(
                            &directory,
                            &variables_project,
                            variables_space.as_deref(),
                            &target,
                            bindings,
                            &svode_core::variables::DeviceSecretStore::new(&directory),
                        )
                        .map_err(AppError::Storage)
                    })
                    .await?,
            );
            Some(svode_core::storage::lfs::resolve_agent_binary()?)
        } else {
            None
        };

        let mut result = planned
            .apply(git_state, &scope.repo_dir, svode_lfs_path.as_deref())
            .await?;
        if let Some(agent_config) = next_agent_config {
            let repo = scope.repo_dir.clone();
            self.variables_state()
                .run_locked(move || {
                    agent_config
                        .publish(
                            &catalog_dir,
                            &repo,
                            &svode_core::variables::DeviceSecretStore::new(&catalog_dir),
                        )
                        .map_err(AppError::Storage)
                })
                .await?;
            self.publish_variable_signal(VariablesChange::Unspecified(()));
        }

        // Commit `.gitattributes` + `.gitignore` + `.lfsconfig` + `.svode/config.json` via the
        // system-commit pipeline so it routes to the correct repo (inline → root,
        // independent/submodule → space) under a single "Update assets strategy"
        // commit. This replaces the bare `git add` that previously lived inside
        // `apply_strategy`.
        if should_autocommit_strategy {
            if let Some(code) = autocommit_blocker {
                result.warnings.push(StrategyWarning::new(code));
            } else if let Err(e) = autocommit
                .commit_system_now(
                    project.clone(),
                    scope.repo_dir.clone(),
                    SystemCommitKind::AssetsStrategy,
                )
                .await
            {
                tracing::warn!("commit_system_now (AssetsStrategy) failed: {e}");
            }
        }
        Ok(result)
    }

    /// Count the untracked files the `local` blocks of the storage scope's
    /// repository keep out of Git: the confirmation of leaving `local` names how
    /// many will appear in Changes.
    async fn count_local_files(
        &self,
        project_path: String,
        space_id: Option<String>,
    ) -> Result<usize, AppError> {
        let index_state = self.page_index();
        let git_state = self.variables_git();
        let project = PathBuf::from(&project_path);
        let scope =
            resolve_effective_storage_scope(index_state, &project, space_id.as_deref()).await?;
        let cli = git_state.require_cli()?;
        let held =
            svode_core::storage::local_release::files_held_by_local_rules(&cli, &scope.repo_dir)
                .await?;
        Ok(held.len())
    }

    /// Tell the frontend whether the keychain currently holds credentials for
    /// the target pool's saved S3 config — used to render a "credentials saved"
    /// badge instead of leaving the secret fields looking blank.
    async fn has_s3_credentials(
        &self,
        project_path: String,
        space_id: Option<String>,
    ) -> Result<bool, AppError> {
        let index_state = self.page_index();
        let project = PathBuf::from(&project_path);
        let scope =
            resolve_effective_storage_scope(index_state, &project, space_id.as_deref()).await?;
        let Some(target) = scope.config.s3 else {
            return Ok(false);
        };
        tokio::task::spawn_blocking(move || {
            svode_core::storage::s3::AgentConfig::read_for_target(&scope.repo_dir, &target)
                .and_then(|config| config.resolve())
                .map(|_| true)
                .map_err(AppError::Storage)
        })
        .await
        .map_err(|e| AppError::Storage(format!("S3 credentials task failed: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn strategy_autocommit_blocker_detects_dirty_strategy_files() -> Result<(), AppError> {
        let Some((cli, _temp, repo)) = setup_clean_repo().await? else {
            return Ok(());
        };

        std::fs::write(repo.join(".gitignore"), "dirty\n")?;

        let blocker =
            strategy_autocommit_blocker(&cli, &repo, SystemCommitKind::AssetsStrategy.paths())
                .await?;
        assert_eq!(
            blocker,
            Some(StrategyWarningCode::CommitSkippedChangedFiles)
        );
        Ok(())
    }

    #[tokio::test]
    async fn strategy_autocommit_blocker_detects_dirty_lfs_declaration() -> Result<(), AppError> {
        let Some((cli, _temp, repo)) = setup_clean_repo().await? else {
            return Ok(());
        };

        std::fs::write(
            repo.join(".lfsconfig"),
            "[lfs]\n\turl = https://lfs.example.test/\n",
        )?;

        let blocker =
            strategy_autocommit_blocker(&cli, &repo, SystemCommitKind::AssetsStrategy.paths())
                .await?;
        assert_eq!(
            blocker,
            Some(StrategyWarningCode::CommitSkippedChangedFiles)
        );
        Ok(())
    }

    #[tokio::test]
    async fn strategy_autocommit_ignores_foreign_staged_changes() -> Result<(), AppError> {
        let Some((cli, _temp, repo)) = setup_clean_repo().await? else {
            return Ok(());
        };

        // The strategy commit takes only its own paths, so other staged
        // changes no longer skip it.
        std::fs::write(repo.join("README.md"), "# Project\n\nstaged\n")?;
        git_ok(&cli, &repo, &["add", "README.md"]).await?;

        let blocker =
            strategy_autocommit_blocker(&cli, &repo, SystemCommitKind::AssetsStrategy.paths())
                .await?;
        assert!(blocker.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn strategy_autocommit_blocker_allows_clean_repo() -> Result<(), AppError> {
        let Some((cli, _temp, repo)) = setup_clean_repo().await? else {
            return Ok(());
        };

        let blocker =
            strategy_autocommit_blocker(&cli, &repo, SystemCommitKind::AssetsStrategy.paths())
                .await?;
        assert!(blocker.is_none());
        Ok(())
    }

    async fn setup_clean_repo()
    -> Result<Option<(GitCli, tempfile::TempDir, std::path::PathBuf)>, AppError> {
        let cli = match GitCli::detect() {
            Ok(cli) => cli,
            Err(_) => return Ok(None),
        };
        let temp = tempfile::tempdir()?;
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".svode"))?;

        git_ok(&cli, &repo, &["init"]).await?;
        git_ok(&cli, &repo, &["config", "user.email", "test@example.com"]).await?;
        git_ok(&cli, &repo, &["config", "user.name", "Svode Test"]).await?;

        std::fs::write(repo.join(".gitignore"), "# ignore\n")?;
        std::fs::write(
            repo.join(".svode").join("config.json"),
            r#"{"name":"Project"}"#,
        )?;
        std::fs::write(repo.join("README.md"), "# Project\n")?;
        git_ok(
            &cli,
            &repo,
            &["add", ".gitignore", ".svode/config.json", "README.md"],
        )
        .await?;
        git_ok(&cli, &repo, &["commit", "-m", "Initial commit"]).await?;

        Ok(Some((cli, temp, repo)))
    }

    async fn git_ok(cli: &GitCli, repo: &Path, args: &[&str]) -> Result<(), AppError> {
        let out = cli.exec(repo, args).await?;
        if out.exit_code != 0 {
            return Err(AppError::GitCommandFailed(format!(
                "git {} failed: {}",
                args.join(" "),
                out.stderr
            )));
        }
        Ok(())
    }
}
