//! Git commands shared by embedded and headless placements.
use super::{
    GitOperations, GitSetRemoteResult, GitTrackedRemoteReconciliation,
    GitTrackedRemoteReconciliationStatus, service::GitService,
};
use crate::error::AppError;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use svode_core::git::policy::GitUserPolicy;
use svode_core::git::{
    self,
    autocommit::SystemCommitKind,
    cli::GitAvailability,
    conflict_base, conflict_file, conflict_kind, flow,
    host::GitHost,
    markers,
    operations::SharedError,
    ops::{self, GitStatus, UnpushedCommit},
    page_merge,
    path::{RootMode, normalize_repo_relative},
    save::save,
    state::GitRuntime,
    sync, versions,
};
use svode_core::storage::config::SpaceGitType;

pub trait GitOperationHost: Sync {
    fn git_service(&self) -> &GitService;
    fn git_client_id(&self) -> &str;
    fn local_git_config_allowed(&self) -> bool;
    fn git_credentials_allowed(&self) -> bool {
        false
    }
    fn git_credential_consumer(&self) -> &str {
        self.git_client_id()
    }
    fn git_credential_identity(&self) -> String {
        self.git_client_id().into()
    }
    fn git_credential_machine(&self) -> String {
        String::new()
    }
    fn require_git_credentials(&self) -> Result<(), AppError> {
        if self.git_credentials_allowed() {
            Ok(())
        } else {
            Err(AppError::RuntimeCapabilityUnavailable)
        }
    }
    /// Embedded placement has no R2 task-local project scope: provide
    /// its exact registered root so a nested project cannot use unrelated
    /// ancestor Git configuration.
    fn git_credential_boundary(&self, _space: &Path) -> Result<Option<PathBuf>, AppError> {
        Ok(None)
    }
    fn require_credential_repository(
        &self,
        space: &str,
        target: &super::credentials::Target,
    ) -> Result<(), AppError> {
        if let Some(boundary) = self.git_credential_boundary(Path::new(space))? {
            let root = boundary
                .canonicalize()
                .map_err(|_| AppError::RuntimeCapabilityUnavailable)?;
            if !target.repo().is_some_and(|repo| repo.starts_with(&root)) {
                return Err(AppError::RuntimeCapabilityUnavailable);
            }
        }
        Ok(())
    }
    fn channel_observer(&self) -> bool {
        false
    }
    fn require_local_git_config(&self) -> Result<(), AppError> {
        if self.local_git_config_allowed() {
            Ok(())
        } else {
            Err(AppError::RuntimeCapabilityUnavailable)
        }
    }
}

fn remote_display(url: String) -> String {
    let mut safe = if git::auth::credentials::contains_url_credentials(&url) {
        git::auth::redact_url_credentials(&url)
    } else {
        url
    };
    if safe.contains("://")
        && let Some(index) = safe.find(['?', '#'])
    {
        safe.truncate(index);
        safe.push_str("?<redacted>");
    }
    safe
}

async fn authorize_remote_reconciliation(
    service: &GitService,
    project: &Path,
) -> Result<(), AppError> {
    git::version_context::admit_mutation_paths(&[project.join(".svode/config.json")]).await?;
    service
        .authorize_repository(project)
        .await
        .map_err(|error| super::access::mutation_error(error, project))
}

async fn resolve_git_user_policy_target(
    state: &GitRuntime,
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

fn drop_legacy_shared_git_policy(config_target: &Path) -> bool {
    if !config_target.join(".svode/config.json").exists() {
        return false;
    }
    match svode_core::space_config::read(config_target) {
        Ok(config) if config.git.is_some() => {
            match svode_core::space_config::write(config_target, &config) {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!("failed to drop legacy shared git policy: {error}");
                    false
                }
            }
        }
        Ok(_) => false,
        Err(error) => {
            tracing::warn!("failed to read shared config for policy migration: {error}");
            false
        }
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
    state: &GitRuntime,
    space_path: &str,
    path: &str,
) -> Result<usize, AppError> {
    let target = svode_core::page::resolve_page_target(Path::new(space_path), path)?;
    let Some(cli) = state.detected() else {
        return Ok(markers::DEFAULT_MARKER_SIZE);
    };
    Ok(markers::marker_size(cli, &target.absolute).await?)
}

/// Update the repo URL for a space in the parent config.
pub fn reconcile_space_url(
    parent_path: &Path,
    space_id: &str,
    actual_url: Option<&str>,
) -> Result<(), AppError> {
    let mut parent_config = svode_core::space_config::read(parent_path)?;
    if let Some(ref mut spaces) = parent_config.spaces {
        if let Some(space_ref) = spaces.iter_mut().find(|s| s.id == space_id) {
            let new_repo = actual_url.map(|u| u.to_string());
            if space_ref.repo != new_repo {
                space_ref.repo = new_repo;
                svode_core::space_config::write(parent_path, &parent_config)?;
            }
        }
    }
    Ok(())
}

impl<T: GitOperationHost + Sync> GitOperations for T {
    async fn git_check_availability(&self) -> Result<GitAvailability, AppError> {
        let state = self.git_service().runtime();
        // The installed CLI whatever its release: this check is how an update of
        // an outdated Git becomes visible.
        match state.installed() {
            Some(cli) => Ok(cli.check_availability().await),
            None => Ok(GitAvailability::missing()),
        }
    }

    async fn git_init_space(&self, space_path: String) -> Result<(), AppError> {
        let state = self.git_service().runtime();
        let path = PathBuf::from(&space_path);
        if path.join(".git").symlink_metadata().is_ok() {
            self.git_service().authorize_repository(&path).await?;
            self.git_service()
                .require_scope_repair(&path, &path)
                .await?;
        }
        let lock = state.get_lock(&path).await;
        let _guard = lock.lock().await;
        ops::init_with_optional_scaffold_commit(
            state.cli()?,
            &path,
            svode_core::git::policy::effective_user_policy(&path).auto_commit_structural,
        )
        .await?;
        drop(_guard);
        self.git_service().repair_project(&path).await;
        Ok(())
    }

    async fn git_get_remote(&self, space_path: String) -> Result<Option<String>, AppError> {
        let state = self.git_service().runtime();
        let path = PathBuf::from(&space_path);
        let repository = svode_core::git::access::resolve_repository(state.cli()?, &path).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        let remote = ops::get_remote(state.cli()?, &path).await?;
        Ok(remote.map(remote_display))
    }

    async fn git_set_remote(
        &self,
        space_path: String,
        url: String,
        project_path: Option<String>,
        space_id: Option<String>,
    ) -> Result<GitSetRemoteResult, AppError> {
        let state = self.git_service().runtime();
        let autocommit = self.git_service().autocommit();
        let path = PathBuf::from(&space_path);
        if git::auth::credentials::contains_url_credentials(&url)
            || (url.contains("://") && url.contains(['?', '#']))
        {
            return Err(AppError::RuntimeCapabilityUnavailable);
        }
        let reconcile_target = project_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .zip(space_id.as_deref())
            .map(|(project, space_id)| (PathBuf::from(project), space_id.to_string()))
            .filter(|(project, _)| project.canonicalize().ok() != path.canonicalize().ok());

        if let Some((project, id)) = &reconcile_target {
            let config = svode_core::space_config::read(project)?;
            let target = config
                .spaces
                .iter()
                .flatten()
                .find(|space| &space.id == id)
                .map(|space| project.join(&space.path));
            if target.and_then(|target| target.canonicalize().ok()) != path.canonicalize().ok() {
                return Err(AppError::PathNotAccessible(
                    "Remote target no longer belongs to this Space".into(),
                ));
            }
        }
        let cli = state.require_cli()?;
        let repository = svode_core::git::access::resolve_repository(state.cli()?, &path).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        ops::set_remote(&cli, &path, &url).await?;
        drop(_guard);
        self.git_service()
            .host_handle()
            .invalidate_repository_access(&cli, &path)
            .await;

        let tracked_reconciliation = if let Some((project, space_id)) = &reconcile_target {
            match authorize_remote_reconciliation(self.git_service(), project).await {
                Ok(_) => match reconcile_space_url(project, space_id, Some(&url)) {
                    Ok(()) => GitTrackedRemoteReconciliation::updated(),
                    Err(error) => GitTrackedRemoteReconciliation::from_error(error),
                },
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
                        PathBuf::from(&proj_path),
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
        flow::push(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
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
        let state = self.git_service().runtime();
        let path = PathBuf::from(&space_path);
        Ok(state.status(&path, remote_counts.unwrap_or(false)).await?)
    }

    async fn git_auto_version(
        &self,
        space_path: String,
    ) -> Result<super::AutoVersionSnapshot, AppError> {
        self.git_service().auto_version(Path::new(&space_path))
    }

    /// The unfinished Git operation that stops sync, shown by the Git sync Dialog.
    async fn git_sync_preflight(
        &self,
        space_path: String,
    ) -> Result<Option<sync::SyncResult>, AppError> {
        let state = self.git_service().runtime();
        Ok(state.sync_preflight(Path::new(&space_path)).await?)
    }

    /// The remote counters of the repository of `space_path`, from a fetch the
    /// sync rhythm limits like the rest of background network (DF-285).
    async fn git_fetch_status(&self, space_path: String) -> Result<GitStatus, SharedError> {
        self.git_service()
            .fetch_status(Path::new(&space_path))
            .await
    }

    async fn git_commit_file(
        &self,
        project_path: Option<String>,
        space_path: String,
        file_path: String,
    ) -> Result<flow::SaveReport, AppError> {
        let state = self.git_service().runtime();
        let autocommit = self.git_service().autocommit();
        let path = PathBuf::from(&space_path);
        let project = project_path
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        if file_path == ".svode/AGENTS.md"
            && let Some(project) = &project
        {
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
            state,
            self.git_service().host_handle().as_ref(),
            project.as_deref(),
            &path,
            Some(normalize_commit_paths(vec![file_path])?),
            self.git_service().language(),
        )
        .await
        .map_err(AppError::from);
        self.git_service().invalidate_actor_space(&path).await;
        result
    }

    async fn git_commit_all(
        &self,
        project_path: Option<String>,
        space_path: String,
    ) -> Result<flow::SaveReport, AppError> {
        let state = self.git_service().runtime();
        let path = PathBuf::from(&space_path);
        let project = project_path
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let result = save(
            state,
            self.git_service().host_handle().as_ref(),
            project.as_deref(),
            &path,
            None,
            self.git_service().language(),
        )
        .await
        .map_err(AppError::from);
        self.git_service().invalidate_actor_space(&path).await;
        result
    }

    async fn git_commit_paths(
        &self,
        project_path: Option<String>,
        space_path: String,
        file_paths: Vec<String>,
    ) -> Result<flow::SaveReport, AppError> {
        let state = self.git_service().runtime();
        let path = PathBuf::from(&space_path);
        let project = project_path
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        let result = save(
            state,
            self.git_service().host_handle().as_ref(),
            project.as_deref(),
            &path,
            Some(normalize_commit_paths(file_paths)?),
            self.git_service().language(),
        )
        .await
        .map_err(AppError::from);
        self.git_service().invalidate_actor_space(&path).await;
        result
    }

    async fn git_sync(
        &self,
        space_path: String,
        background: Option<bool>,
    ) -> Result<flow::SyncReport, SharedError> {
        // Open content groups close before a sync (Stage 11 1.E).
        self.git_service()
            .close_versions(&[PathBuf::from(&space_path)])
            .await;
        let background = background.unwrap_or(false);
        let queued = if !background {
            self.git_service().take_sync_sources(Path::new(&space_path))
        } else {
            Vec::new()
        };
        let result = flow::sync(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
            Path::new(&space_path),
            background,
        )
        .await;
        if let Err(error) = &result {
            let what = if background { "background" } else { "explicit" };
            super::service::warn_sync_failed(what, error);
        }
        if !background {
            self.git_service()
                .finish_explicit_sources(Path::new(&space_path), queued, &result);
            self.git_service()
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
        self.git_service()
            .sync_trigger(Some(self.git_client_id()), Path::new(&space_path), trigger)
            .await
    }

    /// When the repository of `space_path` last synced successfully on this
    /// device, in milliseconds since the Unix epoch.
    async fn git_last_synced(&self, space_path: String) -> Result<Option<u64>, AppError> {
        let state = self.git_service().runtime();
        let cli = state.require_cli()?;
        let repository =
            svode_core::git::access::resolve_repository(&cli, Path::new(&space_path)).await?;
        Ok(self.git_service().last_synced(&repository))
    }

    /// The uncommitted groups of `paths` (relative to `space_path`) with their
    /// facts and repository paths, as «Зафиксировать с агентом» hands them to
    /// an agent (Stage 11 1.G); nothing is staged.
    async fn git_uncommitted_groups(
        &self,
        space_path: String,
        paths: Vec<String>,
    ) -> Result<versions::UncommittedGroups, AppError> {
        let state = self.git_service().runtime();
        Ok(versions::uncommitted(
            state,
            Path::new(&space_path),
            &paths,
            self.git_service().language(),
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
        let spaces = space_paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        match left {
            Some(left) => {
                let path = normalize_repo_relative(&left, RootMode::Reject)?;
                for space in &spaces {
                    self.git_service().leave_page(space, &path)?;
                }
            }
            None => {
                self.git_service().close_versions(&spaces).await;
                if self.channel_observer() {
                    self.git_service().release_client(self.git_client_id());
                }
            }
        }
        Ok(())
    }

    /// Publish the shown Spaces that still block the project, then sync it.
    async fn git_publish_spaces(
        &self,
        project_path: String,
        spaces: Vec<String>,
    ) -> Result<flow::SpacesPublication, SharedError> {
        if !self.local_git_config_allowed() {
            let registered = svode_core::space_config::read(Path::new(&project_path))
                .map_err(|error| git::GitError::General(error.to_string()))?;
            if spaces.iter().any(|path| {
                !registered
                    .spaces
                    .iter()
                    .flatten()
                    .any(|space| &space.path == path)
            }) {
                return Err(
                    git::GitError::PathNotAccessible("Unknown registered Space".into()).into(),
                );
            }
        }
        flow::publish_spaces(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
            Path::new(&project_path),
            &spaces,
        )
        .await
    }

    async fn git_credential_plan_repository(
        &self,
        space_path: String,
        remote_url: String,
    ) -> Result<super::credentials::Plan, AppError> {
        self.require_git_credentials()?;
        let service = self.git_service();
        let cli = service.runtime().cli()?;
        let target = super::credentials::repository_target(cli, &space_path, &remote_url).await?;
        self.require_credential_repository(&space_path, &target)?;
        service
            .credentials()
            .plan(
                cli,
                self.git_credential_consumer(),
                &self.git_credential_identity(),
                self.git_credential_machine(),
                target,
            )
            .await
    }
    async fn git_credential_save_repository(
        &self,
        space_path: String,
        remote_url: String,
        plan_id: String,
        username: String,
        password: String,
    ) -> Result<(), AppError> {
        self.require_git_credentials()?;
        let service = self.git_service();
        let cli = service.runtime().cli()?;
        let target = super::credentials::repository_target(cli, &space_path, &remote_url).await?;
        self.require_credential_repository(&space_path, &target)?;
        service
            .credentials()
            .save(
                cli,
                self.git_credential_consumer(),
                &self.git_credential_identity(),
                target,
                &plan_id,
                &username,
                &password,
            )
            .await
    }
    async fn git_credential_plan_child(
        &self,
        project_path: String,
        target_path: String,
        git_type: String,
        remote_url: String,
    ) -> Result<super::credentials::Plan, AppError> {
        self.require_git_credentials()?;
        let service = self.git_service();
        let cli = service.runtime().cli()?;
        let target = super::credentials::child_clone_target(
            &project_path,
            &target_path,
            &git_type,
            &remote_url,
        )?;
        service
            .credentials()
            .plan(
                cli,
                self.git_credential_consumer(),
                &self.git_credential_identity(),
                self.git_credential_machine(),
                target,
            )
            .await
    }
    async fn git_credential_save_child(
        &self,
        project_path: String,
        target_path: String,
        git_type: String,
        remote_url: String,
        plan_id: String,
        username: String,
        password: String,
    ) -> Result<(), AppError> {
        self.require_git_credentials()?;
        let service = self.git_service();
        let cli = service.runtime().cli()?;
        let target = super::credentials::child_clone_target(
            &project_path,
            &target_path,
            &git_type,
            &remote_url,
        )?;
        service
            .credentials()
            .save(
                cli,
                self.git_credential_consumer(),
                &self.git_credential_identity(),
                target,
                &plan_id,
                &username,
                &password,
            )
            .await
    }

    async fn git_credential_check_repository(
        &self,
        space_path: String,
        remote_url: String,
        plan_id: String,
    ) -> Result<super::credentials::SaveOutcome, AppError> {
        self.require_git_credentials()?;
        let service = self.git_service();
        let cli = service.runtime().cli()?;
        let target = super::credentials::repository_target(cli, &space_path, &remote_url).await?;
        self.require_credential_repository(&space_path, &target)?;
        service
            .credentials()
            .check(cli, &self.git_credential_identity(), target, &plan_id)
            .await
    }
    async fn git_credential_check_child(
        &self,
        project_path: String,
        target_path: String,
        git_type: String,
        remote_url: String,
        plan_id: String,
    ) -> Result<super::credentials::SaveOutcome, AppError> {
        self.require_git_credentials()?;
        let service = self.git_service();
        let cli = service.runtime().cli()?;
        let target = super::credentials::child_clone_target(
            &project_path,
            &target_path,
            &git_type,
            &remote_url,
        )?;
        service
            .credentials()
            .check(cli, &self.git_credential_identity(), target, &plan_id)
            .await
    }

    async fn git_conflict_files(&self, space_path: String) -> Result<Vec<String>, AppError> {
        let state = self.git_service().runtime();
        let path = PathBuf::from(&space_path);
        let repository = svode_core::git::access::resolve_repository(state.cli()?, &path).await?;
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
        let state = self.git_service().runtime();
        conflict_marker_size(&state, &space_path, &path).await
    }

    async fn git_resolve_continue(
        &self,
        space_path: String,
        paths: Vec<String>,
    ) -> Result<flow::SyncReport, SharedError> {
        flow::resolve(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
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
        let state = self.git_service().runtime();
        let path = PathBuf::from(&space_path);
        let repository = svode_core::git::access::resolve_repository(state.cli()?, &path).await?;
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
        let state = self.git_service().runtime();
        let space = PathBuf::from(&space_path);
        let repository = svode_core::git::access::resolve_repository(state.cli()?, &space).await?;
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
        let state = self.git_service().runtime();
        let space = PathBuf::from(&space_path);
        let repository = svode_core::git::access::resolve_repository(state.cli()?, &space).await?;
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
        let state = self.git_service().runtime();
        let space = PathBuf::from(&space_path);
        let repository = svode_core::git::access::resolve_repository(state.cli()?, &space).await?;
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
        let state = self.git_service().runtime();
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
        flow::resolve_file(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
            Path::new(&space_path),
            &path,
            resolution.in_language(self.git_service().language()),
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
        flow::merge_service_files(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
            Path::new(&space_path),
            paths,
        )
        .await
    }

    async fn git_merge_abort(&self, space_path: String) -> Result<GitStatus, SharedError> {
        flow::abort_merge(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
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
        flow::abort_operation(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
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
        let state = self.git_service().runtime();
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
        let state = self.git_service().runtime();
        let project = PathBuf::from(&project_path);
        if !self.local_git_config_allowed() {
            let relative = normalize_repo_relative(&space_folder, RootMode::Reject)?;
            let registered = svode_core::space_config::read(&project)?;
            if relative != space_folder
                || !registered
                    .spaces
                    .iter()
                    .flatten()
                    .any(|space| space.path == relative)
            {
                return Err(AppError::PathNotAccessible(
                    "Unknown registered Space".into(),
                ));
            }
        }
        let cli = state.cli()?;
        let url = ops::get_submodule_url(cli, &project, &space_folder).await?;
        Ok(if self.local_git_config_allowed() {
            url
        } else {
            url.map(remote_display)
        })
    }

    async fn git_unpushed_commits(
        &self,
        space_path: String,
    ) -> Result<Vec<UnpushedCommit>, AppError> {
        let state = self.git_service().runtime();
        let path = PathBuf::from(&space_path);
        let repository = svode_core::git::access::resolve_repository(state.cli()?, &path).await?;
        let lock = state.get_lock(&repository).await;
        let _guard = lock.lock().await;
        Ok(ops::unpushed_commits(state.cli()?, &path).await?)
    }

    async fn git_publish(&self, space_path: String) -> Result<GitStatus, SharedError> {
        flow::push(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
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
        let state = self.git_service().runtime();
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
        let state = self.git_service().runtime();
        let space = PathBuf::from(&space_path);
        let config_target =
            resolve_git_user_policy_target(&state, &space, project_path.as_deref()).await?;
        let legacy =
            svode_core::space_config::read(&config_target).is_ok_and(|config| config.git.is_some());
        let legacy_repo = legacy
            .then(|| git::access::local_repository_root(&config_target).ok())
            .flatten();
        if legacy_repo.is_some() {
            let portable = config_target.join(".svode/config.json");
            git::version_context::admit_mutation_paths(std::slice::from_ref(&portable)).await?;
            self.git_service()
                .authorize_repository(&config_target)
                .await?;
        }
        svode_core::git::policy::write_user_policy(&config_target, &policy)?;
        if legacy
            && drop_legacy_shared_git_policy(&config_target)
            && let Some(repo) = legacy_repo
        {
            let path = git::path::repo_relative_from_base(
                &repo,
                &config_target.join(".svode/config.json"),
                RootMode::Reject,
            )?;
            state.record_pending_system(&config_target, &repo, &[path]);
        }
        Ok(())
    }

    async fn git_publication_status(
        &self,
        space_path: String,
    ) -> Result<Option<flow::PublicationStatus>, SharedError> {
        flow::inspect(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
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
        flow::retry_parent(
            self.git_service().runtime(),
            &self.git_service().host_handle(),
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

        let size = conflict_marker_size(&GitRuntime::new(), space_path, "docs/plan.md")
            .await
            .unwrap();
        assert_eq!(size, 10);
        // Without Git no attribute can apply.
        let size = conflict_marker_size(&GitRuntime::without_cli(), space_path, "docs/plan.md")
            .await
            .unwrap();
        assert_eq!(size, markers::DEFAULT_MARKER_SIZE);
        // The Page path is resolved like a Page read.
        assert!(
            conflict_marker_size(&GitRuntime::new(), space_path, "../outside.md")
                .await
                .is_err()
        );
        assert!(
            conflict_marker_size(&GitRuntime::new(), space_path, "docs/missing.md")
                .await
                .is_err()
        );
    }
}
