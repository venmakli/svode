//! Project/Space operations shared by embedded and standalone runtime placements.

use std::path::{Path, PathBuf};
use svode_core::git::autocommit::SystemCommitKind;
use svode_core::git::path::{RootMode, normalize_space_folder, repo_relative_from_base};
use svode_core::git::state::GitRuntime;
use svode_core::git::{local_repair, ops};
use svode_core::index::resolver::SpaceStatus;
use svode_core::project::scaffold::{self, Storage};
use svode_core::project::space as space_create;
use svode_core::space_config::{self, SpaceConfig, Unreadable};
use svode_core::storage::{config::SpaceGitType, lfs::LfsState};
use svode_core::system_path;

use crate::Address;
use crate::error::AppError;
use crate::pages::operations_host::PageHost;
use crate::project_runtime::ProjectHost;
use crate::projects::{LocalPath, PathKind, SpaceInfo};
use crate::registry::operations;
use crate::stream::Stream;
use crate::watcher::WatchHost;

operations! {
    capability Spaces;
    trait SpaceOperations {
        ReorderSpaces => reorder_spaces(project_path: String, ordered_space_ids: Vec<String>)
          -> Vec<SpaceInfo>, AppError; Project, Change; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        CreateSpace => create_space(parent_path: String, name: String, icon: String, folder_name: String, git_type: SpaceGitType)
          -> SpaceInfo, AppError; Project, Create; |p| Address::Project(&p.parent_path);
          @channel ["parentPath" => project_path];
        DeleteSpace => delete_space(parent_path: String, space_id: String, delete_files: Option<bool>)
          -> (), AppError; Project, Change; |p| Address::Project(&p.parent_path);
          @channel ["parentPath" => project_path];
        RegisterClonedSpace => register_cloned_space(parent_path: String, folder_name: String, fallback_name: String, fallback_icon: String, url: String, git_type: String)
          -> SpaceInfo, AppError; Project, Create; |p| Address::Project(&p.parent_path);
          @channel ["parentPath" => project_path];
        EnsureSpaceScaffold => ensure_space_scaffold(project_path: String, space_path: String)
          -> (), AppError; Space, Change; |p| Address::SpaceConfig { space: &p.space_path, project: Some(&p.project_path) };
          @channel ["spacePath" => space_path, "projectPath" => project_path];
        SaveSpaceConfig => save_space_config(space_path: String, config_data: SpaceConfig, project_path: Option<String>)
          -> (), AppError; Space, Change; |p| Address::SpaceConfig { space: &p.space_path, project: p.project_path.as_deref() };
          @channel ["spacePath" => space_path, "projectPath" => project_path];
        CloneMissingSpace => clone_missing_space(project_path: String, space_id: String, progress_id: Option<String>)
          -> (), AppError; Project, Create; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        RemoveMissingSpace => remove_missing_space(project_path: String, space_id: String)
          -> (), AppError; Project, Change; |p| Address::Project(&p.project_path);
          @channel ["projectPath" => project_path];
        ProjectPathExists => project_path_exists(project_path: String, path: String)
          -> bool, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @relative ["path"];
          @channel ["projectPath" => project_path];
        ProjectPathKind => project_path_kind(project_path: String, path: String)
          -> Option<LocalPath>, AppError; Project, Read; |p| Address::Project(&p.project_path);
          @relative ["path"];
          @channel ["projectPath" => project_path];
        GitCloneSpace => git_clone_space(url: String, target_path: String, project_path: String, git_type: String, progress_id: Option<String>)
          -> (), AppError; Project, Create; |p| Address::Project(&p.project_path);
          @relative ["targetPath"];
          @channel ["projectPath" => project_path];
        }
}

pub trait SpaceHost: PageHost + crate::git::operations_host::GitOperationHost + Sync {
    fn space_git_runtime(&self) -> &GitRuntime;
    fn clone_progress(&self, id: Option<&str>, project: &str) -> Result<Option<Stream>, AppError>;
    fn download_materialized_space(
        &self,
        project: &Path,
        id: &str,
    ) -> impl std::future::Future<Output = ()> + Send;
}

async fn reconcile_spaces(host: &impl WatchHost, project: &Path) {
    if let Err(error) = host
        .project_runtime()
        .reconcile_spaces(host, project, false)
        .await
    {
        tracing::warn!("spaces reconciliation after a space operation failed: {error}");
    }
}

/// One actual Space creator and topology transaction for UI and tools.
pub async fn create_space<E>(
    host: &impl WatchHost,
    runtime: &GitRuntime,
    autocommit: &svode_core::git::autocommit::AutocommitService,
    request: space_create::SpaceCreate,
    versioning: space_create::CreationVersioning,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))] ephemeral: Option<
        &crate::project_runtime::PreparedLocalMcpClaim,
    >,
    check_origin: impl std::future::Future<Output = Result<(), E>> + Send,
) -> Result<space_create::SpaceCreated, E>
where
    E: From<AppError> + From<svode_core::project::ProjectError>,
{
    let git = host
        .git()
        .ok_or_else(|| AppError::General("Git service unavailable".into()))?;
    let parent = request.project.clone();
    let created = create_space_checked(
        host.project_runtime(),
        runtime,
        git,
        request,
        versioning,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        ephemeral,
        check_origin,
    )
    .await?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if ephemeral.is_some() {
        return Ok(created);
    }
    reconcile_spaces(host, &parent).await;
    if versioning == space_create::CreationVersioning::ProjectPolicy {
        git.commit_space_creations(autocommit, &parent).await;
    }
    Ok(created)
}

/// The short owner has no watchers or autocommit service.
pub(crate) async fn create_space_checked<E>(
    projects: &crate::project_runtime::ProjectRuntime,
    runtime: &GitRuntime,
    git: &dyn svode_core::git::host::GitHost,
    request: space_create::SpaceCreate,
    versioning: space_create::CreationVersioning,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))] ephemeral: Option<
        &crate::project_runtime::PreparedLocalMcpClaim,
    >,
    check_origin: impl std::future::Future<Output = Result<(), E>> + Send,
) -> Result<space_create::SpaceCreated, E>
where
    E: From<AppError> + From<svode_core::project::ProjectError>,
{
    let parent = request.project.clone();
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let topology = projects
        .begin_protected_topology_for(&parent, ephemeral)
        .await?;
    // The managed caller may have expired while short readers drained.
    // The same topology owner then refuses before the core creator writes.
    check_origin.await?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let recheck = || {
        topology
            .as_ref()
            .is_none_or(|change| change.space_creation_current(ephemeral))
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let recheck = || true;
    let created =
        space_create::create_with_versioning(runtime, git, request, versioning, &recheck).await?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(mut change) = topology {
        // The core writer already persisted the registration. A failed
        // physical readback cannot be reported as a pre-write refusal.
        let published = if let Some(claim) = ephemeral {
            change.finish_ephemeral_space(claim, &created)
        } else {
            change.created_space(
                &created.id,
                &created.path,
                created.created_directory.clone(),
            );
            change.finish().await
        };
        published.map_err(|error| {
            tracing::warn!(%error, "Could not confirm Space publication");
            AppError::SpaceCreationUnconfirmed
        })?;
    }
    Ok(created)
}

async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| AppError::General(format!("Background task failed: {error}")))?
}

impl<T: SpaceHost> SpaceOperations for T {
    async fn reorder_spaces(
        &self,
        project_path: String,
        ordered_space_ids: Vec<String>,
    ) -> Result<Vec<SpaceInfo>, AppError> {
        let autocommit = self.page_autocommit();
        let parent = PathBuf::from(&project_path);
        self.authorize_mutation(&parent).await?;
        let outcome = svode_core::git::access::scope_authorized_mutation_paths(
            vec![parent.clone()],
            async {
                Ok::<_, AppError>(svode_core::structure::reorder_child_spaces(
                    &parent,
                    ordered_space_ids,
                )?)
            },
            AppError::from,
        )
        .await?;

        if outcome.changed {
            self.watch_host()
                .publish(crate::signals::ProjectSignal::SpaceListChanged {
                    project_path: system_path::user_facing_path(&parent),
                });
            if let Err(e) = autocommit
                .commit_system_now(
                    parent.clone(),
                    parent.clone(),
                    SystemCommitKind::ReorderSpaces,
                )
                .await
            {
                tracing::warn!("commit reorder spaces failed: {e}");
            }
        }

        crate::project_details::list_spaces(&parent)
    }
    async fn create_space(
        &self,
        parent_path: String,
        name: String,
        icon: String,
        folder_name: String,
        git_type: SpaceGitType,
    ) -> Result<SpaceInfo, AppError> {
        let host = self.watch_host();
        let created = create_space::<AppError>(
            &host,
            self.space_git_runtime(),
            self.page_autocommit(),
            space_create::SpaceCreate {
                project: PathBuf::from(&parent_path),
                name,
                folder: folder_name,
                git_type,
                icon: Some(icon),
                description: None,
            },
            space_create::CreationVersioning::ProjectPolicy,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            None,
            async { Ok(()) },
        )
        .await?;
        let config = SpaceConfig {
            icon: created.icon,
            description: created.description,
            ..SpaceConfig::named(&created.name)
        };
        Ok(ready_space_info(
            created.id,
            config,
            None,
            &created.path,
            &created.folder,
        ))
    }
    async fn delete_space(
        &self,
        parent_path: String,
        space_id: String,
        delete_files: Option<bool>,
    ) -> Result<(), AppError> {
        let host = self.watch_host();
        let git = host
            .git()
            .ok_or_else(|| AppError::General("Git service unavailable".into()))?;
        let git_state = self.space_git_runtime();

        let parent = Path::new(&parent_path);
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let mut topology = host
            .project_runtime()
            .begin_protected_topology(parent)
            .await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(change) = topology.as_mut() {
            change.expect_space(&space_id);
        }
        let delete_files = delete_files.unwrap_or(false);

        // Look up folder name + detect git type before deletion so we know which
        // commit message to use in the root repo.
        let (folder_name, git_type) = {
            let parent_cfg = space_config::read(parent)?;
            let folder = parent_cfg
                .spaces
                .as_ref()
                .and_then(|spaces| spaces.iter().find(|s| s.id == space_id))
                .map(|s| s.path.clone());
            let Some(folder) = folder else {
                // Nothing to delete — still call through to remove the registry entry.
                let paths = vec![parent.join(".svode/config.json")];
                svode_core::git::version_context::admit_mutation_paths(&paths).await?;
                self.authorize_mutation(parent).await?;
                git.repair_scope_best_effort(parent, parent).await;
                svode_core::git::access::scope_authorized_mutation_paths(
                    paths.clone(),
                    async {
                        Ok::<_, AppError>(space_create::delete(parent, &space_id, delete_files)?)
                    },
                    AppError::from,
                )
                .await?;
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                if let Some(change) = topology {
                    change.finish().await?;
                }
                self.page_autocommit()
                    .commit_structural_paths_now(parent, paths, "Remove space reference")
                    .await?;
                return Ok(());
            };
            let folder = normalize_space_folder(&folder)?;
            let space_dir = svode_core::git::path::contained_file(parent, &folder)?;
            let gt = if let Some(cli) = git_state.detected() {
                match ops::detect_space_git_type(cli, parent, &space_dir).await {
                    Ok(gt) => gt,
                    Err(_) => SpaceGitType::Inline,
                }
            } else {
                SpaceGitType::Inline
            };
            (folder, gt)
        };

        let mut paths = vec![parent.join(".svode/config.json"), parent.join(".gitignore")];
        if delete_files {
            // Include the removed folder's physical repository before it
            // disappears; its parent pointer is a derived claim.
            paths.push(parent.join(&folder_name));
        }
        svode_core::git::version_context::admit_mutation_paths(&paths).await?;
        self.authorize_mutation(parent).await?;
        git.repair_scope_best_effort(parent, parent).await;
        if delete_files && !matches!(git_type, SpaceGitType::Inline) {
            self.authorize_mutation(&parent.join(&folder_name)).await?;
        }

        svode_core::git::access::scope_authorized_mutation_paths(
            paths.clone(),
            async { Ok::<_, AppError>(space_create::delete(parent, &space_id, delete_files)?) },
            AppError::from,
        )
        .await?;

        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(change) = topology {
            change.finish().await?;
        }
        let type_label = match git_type {
            SpaceGitType::Inline => "inline",
            SpaceGitType::Independent => "independent",
            SpaceGitType::Submodule => "submodule",
        };
        let message = format!("Remove {} space {}", type_label, folder_name);

        self.page_autocommit()
            .commit_structural_paths_now(parent, paths, &message)
            .await?;

        reconcile_spaces(&host, parent).await;

        Ok(())
    }
    async fn register_cloned_space(
        &self,
        parent_path: String,
        folder_name: String,
        fallback_name: String,
        fallback_icon: String,
        url: String,
        git_type: String,
    ) -> Result<SpaceInfo, AppError> {
        let host = self.watch_host();
        let git = host
            .git()
            .ok_or_else(|| AppError::General("Git service unavailable".into()))?;
        let autocommit = self.page_autocommit();

        let path = Path::new(&parent_path);
        self.authorize_mutation(path).await?;
        let folder_name = normalize_space_folder(&folder_name)?;
        let repo = if git_type == "independent" {
            Some(url)
        } else {
            None
        };

        let space_dir = svode_core::git::path::contained_file(path, &folder_name)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let topology = host
            .project_runtime()
            .begin_protected_topology(path)
            .await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(change) = &topology {
            change.require_existing_space(&space_dir)?;
        }
        let svode_existed_before = space_dir.join(".svode").join("config.json").exists();
        let readme_existed_before = space_dir.join("README.md").exists();

        if space_dir.join(".git").symlink_metadata().is_ok() {
            svode_core::git::version_context::admit_repositories([space_dir.clone()]).await?;
        }
        let already_registered = space_config::read(path)?
            .spaces
            .iter()
            .flatten()
            .any(|space| space.path == folder_name);
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let existing = if let Some(change) = &topology
            && !already_registered
        {
            Some(change.verify_existing_space(&space_dir)?)
        } else {
            None
        };
        let connected =
            scaffold::connect_child(path, &folder_name, &fallback_name, &fallback_icon, repo)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(mut change) = topology {
            if let Some(existing) = existing {
                change.bind_verified_space(&connected.id, existing);
            } else {
                change.expect_space(&connected.id);
            }
            change.finish().await?;
        }
        let creation_kind = if git_type == "independent" {
            SpaceGitType::Independent
        } else {
            SpaceGitType::Submodule
        };
        if !already_registered {
            self.space_git_runtime().record_space_creation(
                path,
                &connected.id,
                creation_kind,
                &folder_name,
            );
        }
        let info = ready_space_info(
            connected.id,
            connected.opened.config,
            connected.opened.config_unreadable,
            &space_dir,
            &folder_name,
        );

        git.repair_project(path).await;
        git.repair_scope_best_effort(path, &space_dir).await;

        if !svode_existed_before || !readme_existed_before {
            let commit_result = if !svode_existed_before && readme_existed_before {
                autocommit
                    .commit_scaffold(PathBuf::from(&parent_path), space_dir.clone())
                    .await
            } else if !svode_existed_before {
                autocommit
                    .commit_scaffold_with_readme(PathBuf::from(&parent_path), space_dir.clone())
                    .await
            } else {
                autocommit
                    .commit_scope_readme(PathBuf::from(&parent_path), space_dir.clone())
                    .await
            };
            if let Err(e) = commit_result {
                tracing::warn!("commit_scaffold failed after register_cloned_space: {e}");
            }
        }

        reconcile_spaces(&host, path).await;
        // The end of `git_clone_space`: the clone keeps LFS pointers
        // (`GIT_LFS_SKIP_SMUDGE=1`); their content downloads in the background
        // once the Space is known (DF-368 R1).
        self.download_materialized_space(path, &info.id).await;

        Ok(info)
    }
    async fn ensure_space_scaffold(
        &self,
        project_path: String,
        space_path: String,
    ) -> Result<(), AppError> {
        let host = self.watch_host();
        let git = host
            .git()
            .ok_or_else(|| AppError::General("Git service unavailable".into()))?;
        let autocommit = self.page_autocommit();
        let path = Path::new(&space_path);
        if !path.is_dir() {
            return Err(AppError::PathNotAccessible(space_path));
        }
        self.authorize_mutation(path).await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let mut topology = host
            .project_runtime()
            .begin_protected_topology(Path::new(&project_path))
            .await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(change) = topology.as_mut() {
            change.expect_scaffold(path)?;
        }

        let svode_existed_before = path.join(".svode").join("config.json").exists();
        let readme_existed_before = path.join("README.md").exists();
        let fallback_name = scaffold::folder_name(path);
        if svode_existed_before {
            scaffold::ensure_scope_readme(path, &fallback_name)?;
        } else {
            scaffold::scaffold(path, &fallback_name, "", "", Storage::of_folder(path))?;
        }

        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(change) = topology {
            change.finish().await?;
        }
        git.repair_project(Path::new(&project_path)).await;
        git.repair_scope_best_effort(Path::new(&project_path), path)
            .await;

        if !svode_existed_before || !readme_existed_before {
            let commit_result = if !svode_existed_before && readme_existed_before {
                autocommit
                    .commit_scaffold(PathBuf::from(project_path), path.to_path_buf())
                    .await
            } else if !svode_existed_before {
                autocommit
                    .commit_scaffold_with_readme(PathBuf::from(project_path), path.to_path_buf())
                    .await
            } else {
                autocommit
                    .commit_scope_readme(PathBuf::from(project_path), path.to_path_buf())
                    .await
            };
            if let Err(e) = commit_result {
                tracing::warn!("commit_scaffold failed in ensure_space_scaffold: {e}");
            }
        }

        Ok(())
    }
    async fn save_space_config(
        &self,
        space_path: String,
        config_data: SpaceConfig,
        project_path: Option<String>,
    ) -> Result<(), AppError> {
        let autocommit = self.page_autocommit();
        let path = Path::new(&space_path);
        self.authorize_mutation(path).await?;
        let host = self.watch_host();
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let topology = if let Some(root) = host
            .project_runtime()
            .project_for_path(path)
            .or_else(|| project_path.as_deref().map(PathBuf::from))
        {
            let mut topology = host
                .project_runtime()
                .begin_protected_topology(&root)
                .await?;
            if let Some(change) = topology.as_mut() {
                if root.canonicalize()? == path.canonicalize()? {
                    change.check_space_config(&config_data)?;
                } else {
                    change.expect_scaffold(path)?;
                }
            }
            topology
        } else {
            None
        };
        space_config::write(path, &config_data)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(change) = topology {
            change.finish().await?;
        }
        if let Some(root) = host.project_runtime().project_for_path(path) {
            if Path::new(&system_path::user_facing_path(&root)) == path {
                reconcile_spaces(&host, &root).await;
            }
            host.publish(crate::signals::ProjectSignal::SpaceListChanged {
                project_path: system_path::user_facing_path(&root),
            });
        }
        if let Some(proj) = project_path.filter(|p| !p.is_empty()) {
            if let Err(e) = autocommit
                .commit_system_now(
                    PathBuf::from(proj),
                    PathBuf::from(&space_path),
                    SystemCommitKind::SpaceConfig,
                )
                .await
            {
                tracing::warn!("commit_system_now (SpaceConfig) failed: {e}");
            }
        }
        Ok(())
    }
    async fn clone_missing_space(
        &self,
        project_path: String,
        space_id: String,
        progress_id: Option<String>,
    ) -> Result<(), AppError> {
        let progress = self.clone_progress(progress_id.as_deref(), &project_path)?;
        let host = self.watch_host();
        let git = host
            .git()
            .ok_or_else(|| AppError::General("Git service unavailable".into()))?;
        let git_state = self.space_git_runtime();
        let autocommit = self.page_autocommit();

        let parent = PathBuf::from(&project_path);
        let root_mutation_allowed = self.authorize_mutation(&parent).await.is_ok();
        let parent_config = space_config::read(&parent)?;
        let space_ref = parent_config
            .spaces
            .as_ref()
            .and_then(|spaces| spaces.iter().find(|s| s.id == space_id))
            .ok_or_else(|| AppError::SpaceNotFound(space_id.clone()))?
            .clone();

        let folder = normalize_space_folder(&space_ref.path)?;
        let space_dir = svode_core::git::path::contained_file(&parent, &folder)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let mut topology = host
            .project_runtime()
            .begin_protected_topology(&parent)
            .await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(change) = topology.as_mut() {
            change.expect_space(&space_id);
            if space_ref.repo.is_some() {
                change.reserve_child(&space_dir)?;
            }
        }

        if let Some(url) = &space_ref.repo {
            // Independent: clone + gitignore
            let cli = git_state.require_cli()?;
            let lock = git_state.get_lock(&space_dir).await;
            let _guard = lock.lock().await;
            crate::git::clone::clone_with_progress(
                &cli,
                progress.as_ref(),
                url,
                &space_dir,
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                topology.as_ref().and_then(|change| change.reserved_child()),
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                None,
            )
            .await?;
            if let Err(e) = ops::copy_local_identity(&cli, &parent, &space_dir).await {
                tracing::warn!("copy_local_identity failed after clone: {e}");
            }
            if root_mutation_allowed
                && git.repair_scope(&parent, &parent).await? != local_repair::RepairOutcome::Skipped
            {
                ops::add_independent_gitignore(&parent, &space_ref.path)?;
                git_state.record_pending_system(&parent, &parent, &[".gitignore".into()]);
            } else {
                tracing::warn!(
                    "clone_missing_space: skipped root .gitignore update because repository access is not writable"
                );
            }
        } else {
            let cli = git_state.require_cli()?;
            let space_lock = git_state.get_lock(&space_dir).await;
            let _space_guard = space_lock.lock().await;
            let root_lock = git_state.get_lock(&parent).await;
            let _root_guard = root_lock.lock().await;
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            if let Some(change) = topology.as_mut() {
                change
                    .reserve_missing_gitlink(&cli, &space_id, &space_dir, &space_ref.path)
                    .await?;
            }
            svode_core::git::branch::materialize_at(
                &cli,
                &parent,
                &space_dir,
                &space_ref.path,
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                topology.as_ref().and_then(|change| change.reserved_child()),
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                None,
            )
            .await?;
            if let Err(e) = ops::copy_local_identity(&cli, &parent, &space_dir).await {
                tracing::warn!("copy_local_identity failed after submodule update: {e}");
            }
        }

        svode_core::git::version_context::admit_repositories([space_dir.clone()]).await?;
        git.repair_scope_best_effort(&parent, &space_dir).await;

        // Scaffold .svode/ and README.md if not present
        let svode_dir = space_dir.join(".svode");
        let svode_existed_before = svode_dir.exists();
        let readme_existed_before = space_dir.join("README.md").exists();
        if svode_existed_before {
            scaffold::ensure_scope_readme(&space_dir, &space_ref.path)?;
        } else {
            scaffold::scaffold(&space_dir, &space_ref.path, "", "", Storage::Own)?;
        }
        if !svode_existed_before || !readme_existed_before {
            let commit_result = if !svode_existed_before && readme_existed_before {
                autocommit
                    .commit_scaffold(parent.clone(), space_dir.clone())
                    .await
            } else if !svode_existed_before {
                autocommit
                    .commit_scaffold_with_readme(parent.clone(), space_dir.clone())
                    .await
            } else {
                autocommit
                    .commit_scope_readme(parent.clone(), space_dir.clone())
                    .await
            };
            if let Err(e) = commit_result {
                tracing::warn!("commit_scaffold failed after clone_missing_space: {e}");
            }
        }

        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(mut change) = topology {
            change.expect_space(&space_id);
            change.finish().await?;
        }
        reconcile_spaces(&host, &parent).await;

        // The clone keeps LFS pointers (`GIT_LFS_SKIP_SMUDGE=1`); their content
        // downloads in the background (DF-368 R1).
        self.download_materialized_space(&parent, &space_id).await;

        Ok(())
    }
    async fn remove_missing_space(
        &self,
        project_path: String,
        space_id: String,
    ) -> Result<(), AppError> {
        let host = self.watch_host();

        let parent = Path::new(&project_path);
        self.authorize_mutation(parent).await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let topology = host
            .project_runtime()
            .begin_protected_topology(parent)
            .await?;
        space_create::remove_missing(parent, &space_id)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(mut change) = topology {
            change.expect_space(&space_id);
            change.finish().await?;
        }
        reconcile_spaces(&host, parent).await;
        Ok(())
    }

    async fn project_path_exists(
        &self,
        project_path: String,
        path: String,
    ) -> Result<bool, AppError> {
        let path = project_probe_path(&project_path, &path)?;
        blocking(move || Ok(path.exists())).await
    }

    async fn project_path_kind(
        &self,
        project_path: String,
        path: String,
    ) -> Result<Option<LocalPath>, AppError> {
        let path = project_probe_path(&project_path, &path)?;
        blocking(move || Ok(local_path_kind(&path))).await
    }
    async fn git_clone_space(
        &self,
        url: String,
        target_path: String,
        project_path: String,
        git_type: String,
        progress_id: Option<String>,
    ) -> Result<(), AppError> {
        let progress = self.clone_progress(progress_id.as_deref(), &project_path)?;
        let state = self.space_git_runtime();
        let autocommit = self.page_autocommit();
        let host = self.watch_host();
        let git = host
            .git()
            .ok_or_else(|| AppError::General("Git service unavailable".into()))?;
        if !crate::project_provisioning::valid_clone_url(&url) {
            return Err(AppError::General("Invalid repository URL".into()));
        }
        ops::validate_clone_url(&url)
            .map_err(|_| AppError::General("Invalid repository URL".into()))?;
        let credential_target = crate::git::credentials::child_clone_target(
            &project_path,
            &target_path,
            &git_type,
            &url,
        )?;
        git.credentials()
            .clear_clone(self.git_credential_consumer(), &credential_target);
        let project_dir = PathBuf::from(&project_path);
        let target = project_probe_path(&project_path, &target_path)?;
        let target_folder = repo_relative_from_base(&project_dir, &target, RootMode::Reject)?;
        let space_folder = svode_core::git::path::normalize_space_folder(&target_folder)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let mut topology = host
            .project_runtime()
            .begin_protected_topology(&project_dir)
            .await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(change) = topology.as_mut() {
            change.reserve_child(&target)?;
        }
        svode_core::git::version_context::admit_repositories([project_dir.clone()]).await?;
        if let Some(parent_dir) = target.parent() {
            std::fs::create_dir_all(parent_dir)?;
        }

        git.require_scope_repair(&project_dir, &project_dir).await?;

        if git_type == "submodule" {
            let cli = state.require_cli()?;
            let child_lock = state.get_lock(&target).await;
            let child_guard = child_lock.lock().await;
            let lock = state.get_lock(&project_dir).await;
            let _guard = lock.lock().await;
            let result = crate::git::clone::submodule_add_with_progress(
                &cli,
                progress.as_ref(),
                &project_dir,
                &url,
                &space_folder,
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                topology.as_ref().and_then(|change| change.reserved_child()),
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                None,
            )
            .await;
            if matches!(&result, Err(AppError::GitAuthRequired(_))) {
                git.credentials()
                    .clone_refused(self.git_credential_consumer(), credential_target.clone());
            }
            result?;
            state.record_pending_system(
                &project_dir,
                &project_dir,
                &[".gitmodules".into(), space_folder.clone()],
            );
            svode_core::git::version_context::admit_repositories([target.clone()]).await?;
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
            git.repair_scope_best_effort(&project_dir, &target).await;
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
            let result = crate::git::clone::clone_with_progress(
                &cli,
                progress.as_ref(),
                &url,
                &target,
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                topology.as_ref().and_then(|change| change.reserved_child()),
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                None,
            )
            .await;
            if matches!(&result, Err(AppError::GitAuthRequired(_))) {
                git.credentials()
                    .clone_refused(self.git_credential_consumer(), credential_target);
            }
            result?;
            ops::add_independent_gitignore(&project_dir, &space_folder)?;
            state.record_pending_system(&project_dir, &project_dir, &[".gitignore".into()]);
            drop(_guard);
            git.repair_scope_best_effort(&project_dir, &target).await;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(change) = topology {
            change.prepare_detached_child().await?;
            change.finish().await?;
        }
        Ok(())
    }
}
pub fn project_probe_path(project: &str, path: &str) -> Result<PathBuf, AppError> {
    use svode_core::git::path::{RootMode, repo_relative_from_base};

    let path = PathBuf::from(path);
    let relative = repo_relative_from_base(Path::new(project), &path, RootMode::Allow)?;
    if relative != "." && Path::new(project).is_dir() {
        svode_core::git::path::contained_file(Path::new(project), &relative)?;
    }
    Ok(path)
}

/// A network share is not a local object (Stage 10 `08` security): its path
/// is not looked at, since even its metadata reaches the server.
pub fn local_path_kind(path: &Path) -> Option<LocalPath> {
    if system_path::is_network_path(&path.to_string_lossy()) {
        return None;
    }
    let metadata = std::fs::metadata(path).ok()?;
    Some(if metadata.is_dir() {
        LocalPath {
            kind: PathKind::Directory,
            readable: std::fs::read_dir(path).is_ok(),
        }
    } else {
        LocalPath {
            kind: PathKind::File,
            readable: std::fs::File::open(path).is_ok(),
        }
    })
}

/// The info of a child space that is ready in its folder now: just created
/// or connected.
fn ready_space_info(
    id: String,
    config: SpaceConfig,
    config_unreadable: Option<Unreadable>,
    space_dir: &Path,
    folder: &str,
) -> SpaceInfo {
    SpaceInfo {
        id,
        name: config.name,
        icon: config.icon,
        description: config.description,
        path: system_path::user_facing_path(space_dir),
        relative_path: Some(folder.to_owned()),
        machine_name: None,
        machine_address: None,
        has_spaces: config.spaces.as_ref().is_some_and(|s| !s.is_empty()),
        has_schema: svode_core::content_tree::has_direct_schema(space_dir),
        has_app: svode_core::apps::manifest::has_direct_app_manifest(space_dir),
        last_opened: None,
        status: SpaceStatus::Ready,
        lfs_state: LfsState::NotApplicable,
        project_restriction: None,
        config_unreadable,
    }
}

/// Per connection, a bounded progress reservation is opened before the clone
/// request. Only that host/project scope and call can consume it. Progress is ephemeral
/// and each update is a complete snapshot; a slow client does not queue Git I/O.
#[derive(Default)]
pub struct CloneProgressStreams {
    pending: std::sync::Mutex<
        std::collections::HashMap<
            (Option<String>, String),
            tokio::sync::watch::Sender<serde_json::Value>,
        >,
    >,
}

impl CloneProgressStreams {
    pub fn open(
        &self,
        target: &crate::channel::ResolvedAddress,
        query: &crate::channel::StreamQuery,
    ) -> Result<crate::channel::StreamSource, crate::RuntimeError> {
        use crate::RuntimeError;
        use crate::channel::{PositionedItem, ResolvedAddress, StreamQuery, StreamSource};
        let StreamQuery::Positioned {
            object,
            after: None,
        } = query
        else {
            return Err(RuntimeError::AddressDenied);
        };
        if uuid::Uuid::parse_str(object).is_err() {
            return Err(RuntimeError::AddressDenied);
        }
        let project = match target {
            ResolvedAddress::Host => None,
            ResolvedAddress::Project(project) => Some(
                project
                    .to_str()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned(),
            ),
            _ => return Err(RuntimeError::AddressDenied),
        };
        let key = (project, object.clone());
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|_, sender| sender.receiver_count() != 0);
        if pending.len() >= 8 || pending.contains_key(&key) {
            return Err(RuntimeError::TransportBusy);
        }
        let (sender, receiver) = tokio::sync::watch::channel(serde_json::Value::Null);
        pending.insert(key, sender);
        let items = futures_util::stream::unfold(
            (receiver, 0_u64, true),
            |(mut receiver, position, first)| async move {
                if !first && receiver.changed().await.is_err() {
                    return None;
                }
                let value = receiver.borrow_and_update().clone();
                Some((
                    PositionedItem::Snapshot { position, value },
                    (receiver, position + 1, false),
                ))
            },
        );
        Ok(StreamSource::positioned(items))
    }

    pub fn take(&self, id: Option<&str>, project: &str) -> Result<Option<Stream>, AppError> {
        self.take_scoped(id, Some(project))
    }

    pub fn take_host(&self, id: Option<&str>) -> Result<Option<Stream>, AppError> {
        self.take_scoped(id, None)
    }

    fn take_scoped(
        &self,
        id: Option<&str>,
        project: Option<&str>,
    ) -> Result<Option<Stream>, AppError> {
        let Some(id) = id else {
            return Ok(None);
        };
        let sender = self
            .pending
            .lock()
            .unwrap()
            .remove(&(project.map(str::to_owned), id.to_owned()))
            .ok_or_else(|| {
                AppError::General("Clone progress was not reserved for this call".into())
            })?;
        Ok(Some(Stream::new(move |value| {
            serde_json::from_str(&value).is_ok_and(|value| sender.send(value).is_ok())
        })))
    }
}
