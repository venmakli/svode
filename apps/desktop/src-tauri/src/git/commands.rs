use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauri::{AppHandle, Manager};

use super::GitState;
use super::delivery::host;
use crate::AppError;
use crate::index::update::IndexUpdateState;
use crate::index::{IndexKey, IndexState};
use crate::space::types::{GitUserPolicy, SpaceGitType};
use svode_core::git::autocommit::{AutocommitService, SystemCommitKind};
use svode_core::git::cli::{GitAvailability, GitCli};
use svode_core::git::operations::SharedError;
use svode_core::git::ops::{GitStatus, UnpushedCommit};
use svode_core::git::path::{RootMode, normalize_repo_relative, repo_relative_from_base};
use svode_core::git::save::save;
use svode_core::git::versions::{self, MessageLanguage};
use svode_core::git::{
    conflict_base, conflict_file, conflict_kind, flow, markers, ops, page_merge, sync,
};
use svode_core::project::scaffold;
use svode_core::system_path;
use svode_runtime::git::{
    GitOperations, GitSetRemoteResult, GitSignal, GitTrackedRemoteReconciliation,
    GitTrackedRemoteReconciliationStatus,
};
use svode_runtime::signals::Signal;

/// Emit `space:synced` after a successful `git_sync(space)` finishes (and any
/// reindex/post-sync work is done). Consumers — file watcher reindex,
/// cross-space link re-validation — see a fresh index.
fn emit_space_synced(app: &AppHandle, key: &IndexKey) {
    let (project_path, space_id) = match key {
        IndexKey::Root(p) => (system_path::user_facing_path(p), None),
        IndexKey::Space { project, space_id } => (
            system_path::user_facing_path(project),
            Some(space_id.clone()),
        ),
    };
    app.state::<crate::runtime::RuntimeSignals>()
        .publish(&Signal::Git(GitSignal::SpaceSynced {
            project_path,
            space_id,
        }));
}

pub(crate) async fn invalidate_actor_space(app: &AppHandle, space: &Path) {
    if let Err(error) = crate::actors::invalidate_space(app, space).await {
        tracing::warn!(
            space = %space.display(),
            "failed to invalidate actor catalog after successful Git operation: {error}"
        );
    }
}

fn publish_repository_access(app: &AppHandle, snapshot: &super::access::RepositoryAccessSnapshot) {
    super::access::emit_repository_access_changed(app, &snapshot.repository_id);
}

pub(crate) fn auto_commit_structural_enabled(space_path: &Path) -> bool {
    svode_core::git::policy::effective_user_policy(space_path).auto_commit_structural
}

pub(crate) async fn init_repo_with_policy(cli: &GitCli, path: &Path) -> Result<(), AppError> {
    Ok(
        ops::init_with_optional_scaffold_commit(cli, path, auto_commit_structural_enabled(path))
            .await?,
    )
}

async fn resolve_git_user_policy_target(
    state: &GitState,
    space: &Path,
    project_path: Option<&str>,
) -> Result<PathBuf, AppError> {
    let Some(proj) = project_path.filter(|proj| !proj.is_empty()) else {
        return Ok(space.to_path_buf());
    };

    let project = PathBuf::from(proj);
    if project == space {
        return Ok(project);
    }

    let cli = state.cli()?;
    let git_type = ops::detect_space_git_type(cli, &project, space).await?;
    Ok(match git_type {
        SpaceGitType::Inline => project,
        SpaceGitType::Independent | SpaceGitType::Submodule => space.to_path_buf(),
    })
}

fn drop_legacy_shared_git_policy(config_target: &Path) {
    if !config_target.join(".svode").join("config.json").exists() {
        return;
    }

    match crate::space::config::read_space_config(config_target) {
        Ok(config) if config.git.is_some() => {
            if let Err(e) = crate::space::config::write_space_config(config_target, &config) {
                tracing::warn!("failed to drop legacy shared git policy: {e}");
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("failed to read shared config for policy migration: {e}"),
    }
}

impl svode_runtime::projects::CloneSpaceOperation for crate::runtime::LocalRuntime<'_> {
    async fn git_clone_space(
        &self,
        url: String,
        target_path: String,
        project_path: String,
        git_type: String,
    ) -> Result<(), AppError> {
        let state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let app = self.app.clone();
        ops::validate_clone_url(&url)?;
        let project_dir = PathBuf::from(&project_path);
        let target = PathBuf::from(&target_path);
        let target_folder = repo_relative_from_base(&project_dir, &target, RootMode::Reject)?;
        let space_folder = svode_core::git::path::normalize_space_folder(&target_folder)?;
        if let Some(parent_dir) = target.parent() {
            std::fs::create_dir_all(parent_dir)?;
        }

        crate::git::delivery::require_scope_repair(&app, &project_dir, &project_dir).await?;

        if git_type == "submodule" {
            let cli = state.require_cli()?;
            let child_lock = state.get_lock(&target).await;
            let child_guard = child_lock.lock().await;
            let lock = state.get_lock(&project_dir).await;
            let _guard = lock.lock().await;
            super::clone::submodule_add_with_progress(
                &cli,
                self.stream.as_ref(),
                &project_dir,
                &url,
                &space_folder,
            )
            .await?;
            // Scaffold .svode/ and README.md if not present
            let svode_dir = target.join(".svode");
            let svode_existed_before = svode_dir.exists();
            let readme_existed_before = target.join("README.md").exists();
            if svode_existed_before {
                scaffold::ensure_scope_readme(&target, &space_folder)?;
            } else {
                scaffold::scaffold(&target, &space_folder, "", "", scaffold::Storage::Own)?;
            }
            drop(_guard);
            drop(child_guard);
            crate::git::delivery::repair_scope_best_effort(&app, &project_dir, &target).await;
            if !svode_existed_before || !readme_existed_before {
                let commit_result = if !svode_existed_before && readme_existed_before {
                    autocommit.commit_scaffold(project_dir, target).await
                } else if !svode_existed_before {
                    autocommit
                        .commit_scaffold_with_readme(project_dir, target)
                        .await
                } else {
                    autocommit.commit_scope_readme(project_dir, target).await
                };
                if let Err(e) = commit_result {
                    tracing::warn!("commit_scaffold failed after submodule clone: {e}");
                }
            }
        } else {
            // independent
            let cli = state.require_cli()?;
            let lock = state.get_lock(&target).await;
            let _guard = lock.lock().await;
            super::clone::clone_with_progress(&cli, self.stream.as_ref(), &url, &target).await?;
            ops::add_independent_gitignore(&project_dir, &space_folder)?;
            drop(_guard);
            crate::git::delivery::repair_scope_best_effort(&app, &project_dir, &target).await;
        }
        Ok(())
    }
}

/// The interface language of the author now: version messages are written
/// in it (Stage 11 1.G); English when the preference cannot be read.
pub(crate) fn message_language(app: &AppHandle) -> MessageLanguage {
    app.path()
        .app_config_dir()
        .ok()
        .and_then(|dir| crate::space::settings::read_app_preferences(&dir).ok())
        .map(|preferences| MessageLanguage::from_locale(&preferences.language))
        .unwrap_or_default()
}

pub(crate) async fn refresh_synced_repository(app: &AppHandle, cli: &GitCli, path: &Path) {
    let access_state = app.state::<super::access::RepositoryAccessState>();
    let index_state = app.state::<IndexState>();
    let index_updates = app.state::<IndexUpdateState>();
    let evidence = async {
        let store_path = super::access::access_store_path(app)?;
        access_state
            .record_writable_evidence(cli, path, &store_path)
            .await
    }
    .await;
    match evidence {
        Ok(snapshot) => publish_repository_access(app, &snapshot),
        Err(error) => {
            tracing::warn!("failed to record repository write evidence after sync: {error}");
        }
    }
    let key = index_state
        .key_for_space_dir(&path)
        .await
        .unwrap_or_else(|| IndexKey::Root(path.to_path_buf()));
    let changed = ops::diff_after_pull(cli, &path).await.ok();
    if let Some(changed) = &changed {
        if !changed.is_empty() {
            if let Err(e) = crate::index::update::reindex_after_pull(
                &index_state,
                &index_updates,
                &key,
                changed.clone(),
            )
            .await
            {
                tracing::warn!("reindex_after_pull failed: {e}");
            }
        }
    }
    // Root pulls may introduce new inline spaces in `SpaceConfig.spaces`
    // — open pools for newcomers (5.4). For non-root keys, this is a
    // no-op since child spaces don't carry their own `spaces` list under
    // the flat-space invariant.
    if let IndexKey::Root(ref project) = key {
        if let Err(e) = app
            .state::<crate::project_runtime::ProjectRuntimeState>()
            .refresh_after_root_pull(app, project)
            .await
        {
            tracing::warn!("refresh_after_root_pull failed: {e}");
        }
    }
    index_state
        .invalidate_project_backlinks(key.project())
        .await;
    invalidate_actor_space(&app, &path).await;
    if let Some(changed) = &changed {
        emit_sync_domain_invalidations(&app, &index_state, &key, &path, changed).await;
    }
    emit_space_synced(&app, &key);
    // Every successful sync downloads the LFS files still missing,
    // whatever it brought in (DF-368 R1), unless it could not reach the
    // file server of the repository (DF-378 R4).
    if !cli.file_server_unreachable(path) {
        crate::storage::lfs::download_in_background(app, key);
    }
}

fn normalize_commit_paths(file_paths: Vec<String>) -> Result<Vec<String>, AppError> {
    let mut paths = Vec::new();
    for file_path in file_paths {
        let normalized = normalize_repo_relative(&file_path, RootMode::Reject)?;
        if !paths.iter().any(|path| path == &normalized) {
            paths.push(normalized);
        }
    }
    Ok(paths)
}

async fn conflict_marker_size(
    state: &GitState,
    space_path: &str,
    path: &str,
) -> Result<usize, AppError> {
    let target = svode_core::page::resolve_page_target(Path::new(space_path), path)?;
    let Some(cli) = state.detected() else {
        return Ok(markers::DEFAULT_MARKER_SIZE);
    };
    Ok(markers::marker_size(cli, &target.absolute).await?)
}

async fn emit_sync_domain_invalidations(
    app: &AppHandle,
    index_state: &IndexState,
    key: &IndexKey,
    synced_space: &Path,
    changed: &[String],
) {
    let repository = match app.state::<GitState>().require_cli() {
        Ok(cli) => ops::resolve_target_repo(&cli, key.project(), synced_space)
            .await
            .map(|(_, repository)| repository)
            .unwrap_or_else(|_| synced_space.to_path_buf()),
        Err(_) => synced_space.to_path_buf(),
    };
    for relative in changed {
        let normalized = relative.replace('\\', "/");
        for suffix in ["/.svode/agent-actors.json", "/.svode/local.json"] {
            if let Some(owner) = normalized.strip_suffix(suffix) {
                crate::agent_actors::commands::emit_catalog_invalidation(
                    app,
                    key.project(),
                    &repository.join(owner),
                );
            }
        }
        if matches!(
            normalized.as_str(),
            ".svode/agent-actors.json" | ".svode/local.json"
        ) {
            crate::agent_actors::commands::emit_catalog_invalidation(
                app,
                key.project(),
                &repository,
            );
        }
    }

    let project = key.project().to_path_buf();
    for owner_key in index_state.keys_for_project(&project).await {
        let Ok(space_path) = index_state.dir_for_key(&owner_key).await else {
            continue;
        };
        let Ok(relative_space) = space_path.strip_prefix(&repository) else {
            continue;
        };
        let prefix = relative_space.to_string_lossy().replace('\\', "/");
        for relative in changed {
            let relative = relative.replace('\\', "/");
            let within_space = if prefix.is_empty() {
                relative.as_str()
            } else if let Some(within) = relative.strip_prefix(&format!("{prefix}/")) {
                within
            } else {
                continue;
            };
            let Some(owner_path) =
                svode_core::routines::parser::definition_file_owner_path(within_space)
            else {
                continue;
            };
            let owner_kind = crate::routines::RoutineOwnerKind::for_owner_path(
                &owner_path,
                matches!(owner_key, IndexKey::Root(_)),
            );
            crate::routines::emit_invalidation(
                app,
                crate::routines::RoutineInvalidationPayload {
                    project_path: key.project().to_string_lossy().into_owned(),
                    space_path: space_path.to_string_lossy().into_owned(),
                    owner_kind,
                    owner_path,
                },
            );
        }
    }
}

impl GitOperations for crate::runtime::LocalRuntime<'_> {
    async fn git_check_availability(&self) -> Result<GitAvailability, AppError> {
        let state = self.app.state::<GitState>();
        // The installed CLI whatever its release: this check is how an update of
        // an outdated Git becomes visible.
        match state.installed() {
            Some(cli) => Ok(cli.check_availability().await),
            None => Ok(GitAvailability::missing()),
        }
    }

    async fn git_init_space(&self, space_path: String) -> Result<(), AppError> {
        let app = self.app.clone();
        let state = self.app.state::<GitState>();
        let path = PathBuf::from(&space_path);
        if path.join(".git").symlink_metadata().is_ok() {
            super::access::require_repository_mutation(&app, &path).await?;
            crate::git::delivery::require_scope_repair(&app, &path, &path).await?;
        }
        let lock = state.get_lock(&path).await;
        let _guard = lock.lock().await;
        init_repo_with_policy(state.cli()?, &path).await?;
        drop(_guard);
        crate::git::delivery::repair_project(&app, &path).await;
        Ok(())
    }

    async fn git_get_remote(&self, space_path: String) -> Result<Option<String>, AppError> {
        let state = self.app.state::<GitState>();
        let path = PathBuf::from(&space_path);
        let repository = super::access::resolve_repository(state.cli()?, &path).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        Ok(ops::get_remote(state.cli()?, &path).await?)
    }

    async fn git_set_remote(
        &self,
        space_path: String,
        url: String,
        project_path: Option<String>,
        space_id: Option<String>,
    ) -> Result<GitSetRemoteResult, AppError> {
        let app = self.app.clone();
        let state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let path = PathBuf::from(&space_path);
        let reconcile_target = project_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .zip(space_id.as_deref())
            .map(|(project, space_id)| (PathBuf::from(project), space_id.to_string()));

        let cli = state.require_cli()?;
        let repository = super::access::resolve_repository(state.cli()?, &path).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        ops::set_remote(&cli, &path, &url).await?;
        drop(_guard);
        host(&app).invalidate_repository_access(&cli, &path).await;

        let tracked_reconciliation = if let Some((project, space_id)) = &reconcile_target {
            match super::access::require_repository_mutation_paths(
                &app,
                vec![project.join(".svode").join("config.json")],
            )
            .await
            {
                Ok(_) => {
                    match crate::space::project::reconcile_space_url(project, space_id, Some(&url))
                    {
                        Ok(()) => GitTrackedRemoteReconciliation::updated(),
                        Err(error) => GitTrackedRemoteReconciliation::from_error(error),
                    }
                }
                Err(error) => GitTrackedRemoteReconciliation::from_error(error),
            }
        } else {
            GitTrackedRemoteReconciliation::not_required()
        };

        // Commit the config change (reconcile_space_url may have updated parent
        // .svode/config.json). Routes per space git type.
        if matches!(
            tracked_reconciliation.status,
            GitTrackedRemoteReconciliationStatus::Updated
        ) && let Some(proj_path) = project_path
        {
            if !proj_path.is_empty() {
                if let Err(e) = autocommit
                    .commit_system_now(
                        PathBuf::from(&proj_path),
                        path,
                        SystemCommitKind::SpaceConfig,
                    )
                    .await
                {
                    tracing::warn!("commit_system_now (set_remote) failed: {e}");
                }
            }
        }

        Ok(GitSetRemoteResult {
            local_remote_updated: true,
            tracked_reconciliation,
        })
    }

    async fn git_push(&self, space_path: String) -> Result<GitStatus, SharedError> {
        let app = self.app.clone();
        flow::push(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
            false,
        )
        .await
    }

    async fn git_status(
        &self,
        space_path: String,
        remote_counts: Option<bool>,
    ) -> Result<GitStatus, AppError> {
        let state = self.app.state::<GitState>();
        let path = PathBuf::from(&space_path);
        state.status(&path, remote_counts.unwrap_or(false)).await
    }

    /// The unfinished Git operation that stops sync, shown by the Git sync Dialog.
    async fn git_sync_preflight(
        &self,
        space_path: String,
    ) -> Result<Option<sync::SyncResult>, AppError> {
        let state = self.app.state::<GitState>();
        Ok(state
            .runtime()
            .sync_preflight(Path::new(&space_path))
            .await?)
    }

    /// The remote counters of the repository of `space_path`, from a fetch the
    /// sync rhythm limits like the rest of background network (DF-285).
    async fn git_fetch_status(&self, space_path: String) -> Result<GitStatus, SharedError> {
        let app = self.app.clone();
        super::delivery::service(&app)
            .fetch_status(Path::new(&space_path))
            .await
    }

    async fn git_commit_file(
        &self,
        project_path: Option<String>,
        space_path: String,
        file_path: String,
    ) -> Result<flow::SaveReport, AppError> {
        let app = self.app.clone();
        let state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let path = PathBuf::from(&space_path);
        let project = project_path
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        if file_path == ".svode/AGENTS.md"
            && let Some(project) = &project
        {
            super::access::require_repository_mutation(&app, &path).await?;
            autocommit
                .commit_system_manual_now(
                    project.clone(),
                    path.clone(),
                    SystemCommitKind::AgentInstructions,
                )
                .await?;
            return Ok(flow::SaveReport {
                status: state.status(&path, false).await?,
                parent: None,
            });
        }
        let result = save(
            state.runtime(),
            host(&app).as_ref(),
            project.as_deref(),
            &path,
            Some(normalize_commit_paths(vec![file_path])?),
            message_language(&app),
        )
        .await
        .map_err(AppError::from);
        invalidate_actor_space(&app, &path).await;
        result
    }

    async fn git_commit_all(
        &self,
        project_path: Option<String>,
        space_path: String,
    ) -> Result<flow::SaveReport, AppError> {
        let app = self.app.clone();
        let state = self.app.state::<GitState>();
        let path = PathBuf::from(&space_path);
        let project = project_path
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let result = save(
            state.runtime(),
            host(&app).as_ref(),
            project.as_deref(),
            &path,
            None,
            message_language(&app),
        )
        .await
        .map_err(AppError::from);
        invalidate_actor_space(&app, &path).await;
        result
    }

    async fn git_commit_paths(
        &self,
        project_path: Option<String>,
        space_path: String,
        file_paths: Vec<String>,
    ) -> Result<flow::SaveReport, AppError> {
        let app = self.app.clone();
        let state = self.app.state::<GitState>();
        let path = PathBuf::from(&space_path);
        let project = project_path
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let result = save(
            state.runtime(),
            host(&app).as_ref(),
            project.as_deref(),
            &path,
            Some(normalize_commit_paths(file_paths)?),
            message_language(&app),
        )
        .await
        .map_err(AppError::from);
        invalidate_actor_space(&app, &path).await;
        result
    }

    async fn git_sync(
        &self,
        space_path: String,
        background: Option<bool>,
    ) -> Result<flow::SyncReport, SharedError> {
        let app = self.app.clone();
        // Open content groups close before a sync (Stage 11 1.E).
        super::delivery::service(&app)
            .close_versions(&[PathBuf::from(&space_path)])
            .await;
        let background = background.unwrap_or(false);
        let result = flow::sync(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
            background,
        )
        .await;
        if let Err(error) = &result {
            let what = if background { "background" } else { "explicit" };
            svode_runtime::git::service::warn_sync_failed(what, error);
        }
        if !background {
            super::delivery::service(&app)
                .explicit_sync_finished(Path::new(&space_path))
                .await;
        }
        result
    }

    /// An action that starts sync of the repository of `space_path` in its
    /// rhythm (Stage 11 1.E): `opened` (a Space opened, also at start),
    /// `focused` (the window got focus) or `committed` (a commit landed). With
    /// sync off, focus returns the counters its fetch read.
    async fn git_sync_trigger(
        &self,
        space_path: String,
        trigger: String,
    ) -> Result<Option<GitStatus>, SharedError> {
        let app = self.app.clone();
        use svode_core::git::rhythm::Trigger;
        let trigger = match trigger.as_str() {
            "opened" => Trigger::Opened,
            "focused" => Trigger::Focused,
            "committed" => Trigger::Committed,
            other => {
                return Err(svode_core::git::GitError::General(format!(
                    "unknown sync trigger: {other}"
                ))
                .into());
            }
        };
        super::delivery::service(&app)
            .sync_trigger(Some(self.window_label), Path::new(&space_path), trigger)
            .await
    }

    /// When the repository of `space_path` last synced successfully on this
    /// device, in milliseconds since the Unix epoch.
    async fn git_last_synced(&self, space_path: String) -> Result<Option<u64>, AppError> {
        let app = self.app.clone();
        let state = self.app.state::<GitState>();
        let cli = state.require_cli()?;
        let repository = super::access::resolve_repository(&cli, Path::new(&space_path)).await?;
        Ok(super::delivery::service(&app).last_synced(&repository))
    }

    /// The uncommitted groups of `paths` (relative to `space_path`) with their
    /// facts and repository paths, as «Зафиксировать с агентом» hands them to
    /// an agent (Stage 11 1.G); nothing is staged.
    async fn git_uncommitted_groups(
        &self,
        space_path: String,
        paths: Vec<String>,
    ) -> Result<versions::UncommittedGroups, AppError> {
        let app = self.app.clone();
        let state = self.app.state::<GitState>();
        Ok(versions::uncommitted(
            state.runtime(),
            Path::new(&space_path),
            &paths,
            message_language(&app),
        )
        .await?)
    }

    /// The Git rules for agents (Stage 11 1.D) that «Разрешить с агентом»
    /// puts into its request, in the words of the guide and the Svode skill.
    async fn git_agent_rules(&self) -> Result<&'static str, AppError> {
        Ok(svode_tools::catalog::GIT_RULES)
    }

    /// Close open content groups of automatic versions (Stage 11 1.E): the
    /// group at `left` of the Space the user left, or with no `left` every
    /// group of the given Spaces, when the window loses focus.
    async fn git_close_version_groups(
        &self,
        space_paths: Vec<String>,
        left: Option<String>,
    ) -> Result<(), AppError> {
        let app = self.app.clone();
        let spaces = space_paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        match left {
            Some(left) => {
                let path = normalize_repo_relative(&left, RootMode::Reject)?;
                for space in &spaces {
                    super::delivery::service(&app).leave_page(space, &path)?;
                }
            }
            None => super::delivery::service(&app).close_versions(&spaces).await,
        }
        Ok(())
    }

    /// Publish the shown Spaces that still block the project, then sync it.
    async fn git_publish_spaces(
        &self,
        project_path: String,
        spaces: Vec<String>,
    ) -> Result<flow::SpacesPublication, SharedError> {
        let app = self.app.clone();
        flow::publish_spaces(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&project_path),
            &spaces,
        )
        .await
    }

    async fn git_save_http_credentials(
        &self,
        remote_url: String,
        username: String,
        password: String,
    ) -> Result<(), AppError> {
        let state = self.app.state::<GitState>();
        let cli = state.cli()?;
        Ok(
            svode_core::git::auth::approve_http_credentials(cli, &remote_url, &username, &password)
                .await?,
        )
    }

    async fn git_conflict_files(&self, space_path: String) -> Result<Vec<String>, AppError> {
        let state = self.app.state::<GitState>();
        let path = PathBuf::from(&space_path);
        let repository = super::access::resolve_repository(state.cli()?, &path).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        Ok(sync::conflict_files(state.cli()?, &path).await?)
    }

    /// Size of the conflict markers Git writes for a Page, for the editor's marker
    /// parse. Without Git no attribute can set it, so it is Git's default.
    async fn git_conflict_marker_size(
        &self,
        space_path: String,
        path: String,
    ) -> Result<usize, AppError> {
        let state = self.app.state::<GitState>();
        conflict_marker_size(&state, &space_path, &path).await
    }

    async fn git_resolve_continue(
        &self,
        space_path: String,
        paths: Vec<String>,
    ) -> Result<flow::SyncReport, SharedError> {
        let app = self.app.clone();
        flow::resolve(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
            paths,
        )
        .await
    }

    /// The unresolved paths under `space_path`, relative to it, with their kinds.
    async fn git_conflict_kinds(
        &self,
        space_path: String,
    ) -> Result<Vec<conflict_kind::PathConflict>, AppError> {
        let state = self.app.state::<GitState>();
        let path = PathBuf::from(&space_path);
        let repository = super::access::resolve_repository(state.cli()?, &path).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        Ok(conflict_kind::unresolved_under(state.cli()?, &path).await?)
    }

    /// The conflicted file at `path` (relative to `space_path`) as «Изменения»
    /// resolve it: its kind and, for a text file, its places.
    async fn git_conflict_file(
        &self,
        space_path: String,
        path: String,
    ) -> Result<conflict_file::ConflictFile, AppError> {
        let state = self.app.state::<GitState>();
        let space = PathBuf::from(&space_path);
        let repository = super::access::resolve_repository(state.cli()?, &space).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        Ok(conflict_file::read(state.cli()?, &space, &path).await?)
    }

    /// The conflicted Page at `path` (relative to `space_path`) by its
    /// properties: the frontmatter of its index stages merged key by key and the
    /// text below them merged as text, or why it has no choice by properties.
    async fn git_page_merge(
        &self,
        space_path: String,
        path: String,
    ) -> Result<page_merge::PageMerge, AppError> {
        let state = self.app.state::<GitState>();
        let space = PathBuf::from(&space_path);
        let repository = super::access::resolve_repository(state.cli()?, &space).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        Ok(page_merge::read(state.cli()?, &space, &path).await?)
    }

    /// The conflicted Page at `path` (relative to `space_path`) composed from
    /// the decisions of its disputed properties and the text `body` below them,
    /// or why it does not resolve the path; nothing is written.
    async fn git_compose_page_merge(
        &self,
        space_path: String,
        path: String,
        decisions: BTreeMap<String, page_merge::PropertyDecision>,
        body: String,
    ) -> Result<page_merge::PageMergeResult, AppError> {
        let state = self.app.state::<GitState>();
        let space = PathBuf::from(&space_path);
        let repository = super::access::resolve_repository(state.cli()?, &space).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        Ok(page_merge::compose(state.cli()?, &space, &path, &decisions, &body).await?)
    }

    /// The base of each conflict block of the Page `content` the editor read at
    /// `path` (relative to `space_path`) with conflict markers of `marker_size`,
    /// in the order of the blocks; `None` for a block without one.
    async fn git_page_conflict_bases(
        &self,
        space_path: String,
        path: String,
        content: String,
        marker_size: usize,
    ) -> Result<Vec<Option<String>>, AppError> {
        let state = self.app.state::<GitState>();
        let target = svode_core::page::resolve_page_target(Path::new(&space_path), &path)?;
        Ok(conflict_base::place_bases(
            state.detected(),
            &target.absolute,
            content.as_bytes(),
            marker_size,
        )
        .await?)
    }

    /// Resolve the conflicted file at `path` (relative to `space_path`) by the
    /// person's choice, then continue the merge.
    async fn git_resolve_conflict_file(
        &self,
        space_path: String,
        path: String,
        resolution: conflict_file::FileResolution,
    ) -> Result<flow::SyncReport, SharedError> {
        let app = self.app.clone();
        flow::resolve_file(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
            &path,
            resolution.in_language(message_language(&app)),
        )
        .await
    }

    /// «Слить служебные файлы Svode»: merge the conflicted Svode service files
    /// of the merge in the repository by the rule set (all, or the
    /// repository-relative `paths`), then continue the merge.
    async fn git_merge_service_files(
        &self,
        space_path: String,
        paths: Option<Vec<String>>,
    ) -> Result<flow::SyncReport, SharedError> {
        let app = self.app.clone();
        flow::merge_service_files(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
            paths,
        )
        .await
    }

    async fn git_merge_abort(&self, space_path: String) -> Result<GitStatus, SharedError> {
        let app = self.app.clone();
        flow::abort_merge(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
        )
        .await
    }

    /// «Отменить <операцию>» of the stop «Идёт операция Git»; `expected_head` is
    /// the HEAD of the sequence commits its confirmation listed.
    async fn git_operation_abort(
        &self,
        space_path: String,
        expected_head: Option<String>,
    ) -> Result<GitStatus, SharedError> {
        let app = self.app.clone();
        flow::abort_operation(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
            expected_head,
        )
        .await
    }

    async fn get_space_git_type(
        &self,
        project_path: String,
        space_path: String,
    ) -> Result<SpaceGitType, AppError> {
        let state = self.app.state::<GitState>();
        let project = PathBuf::from(&project_path);
        let space = PathBuf::from(&space_path);
        let cli = state.cli()?;
        Ok(ops::detect_space_git_type(cli, &project, &space).await?)
    }

    async fn git_get_submodule_url(
        &self,
        project_path: String,
        space_folder: String,
    ) -> Result<Option<String>, AppError> {
        let state = self.app.state::<GitState>();
        let project = PathBuf::from(&project_path);
        let cli = state.cli()?;
        Ok(ops::get_submodule_url(cli, &project, &space_folder).await?)
    }

    async fn git_unpushed_commits(
        &self,
        space_path: String,
    ) -> Result<Vec<UnpushedCommit>, AppError> {
        let state = self.app.state::<GitState>();
        let path = PathBuf::from(&space_path);
        let repository = super::access::resolve_repository(state.cli()?, &path).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        Ok(ops::unpushed_commits(state.cli()?, &path).await?)
    }

    async fn git_publish(&self, space_path: String) -> Result<GitStatus, SharedError> {
        let app = self.app.clone();
        flow::push(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
            true,
        )
        .await
    }

    async fn git_get_user_policy(
        &self,
        space_path: String,
        project_path: Option<String>,
    ) -> Result<GitUserPolicy, AppError> {
        let state = self.app.state::<GitState>();
        let space = PathBuf::from(&space_path);
        let config_target =
            resolve_git_user_policy_target(&state, &space, project_path.as_deref()).await?;
        Ok(svode_core::git::policy::read_user_policy(&config_target)?)
    }

    async fn git_set_user_policy(
        &self,
        space_path: String,
        project_path: Option<String>,
        policy: GitUserPolicy,
    ) -> Result<(), AppError> {
        let state = self.app.state::<GitState>();
        let space = PathBuf::from(&space_path);
        let config_target =
            resolve_git_user_policy_target(&state, &space, project_path.as_deref()).await?;
        svode_core::git::policy::write_user_policy(&config_target, &policy)?;
        drop_legacy_shared_git_policy(&config_target);
        Ok(())
    }

    async fn git_publication_status(
        &self,
        space_path: String,
    ) -> Result<Option<flow::PublicationStatus>, SharedError> {
        let app = self.app.clone();
        flow::inspect(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
        )
        .await
    }

    async fn git_retry_parent(
        &self,
        space_path: String,
        expected_head: String,
        expected_parent: String,
        expected_target: String,
    ) -> Result<flow::PublicationStatus, SharedError> {
        let app = self.app.clone();
        flow::retry_parent(
            app.state::<GitState>().runtime(),
            &host(&app),
            Path::new(&space_path),
            &expected_head,
            Path::new(&expected_parent),
            &expected_target,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_remote_reconciliation_preserves_typed_parent_denial() {
        let result = GitTrackedRemoteReconciliation::from_error(AppError::RepositoryAccessDenied {
            repository_id: "repo-parent".to_string(),
            status: "unknown".to_string(),
            reason: "mutation_plan_changed".to_string(),
            blockers: Vec::new(),
        });
        let value = serde_json::to_value(result).unwrap();

        assert_eq!(value["status"], "pending_repository_access");
        assert_eq!(value["repositoryId"], "repo-parent");
        assert_eq!(value["accessStatus"], "unknown");
        assert_eq!(value["accessReason"], "mutation_plan_changed");
        assert!(value.get("message").is_none());
    }

    #[test]
    fn dropping_legacy_shared_git_policy_keeps_unknown_config_keys() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join(".svode")).unwrap();
        std::fs::write(
            temp.path().join(".svode/config.json"),
            r#"{"name":"Project","futureRoot":1,"git":{"autoSync":true},"agent":{"futureAgent":2},"assets":{"strategy":"lfs-future"}}"#,
        )
        .unwrap();

        drop_legacy_shared_git_policy(temp.path());

        let value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join(".svode/config.json")).unwrap(),
        )
        .unwrap();
        assert!(value.get("git").is_none());
        assert_eq!(value["futureRoot"], 1);
        assert_eq!(value["agent"]["futureAgent"], 2);
        assert_eq!(value["assets"]["strategy"], "lfs-future");
    }

    #[tokio::test]
    async fn conflict_marker_size_of_a_page_comes_from_its_repository() {
        let temp = tempfile::tempdir().unwrap();
        let space = temp.path().join("space");
        std::fs::create_dir_all(space.join("docs")).unwrap();
        std::fs::write(space.join("docs/plan.md"), "<<<<<<<<<< HEAD\n").unwrap();
        std::fs::write(
            space.join(".gitattributes"),
            "*.md conflict-marker-size=10\n",
        )
        .unwrap();
        let output = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&space)
            .output()
            .unwrap();
        assert!(output.status.success());
        let space_path = space.to_str().unwrap();

        let size = conflict_marker_size(&GitState::new(), space_path, "docs/plan.md")
            .await
            .unwrap();
        assert_eq!(size, 10);
        // Without Git no attribute can apply.
        let size = conflict_marker_size(&GitState::without_cli(), space_path, "docs/plan.md")
            .await
            .unwrap();
        assert_eq!(size, markers::DEFAULT_MARKER_SIZE);
        // The Page path is resolved like a Page read.
        assert!(
            conflict_marker_size(&GitState::new(), space_path, "../outside.md")
                .await
                .is_err()
        );
        assert!(
            conflict_marker_size(&GitState::new(), space_path, "docs/missing.md")
                .await
                .is_err()
        );
    }
}
