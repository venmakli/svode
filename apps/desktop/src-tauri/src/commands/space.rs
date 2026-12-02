use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use tauri::ipc::Invoke;
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::app_windows::{WindowBinding, WindowView};
use crate::commands::{blocking, ordered};
use crate::error::AppError;
use crate::git::access::{RepositoryAccessSnapshot, require_repository_mutation};
use crate::git::commands::{auto_commit_structural_enabled, init_repo_with_policy};
use crate::git::{GitState, require_cli};
use crate::index::{IndexKey, IndexState};
use crate::project_runtime::ProjectRuntimeState;
use crate::routines::RoutineSchedulerState;
use crate::runtime::LocalRuntime;
use crate::space::{config, project, settings, types::*};
use svode_core::git::autocommit::{AutocommitService, SystemCommitKind};
use svode_core::git::path::normalize_space_folder;
use svode_core::git::{local_repair, ops};
use svode_core::project::registry::{self, RegistryEntry};
use svode_core::project::root as project_create;
use svode_core::project::scaffold::{self, Storage};
use svode_core::project::space as space_create;
use svode_core::storage::lfs::LfsState;
use svode_core::system_path;
use svode_runtime::projects::{
    EnterProjectResult, LocalPath, PathKind, ProjectOperations, ProjectWindowRequest, SpaceInfo,
};

/// How a window enters a project. Opening shows its Space and records the
/// project as last opened; Home activation keeps the window on Home and leaves
/// the registry as is. Both prepare the project and bind the window the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectEntry {
    Open,
    HomeActivation,
}

impl ProjectEntry {
    fn view(self) -> WindowView {
        match self {
            Self::Open => WindowView::Project,
            Self::HomeActivation => WindowView::Home,
        }
    }

    fn records_open(self) -> bool {
        self == Self::Open
    }
}

async fn import_existing_submodules_if_possible(
    git_state: &GitState,
    project_path: &Path,
) -> usize {
    let Some(cli) = git_state.detected() else {
        return 0;
    };

    match ops::list_submodules(cli, project_path).await {
        Ok(submodules) => {
            match project::import_existing_submodule_spaces(project_path, &submodules) {
                Ok(imported) => imported,
                Err(e) => {
                    tracing::warn!(
                        "import existing submodules failed for {}: {e}",
                        project_path.display()
                    );
                    0
                }
            }
        }
        Err(e) => {
            tracing::warn!("list submodules failed for {}: {e}", project_path.display());
            0
        }
    }
}

fn automatic_repairs_allowed(
    result: Result<RepositoryAccessSnapshot, AppError>,
    repository: &Path,
) -> bool {
    match result {
        Ok(_) => true,
        Err(error) => {
            tracing::info!(
                repository = %repository.display(),
                error_kind = error.kind(),
                "skipping automatic tracked repository repairs"
            );
            false
        }
    }
}

async fn allow_automatic_repository_repairs(app: &AppHandle, repository: &Path) -> bool {
    automatic_repairs_allowed(
        require_repository_mutation(app, repository).await,
        repository,
    )
}

/// The window follows a change of `spaces` it made itself; the watcher
/// observing the same change later finds nothing to do.
async fn reconcile_spaces(app: &AppHandle, project_runtime: &ProjectRuntimeState, project: &Path) {
    if let Err(error) = project_runtime.reconcile_spaces(app, project).await {
        tracing::warn!("spaces reconciliation after a space operation failed: {error}");
    }
}

fn refresh_recent_projects_menu(app: &AppHandle) {
    if let Err(error) = crate::app_windows::rebuild_app_menu(app) {
        tracing::warn!("failed to rebuild recent projects menu: {error}");
    }
}

fn root_project_info(
    id: String,
    path: &Path,
    cfg: &SpaceConfig,
    last_opened: Option<String>,
    config_unreadable: Option<Unreadable>,
) -> SpaceInfo {
    SpaceInfo {
        id,
        name: cfg.name.clone(),
        icon: cfg.icon.clone(),
        description: cfg.description.clone(),
        path: system_path::user_facing_path(path),
        has_spaces: cfg.spaces.as_ref().map(|s| !s.is_empty()).unwrap_or(false),
        has_schema: project::has_schema_capability(path, SpaceStatus::Ready),
        has_app: project::has_app_capability(path, SpaceStatus::Ready),
        last_opened,
        status: SpaceStatus::Ready,
        lfs_state: LfsState::NotApplicable,
        config_unreadable,
    }
}

// --- App Settings ---

const APP_PREFERENCES_CHANGED_EVENT: &str = "app-settings:preferences-changed";

/// Reads without a lock: `settings.json` is replaced by an atomic rename,
/// so the read is a short local one that may stay on the main thread
/// (DF-365 R2).
#[tauri::command]
pub fn get_app_preferences(app: AppHandle) -> Result<AppPreferences, AppError> {
    settings::read_app_preferences(&app_config_dir(&app)?)
}

/// The commands that [`ordered`] dispatches itself.
pub(crate) const SET_APP_LOCALE: &str = "set_app_locale";
pub(crate) const SET_APP_THEME: &str = "set_app_theme";

/// `set_app_locale`, dispatched by [`ordered`]: the write is queued on the
/// main thread in call order to the settings executor, which alone waits for
/// the settings lock a Variables operation may hold across a Keychain prompt,
/// and the call is answered once it is written (DF-365 R2). Its name,
/// argument, result, errors and change event are those of the former
/// `#[tauri::command]`.
pub(crate) fn set_app_locale<R: Runtime>(invoke: Invoke<R>) {
    ordered::answer(invoke, SET_APP_LOCALE, |call| {
        let locale: String = call.arg("locale")?;
        let app = call.webview().app_handle().clone();
        let written = app
            .state::<settings::AppSettingsState>()
            .set_app_locale(app_config_dir(&app)?, locale)?;
        Ok(announce_preference(app, written))
    });
}

/// `set_app_theme`, dispatched by [`ordered`] as [`set_app_locale`] is.
pub(crate) fn set_app_theme<R: Runtime>(invoke: Invoke<R>) {
    ordered::answer(invoke, SET_APP_THEME, |call| {
        let theme: String = call.arg("theme")?;
        let app = call.webview().app_handle().clone();
        let written = app
            .state::<settings::AppSettingsState>()
            .set_app_theme(app_config_dir(&app)?, theme)?;
        Ok(announce_preference(app, written))
    });
}

/// The value of a written preference; a change is announced to the windows
/// after the write.
async fn announce_preference<R: Runtime>(
    app: AppHandle<R>,
    written: impl Future<Output = Result<settings::PreferenceMutation, AppError>>,
) -> Result<String, AppError> {
    let mutation = written.await?;
    if mutation.changed {
        let _ = app.emit(APP_PREFERENCES_CHANGED_EVENT, ());
    }
    Ok(mutation.value)
}

fn app_config_dir<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, AppError> {
    app.path()
        .app_config_dir()
        .map_err(|e| AppError::General(e.to_string()))
}

// --- Projects ---

/// A project of the list; one whose folder or config is gone stays in the
/// list as missing or broken, named after its folder. A config that exists
/// but cannot be read leaves the project ready under its folder name.
fn listed_project_info(entry: &RegistryEntry) -> SpaceInfo {
    let path = Path::new(&entry.path);
    if let Ok((cfg, config_unreadable)) = project::read_registered_config(path) {
        return root_project_info(
            entry.id.clone(),
            path,
            &cfg,
            entry.last_opened.clone(),
            config_unreadable,
        );
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| entry.path.clone());
    SpaceInfo {
        id: entry.id.clone(),
        name,
        icon: String::new(),
        description: String::new(),
        path: system_path::user_facing_path(path),
        has_spaces: false,
        has_schema: false,
        has_app: false,
        last_opened: entry.last_opened.clone(),
        status: if path.is_dir() {
            SpaceStatus::Broken
        } else {
            SpaceStatus::Missing
        },
        lfs_state: LfsState::NotApplicable,
        config_unreadable: None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn enter_project(
    app: &AppHandle,
    window_label: &str,
    git_state: &GitState,
    autocommit: &AutocommitService,
    project_runtime: &ProjectRuntimeState,
    config_dir: &Path,
    sp_ref: RegistryEntry,
    entry: ProjectEntry,
    request: ProjectWindowRequest<svode_runtime::navigation::NavigationItem>,
) -> Result<EnterProjectResult, AppError> {
    let project_path = PathBuf::from(&sp_ref.path);
    let id = &sp_ref.id;
    let mut opening_claim = None;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut incoming_config = None;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let incoming_config = None;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let routes = app.state::<crate::runtime::remote::RemoteRoutes>();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut remote = None;
    let binding = match crate::app_windows::window_binding(app, window_label, id) {
        WindowBinding::OtherWindow(owner) => {
            crate::app_windows::hand_off_to_project_window(app, &owner, &request)?;
            return Ok(EnterProjectResult::OtherWindow);
        }
        WindowBinding::Unchanged => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(remote) = routes.window(window_label) {
                incoming_config = Some((remote.config().await?, None));
            }
            crate::app_windows::bind_window_project(app, window_label, id, entry.view())
        }
        WindowBinding::Bound { .. } => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            match crate::runtime::remote::open(app, &sp_ref).await? {
                crate::runtime::remote::Opening::Embedded(claim) => opening_claim = Some(claim),
                crate::runtime::remote::Opening::Remote(connection) => {
                    incoming_config = Some((connection.config().await?, None));
                    remote = Some(connection);
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                opening_claim =
                    Some(crate::project_runtime::claim_project(app, &project_path).await?);
            }
            if opening_claim.is_some() {
                // Check the source before preparing the embedded project.
                project::read_registered_config(&project_path)?;
                prepare_project(app, git_state, autocommit, &project_path).await?;
            }
            if app.get_webview_window(window_label).is_none() {
                return Err(AppError::General(
                    "The project window closed during opening".into(),
                ));
            }
            crate::app_windows::bind_window_project(app, window_label, id, entry.view())
        }
    };
    if let WindowBinding::OtherWindow(owner) = binding {
        crate::app_windows::hand_off_to_project_window(app, &owner, &request)?;
        return Ok(EnterProjectResult::OtherWindow);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if matches!(binding, WindowBinding::Bound { .. }) {
        if let Some(remote) = remote {
            app.state::<crate::mcp::active::ActiveProjectState>()
                .clear_window(window_label);
            routes.bind(window_label, remote.clone());
            remote.relay(app, window_label);
            crate::app_windows::stop_runtime_unless_served(app, id);
        } else {
            routes.explicit_embedded(&project_path);
        }
    }

    // Open only the stores for an embedded project.
    if let (WindowBinding::Bound { .. }, Some(claim)) = (binding, opening_claim) {
        match project_runtime
            .open_project(app, &project_path, claim)
            .await
        {
            Ok(()) => {}
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Err(error @ AppError::LocalOwnership(_)) => {
                crate::app_windows::release_project_window(app, id);
                return Err(error);
            }
            Err(error) => tracing::warn!(
                "project runtime open failed for {}: {error}",
                project_path.display()
            ),
        }
        crate::app_windows::stop_runtime_unless_served(app, id);
    }

    if entry.records_open() {
        registry::set_last_active(config_dir, id)?;
        registry::touch_last_opened(config_dir, id)?;
        refresh_recent_projects_menu(app);
    }

    let (cfg, config_unreadable) = match incoming_config {
        Some(config) => config,
        None => project::read_registered_config(&project_path)?,
    };
    let id = sp_ref.id;
    let project = root_project_info(
        id,
        &project_path,
        &cfg,
        sp_ref.last_opened,
        config_unreadable,
    );
    Ok(EnterProjectResult::Opened {
        config: Box::new(cfg),
        project,
    })
}

/// Repairs a project before a window serves it, under the repository repair
/// policy: `.gitignore` and the root README, each with its system commit, and
/// existing submodules, which wait for their creation commits.
async fn prepare_project(
    app: &AppHandle,
    git_state: &GitState,
    autocommit: &AutocommitService,
    project_path: &Path,
) -> Result<(), AppError> {
    let project_path = project_path.to_path_buf();
    let readme_existed_before = project_path.join("README.md").exists();
    let has_git = project_path.join(".git").exists();
    let repairs_allowed = !has_git || allow_automatic_repository_repairs(app, &project_path).await;
    let gitignore_changed = if repairs_allowed {
        crate::git::delivery::repair_scope(app, &project_path, &project_path).await?
            == local_repair::RepairOutcome::Changed
    } else {
        false
    };
    // An imported submodule waits for its creation commit, which opening the
    // project makes (05 «Коммиты создания» n. 2).
    if repairs_allowed {
        import_existing_submodules_if_possible(git_state, &project_path).await;
    }
    if gitignore_changed {
        if let Err(e) = autocommit
            .commit_system_now(
                project_path.clone(),
                project_path.clone(),
                SystemCommitKind::Gitignore,
            )
            .await
        {
            tracing::warn!("commit .gitignore repair failed for project open: {e}");
        }
    }

    // A config that cannot be read leaves the project without a README repair.
    let (cfg, config_unreadable) = project::read_registered_config(&project_path)?;
    let readme_created = if repairs_allowed && config_unreadable.is_none() {
        scaffold::ensure_scope_readme(&project_path, &cfg.name)?
    } else {
        false
    };
    if readme_created && project_path.join(".git").exists() && !readme_existed_before {
        if let Err(e) = autocommit
            .commit_scope_readme(project_path.clone(), project_path.clone())
            .await
        {
            tracing::warn!("commit README scaffold failed for project open: {e}");
        }
    }
    Ok(())
}

// --- Spaces ---

/// What Desktop does after a Space was created in its process, from the
/// dialog or through the MCP bridge alike: the window follows the creation
/// at once, and the watcher observing the same change later finds nothing
/// to do (05 «Открытый Desktop»); then the creation commit, where
/// structural commits are on, with only its paths.
pub(crate) async fn space_created(
    app: &AppHandle,
    project_runtime: &ProjectRuntimeState,
    project: &Path,
) {
    reconcile_spaces(app, project_runtime, project).await;
    crate::git::delivery::commit_space_creations(app, project).await;
}

// --- Clone project ---

#[tauri::command]
pub fn path_exists(path: String) -> Result<bool, AppError> {
    Ok(Path::new(&path).exists())
}

/// Whether `path` names a file or a folder and can be read; none when
/// nothing is there.
#[tauri::command]
pub fn path_kind(path: String) -> Result<Option<LocalPath>, AppError> {
    Ok(local_path_kind(Path::new(&path)))
}

/// A network share is not a local object (Stage 10 `08` security): its path
/// is not looked at, since even its metadata reaches the server.
fn local_path_kind(path: &Path) -> Option<LocalPath> {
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

/// Register the `<space_path>/.assets` directory with the Tauri asset
/// protocol scope so the webview can render images/videos/audio uploaded
/// to that space.
#[tauri::command]
pub fn ensure_assets_scope(app: AppHandle, space_path: String) -> Result<(), AppError> {
    let assets_dir = Path::new(&space_path).join(".assets");
    app.asset_protocol_scope()
        .allow_directory(&assets_dir, true)
        .map_err(|e| AppError::General(e.to_string()))
}

// --- Config ---

// --- Ghost-state space operations ---

impl ProjectOperations for LocalRuntime<'_> {
    async fn list_projects(&self) -> Result<Vec<SpaceInfo>, AppError> {
        let host = self.host.clone();
        let app = self.app.clone();
        blocking(move || {
            let reg = host.projects()?;
            let mut projects: Vec<_> = reg.spaces.iter().map(listed_project_info).collect();
            match app
                .state::<crate::ssh::catalog::MachineCatalog>()
                .snapshots()
            {
                Ok(remote) => projects.extend(remote),
                Err(error) => tracing::warn!(
                    "failed to read the saved machine projects: {}",
                    error.message
                ),
            }
            Ok(projects)
        })
        .await
    }
    async fn create_project(
        &self,
        name: String,
        icon: String,
        description: Option<String>,
        path: String,
    ) -> Result<SpaceInfo, AppError> {
        let app = self.app.clone();
        let config_dir = app
            .path()
            .app_config_dir()
            .map_err(|e| AppError::General(e.to_string()))?;
        let created = project_create::create(
            &crate::git::delivery::runtime(&app),
            crate::git::delivery::host(&app).as_ref(),
            Some(&config_dir),
            project_create::ProjectCreate {
                path: PathBuf::from(&path),
                name: Some(name),
                icon: Some(icon),
                description,
            },
        )
        .await?;
        let project_create::Registration::Registered { id } = created.registration else {
            return Err(AppError::General("The project was not registered".into()));
        };
        refresh_recent_projects_menu(&app);
        app.state::<RoutineSchedulerState>().sync(&app);

        let config = SpaceConfig {
            icon: created.icon,
            description: created.description,
            ..SpaceConfig::named(&created.name)
        };
        Ok(root_project_info(id, &created.path, &config, None, None))
    }
    async fn open_project_folder(&self, path: String) -> Result<SpaceInfo, AppError> {
        let app = self.app.clone();
        let git_state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let config_dir = app
            .path()
            .app_config_dir()
            .map_err(|e| AppError::General(e.to_string()))?;
        let sp_path = Path::new(&path);
        if !sp_path.is_dir() {
            return Err(AppError::PathNotAccessible(system_path::user_facing_path(
                sp_path,
            )));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some((entry, remote)) =
            crate::runtime::remote::existing_folder(&app, sp_path).await?
        {
            let config = remote.config().await?;
            return Ok(root_project_info(
                entry.id,
                Path::new(&entry.path),
                &config,
                entry.last_opened,
                None,
            ));
        }

        let _opening_claim = crate::project_runtime::claim_project(&app, sp_path).await?;

        // Track whether `.svode/` was present before we touched the folder —
        // only commit scaffold when we created it or added the scope README.
        let svode_existed_before = sp_path.join(".svode").join("config.json").exists();
        let readme_existed_before = sp_path.join("README.md").exists();

        let had_git_before = sp_path.join(".git").exists();
        let preauthorized_readme_repair =
            had_git_before && svode_existed_before && !readme_existed_before;
        if preauthorized_readme_repair {
            require_repository_mutation(&app, sp_path).await?;
        }
        let project_create::OpenedProject {
            id,
            config: mut cfg,
            config_unreadable,
        } = project_create::open_folder(&config_dir, sp_path)?;
        refresh_recent_projects_menu(&app);
        app.state::<RoutineSchedulerState>().sync(&app);
        let repairs_allowed = !had_git_before
            || !svode_existed_before
            || preauthorized_readme_repair
            || allow_automatic_repository_repairs(&app, sp_path).await;
        let gitignore_changed = if had_git_before && repairs_allowed {
            crate::git::delivery::repair_scope(&app, sp_path, sp_path).await?
                == local_repair::RepairOutcome::Changed
        } else {
            false
        };
        let imported_submodules = if repairs_allowed {
            import_existing_submodules_if_possible(&git_state, sp_path).await
        } else {
            0
        };
        if imported_submodules > 0 {
            cfg = config::read_space_config(sp_path)?;
        }

        if !had_git_before {
            if let Some(cli) = git_state.detected() {
                let lock = git_state.get_lock(sp_path).await;
                let _guard = lock.lock().await;
                if let Err(e) = init_repo_with_policy(cli, sp_path).await {
                    tracing::warn!("git init failed for opened folder: {e}");
                }
            }
        }

        // If the folder was already a git repo but we just scaffolded .svode/
        // or README.md into it, commit the scaffold on top of HEAD.
        let readme_created = !readme_existed_before && sp_path.join("README.md").exists();
        if had_git_before && (!svode_existed_before || readme_created) {
            let commit_result = if !svode_existed_before && readme_existed_before {
                autocommit
                    .commit_scaffold(sp_path.to_path_buf(), sp_path.to_path_buf())
                    .await
            } else if !svode_existed_before {
                autocommit
                    .commit_scaffold_with_readme(sp_path.to_path_buf(), sp_path.to_path_buf())
                    .await
            } else {
                autocommit
                    .commit_scope_readme(sp_path.to_path_buf(), sp_path.to_path_buf())
                    .await
            };
            if let Err(e) = commit_result {
                tracing::warn!("commit_scaffold failed for opened folder: {e}");
            }
        } else if had_git_before
            && gitignore_changed
            && let Err(e) = autocommit
                .commit_system_now(
                    sp_path.to_path_buf(),
                    sp_path.to_path_buf(),
                    SystemCommitKind::Gitignore,
                )
                .await
        {
            tracing::warn!("commit .gitignore repair failed for opened folder: {e}");
        }

        crate::git::delivery::repair_project(&app, sp_path).await;

        Ok(root_project_info(
            id,
            sp_path,
            &cfg,
            None,
            config_unreadable,
        ))
    }
    async fn delete_project(&self, id: String, delete_files: Option<bool>) -> Result<(), AppError> {
        let app = self.app.clone();
        let project_runtime = self.app.state::<ProjectRuntimeState>();
        let app_process_state = self.app.state::<crate::apps::AppProcessState>();
        let config_dir = app
            .path()
            .app_config_dir()
            .map_err(|e| AppError::General(e.to_string()))?;

        let project_ref = registry::find(&config_dir, &id)?;
        let delete_files = delete_files.unwrap_or(false);
        let _delete_claim = if delete_files && let Some(sp_ref) = project_ref.as_ref() {
            let path = Path::new(&sp_ref.path);
            let claim = crate::project_runtime::claim_project(&app, path).await?;
            require_repository_mutation(&app, path).await?;
            Some(claim)
        } else {
            None
        };

        // Close the project's pools before any filesystem operations so SQLite
        // releases file handles (Windows would otherwise refuse to remove the
        // directory).
        let routine_schedulers = app.state::<RoutineSchedulerState>();
        if let Some(sp_ref) = project_ref {
            app_process_state.stop_project(Path::new(&sp_ref.path));
            project_runtime
                .close_project(&app, Path::new(&sp_ref.path))
                .await;
            routine_schedulers
                .remove_project(&app, &id, Path::new(&sp_ref.path))
                .await;
        }

        let deleted = project::delete_project(&config_dir, &id, delete_files);
        routine_schedulers.sync(&app);
        deleted?;
        crate::app_windows::release_project_window(&app, &id);
        refresh_recent_projects_menu(&app);
        Ok(())
    }
    async fn open_project(&self, id: String) -> Result<EnterProjectResult, AppError> {
        let project = self.registered_project(id).await?;
        let app = self.app.clone();
        let git_state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let project_runtime = self.app.state::<ProjectRuntimeState>();
        enter_project(
            &app,
            self.window_label,
            &git_state,
            &autocommit,
            &project_runtime,
            self.host.config_dir(),
            project,
            ProjectEntry::Open,
            ProjectWindowRequest::Focus,
        )
        .await
    }
    async fn activate_home_project(
        &self,
        id: String,
        request: ProjectWindowRequest<serde_json::Value>,
    ) -> Result<EnterProjectResult, AppError> {
        let app = self.app.clone();
        let git_state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let project_runtime = self.app.state::<ProjectRuntimeState>();
        let request = decode_window_request(request)?;
        let project = self.registered_project(id).await?;
        enter_project(
            &app,
            self.window_label,
            &git_state,
            &autocommit,
            &project_runtime,
            self.host.config_dir(),
            project,
            ProjectEntry::HomeActivation,
            request,
        )
        .await
    }
    async fn reorder_spaces(
        &self,
        project_path: String,
        ordered_space_ids: Vec<String>,
    ) -> Result<Vec<SpaceInfo>, AppError> {
        let app = self.app.clone();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let parent = PathBuf::from(&project_path);
        require_repository_mutation(&app, &parent).await?;
        let outcome =
            crate::git::access::scope_authorized_mutation_paths(vec![parent.clone()], async {
                Ok::<_, AppError>(svode_core::structure::reorder_child_spaces(
                    &parent,
                    ordered_space_ids,
                )?)
            })
            .await?;

        if outcome.changed {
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

        svode_runtime::project_details::list_spaces(&parent)
    }
    async fn create_space(
        &self,
        parent_path: String,
        name: String,
        icon: String,
        folder_name: String,
        git_type: SpaceGitType,
    ) -> Result<SpaceInfo, AppError> {
        let app = self.app.clone();
        let project_runtime = self.app.state::<ProjectRuntimeState>();
        let parent = Path::new(&parent_path);
        let created = space_create::create(
            &crate::git::delivery::runtime(&app),
            crate::git::delivery::host(&app).as_ref(),
            space_create::SpaceCreate {
                project: parent.to_path_buf(),
                name,
                folder: folder_name,
                git_type,
                icon: Some(icon),
                description: None,
            },
        )
        .await?;
        let config = SpaceConfig {
            icon: created.icon,
            description: created.description,
            ..SpaceConfig::named(&created.name)
        };
        let info = project::ready_space_info(created.id, config, None, &created.path);
        space_created(&app, &project_runtime, parent).await;
        Ok(info)
    }
    async fn delete_space(
        &self,
        parent_path: String,
        space_id: String,
        delete_files: Option<bool>,
    ) -> Result<(), AppError> {
        let app = self.app.clone();
        let git_state = self.app.state::<GitState>();
        let project_runtime = self.app.state::<ProjectRuntimeState>();
        let parent = Path::new(&parent_path);
        require_repository_mutation(&app, parent).await?;
        crate::git::delivery::repair_scope_best_effort(&app, parent, parent).await;

        // Look up folder name + detect git type before deletion so we know which
        // commit message to use in the root repo.
        let (folder_name, git_type) = {
            let parent_cfg = config::read_space_config(parent)?;
            let folder = parent_cfg
                .spaces
                .as_ref()
                .and_then(|spaces| spaces.iter().find(|s| s.id == space_id))
                .map(|s| s.path.clone());
            let Some(folder) = folder else {
                // Nothing to delete — still call through to remove the registry entry.
                project::delete_space(parent, &space_id, delete_files.unwrap_or(false))?;
                return Ok(());
            };
            let space_dir = parent.join(&folder);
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

        if delete_files.unwrap_or(false) && !matches!(git_type, SpaceGitType::Inline) {
            require_repository_mutation(&app, &parent.join(&folder_name)).await?;
        }

        project::delete_space(parent, &space_id, delete_files.unwrap_or(false))?;

        let type_label = match git_type {
            SpaceGitType::Inline => "inline",
            SpaceGitType::Independent => "independent",
            SpaceGitType::Submodule => "submodule",
        };
        let message = format!("Remove {} space {}", type_label, folder_name);

        if auto_commit_structural_enabled(parent) {
            if let Some(cli) = git_state.detected() {
                let lock = git_state.get_lock(parent).await;
                let _guard = lock.lock().await;
                ops::add_all(cli, parent).await?;
                let _ = ops::commit(cli, parent, &message).await?;
            }
        }

        reconcile_spaces(&app, &project_runtime, parent).await;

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
        let app = self.app.clone();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let project_runtime = self.app.state::<ProjectRuntimeState>();
        let path = Path::new(&parent_path);
        require_repository_mutation(&app, path).await?;
        let folder_name = normalize_space_folder(&folder_name)?;
        let repo = if git_type == "independent" {
            Some(url)
        } else {
            None
        };

        let space_dir = path.join(&folder_name);
        let svode_existed_before = space_dir.join(".svode").join("config.json").exists();
        let readme_existed_before = space_dir.join("README.md").exists();

        let connected =
            scaffold::connect_child(path, &folder_name, &fallback_name, &fallback_icon, repo)?;
        let info = project::ready_space_info(
            connected.id,
            connected.opened.config,
            connected.opened.config_unreadable,
            &space_dir,
        );

        crate::git::delivery::repair_project(&app, path).await;
        crate::git::delivery::repair_scope_best_effort(&app, path, &space_dir).await;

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

        reconcile_spaces(&app, &project_runtime, path).await;
        // The end of `git_clone_space`: the clone keeps LFS pointers
        // (`GIT_LFS_SKIP_SMUDGE=1`); their content downloads in the background
        // once the Space is known (DF-368 R1).
        match app
            .state::<IndexState>()
            .key_for_project_space_id(path, Some(&info.id))
            .await
        {
            Ok(key) => crate::storage::lfs::download_in_background(&app, key),
            Err(e) => tracing::warn!("post-clone LFS download: key resolution failed: {e}"),
        }

        Ok(info)
    }
    async fn project_clone(&self, url: String, target_path: String) -> Result<SpaceInfo, AppError> {
        let app = self.app.clone();
        let git_state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let path = PathBuf::from(&target_path);
        let cli = crate::git::require_cli(&git_state)?;
        let lock = git_state.get_lock(&path).await;
        let _guard = lock.lock().await;
        crate::git::clone::clone_with_progress(&cli, self.stream.as_ref(), &url, &path).await?;
        drop(_guard);

        let config_dir = app
            .path()
            .app_config_dir()
            .map_err(|e| AppError::General(e.to_string()))?;

        // Check if .svode/ existed in the clone before we scaffold it.
        let svode_existed_before = path.join(".svode").join("config.json").exists();
        let readme_existed_before = path.join("README.md").exists();

        let project_create::OpenedProject {
            id,
            config: mut cfg,
            config_unreadable,
        } = project_create::open_folder(&config_dir, &path)?;
        refresh_recent_projects_menu(&app);
        app.state::<RoutineSchedulerState>().sync(&app);
        let gitignore_changed = crate::git::delivery::repair_scope(&app, &path, &path).await?
            == local_repair::RepairOutcome::Changed;
        let imported_submodules = import_existing_submodules_if_possible(&git_state, &path).await;
        if imported_submodules > 0 {
            cfg = config::read_space_config(&path)?;
        }

        // If we just scaffolded .svode/ or README.md, commit it.
        let readme_created = !readme_existed_before && path.join("README.md").exists();
        if !svode_existed_before || readme_created {
            let commit_result = if !svode_existed_before && readme_existed_before {
                autocommit.commit_scaffold(path.clone(), path.clone()).await
            } else if !svode_existed_before {
                autocommit
                    .commit_scaffold_with_readme(path.clone(), path.clone())
                    .await
            } else {
                autocommit
                    .commit_scope_readme(path.clone(), path.clone())
                    .await
            };
            if let Err(e) = commit_result {
                tracing::warn!("commit_scaffold failed after project clone: {e}");
            }
        } else if gitignore_changed
            && let Err(e) = autocommit
                .commit_system_now(path.clone(), path.clone(), SystemCommitKind::Gitignore)
                .await
        {
            tracing::warn!("commit .gitignore repair failed after project clone: {e}");
        }

        crate::git::delivery::repair_project(&app, &path).await;
        // The clone keeps LFS pointers (`GIT_LFS_SKIP_SMUDGE=1`); their content
        // downloads in the background (DF-368 R1).
        crate::storage::lfs::download_in_background(&app, IndexKey::Root(path.clone()));

        Ok(root_project_info(id, &path, &cfg, None, config_unreadable))
    }
    async fn ensure_space_scaffold(
        &self,
        project_path: String,
        space_path: String,
    ) -> Result<(), AppError> {
        let app = self.app.clone();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let path = Path::new(&space_path);
        if !path.is_dir() {
            return Err(AppError::PathNotAccessible(space_path));
        }
        require_repository_mutation(&app, path).await?;

        let svode_existed_before = path.join(".svode").join("config.json").exists();
        let readme_existed_before = path.join("README.md").exists();
        let fallback_name = scaffold::folder_name(path);
        if svode_existed_before {
            scaffold::ensure_scope_readme(path, &fallback_name)?;
        } else {
            scaffold::scaffold(path, &fallback_name, "", "", Storage::of_folder(path))?;
        }

        crate::git::delivery::repair_project(&app, Path::new(&project_path)).await;
        crate::git::delivery::repair_scope_best_effort(&app, Path::new(&project_path), path).await;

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
        let app = self.app.clone();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let path = Path::new(&space_path);
        require_repository_mutation(&app, path).await?;
        config::write_space_config(path, &config_data)?;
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
    ) -> Result<(), AppError> {
        let app = self.app.clone();
        let git_state = self.app.state::<GitState>();
        let autocommit = self.app.state::<Arc<AutocommitService>>();
        let project_runtime = self.app.state::<ProjectRuntimeState>();
        let parent = PathBuf::from(&project_path);
        let root_mutation_allowed = require_repository_mutation(&app, &parent).await.is_ok();
        let parent_config = config::read_space_config(&parent)?;
        let space_ref = parent_config
            .spaces
            .as_ref()
            .and_then(|spaces| spaces.iter().find(|s| s.id == space_id))
            .ok_or_else(|| AppError::SpaceNotFound(space_id.clone()))?
            .clone();

        let space_dir = parent.join(&space_ref.path);

        if let Some(url) = &space_ref.repo {
            // Independent: clone + gitignore
            let cli = require_cli(&git_state)?;
            let lock = git_state.get_lock(&space_dir).await;
            let _guard = lock.lock().await;
            crate::git::clone::clone_with_progress(&cli, self.stream.as_ref(), url, &space_dir)
                .await?;
            if let Err(e) = ops::copy_local_identity(&cli, &parent, &space_dir).await {
                tracing::warn!("copy_local_identity failed after clone: {e}");
            }
            if root_mutation_allowed
                && crate::git::delivery::repair_scope(&app, &parent, &parent).await?
                    != local_repair::RepairOutcome::Skipped
            {
                ops::add_independent_gitignore(&parent, &space_ref.path)?;
            } else {
                tracing::warn!(
                    "clone_missing_space: skipped root .gitignore update because repository access is not writable"
                );
            }
        } else {
            let cli = require_cli(&git_state)?;
            let space_lock = git_state.get_lock(&space_dir).await;
            let _space_guard = space_lock.lock().await;
            let root_lock = git_state.get_lock(&parent).await;
            let _root_guard = root_lock.lock().await;
            svode_core::git::branch::materialize(&cli, &parent, &space_dir, &space_ref.path)
                .await?;
            if let Err(e) = ops::copy_local_identity(&cli, &parent, &space_dir).await {
                tracing::warn!("copy_local_identity failed after submodule update: {e}");
            }
        }

        crate::git::delivery::repair_scope_best_effort(&app, &parent, &space_dir).await;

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

        reconcile_spaces(&app, &project_runtime, &parent).await;

        // The clone keeps LFS pointers (`GIT_LFS_SKIP_SMUDGE=1`); their content
        // downloads in the background (DF-368 R1).
        match app
            .state::<IndexState>()
            .key_for_project_space_id(&parent, Some(&space_id))
            .await
        {
            Ok(key) => crate::storage::lfs::download_in_background(&app, key),
            Err(e) => tracing::warn!("post-clone LFS download: key resolution failed: {e}"),
        }

        Ok(())
    }
    async fn remove_missing_space(
        &self,
        project_path: String,
        space_id: String,
    ) -> Result<(), AppError> {
        let app = self.app.clone();
        let project_runtime = self.app.state::<ProjectRuntimeState>();
        let parent = Path::new(&project_path);
        require_repository_mutation(&app, parent).await?;
        project::remove_missing_space(parent, &space_id)?;
        reconcile_spaces(&app, &project_runtime, parent).await;
        Ok(())
    }

    async fn project_target_exists(&self, path: String) -> Result<bool, AppError> {
        blocking(move || path_exists(path)).await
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
}

fn project_probe_path(project: &str, path: &str) -> Result<PathBuf, AppError> {
    use crate::repo_path::{RootMode, repo_relative_from_base};

    let path = PathBuf::from(path);
    repo_relative_from_base(Path::new(project), &path, RootMode::Allow)?;
    Ok(path)
}

fn decode_window_request(
    request: ProjectWindowRequest<serde_json::Value>,
) -> Result<ProjectWindowRequest<svode_runtime::navigation::NavigationItem>, AppError> {
    Ok(match request {
        ProjectWindowRequest::Focus => ProjectWindowRequest::Focus,
        ProjectWindowRequest::Search => ProjectWindowRequest::Search,
        ProjectWindowRequest::NewChat => ProjectWindowRequest::NewChat,
        ProjectWindowRequest::Open { item } => ProjectWindowRequest::Open {
            item: Box::new(
                serde_json::from_value(*item)
                    .map_err(|error| AppError::General(error.to_string()))?,
            ),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::access::RepositoryAccessStatus;

    #[test]
    fn a_project_probe_accepts_prospective_paths_inside_that_project() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let child = root.join("prospective");
        let outside = temp.path().join("another-project");
        let probe =
            |path: &Path| project_probe_path(root.to_str().unwrap(), path.to_str().unwrap());

        assert_eq!(probe(&root).unwrap(), root);
        assert_eq!(probe(&child).unwrap(), child);
        assert!(probe(&outside).is_err());
        assert!(probe(&root.join("../escape")).is_err());
    }

    #[test]
    fn path_kind_tells_a_file_from_a_folder_and_nothing() {
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("notes.md");
        std::fs::write(&file, "notes").expect("write file");
        let readable = |kind| {
            Some(LocalPath {
                kind,
                readable: true,
            })
        };
        assert_eq!(local_path_kind(&file), readable(PathKind::File));
        assert_eq!(local_path_kind(temp.path()), readable(PathKind::Directory));
        assert_eq!(local_path_kind(&temp.path().join("gone.md")), None);
    }

    #[test]
    fn path_kind_looks_at_no_path_of_a_network_share() {
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("notes.md");
        std::fs::write(&file, "notes").expect("write file");
        // On Unix the same file through two separators: refused unread.
        #[cfg(unix)]
        assert_eq!(
            local_path_kind(Path::new(&format!("/{}", file.display()))),
            None
        );
        for path in [r"\\server\share\a.md", "//server/share/a.md"] {
            assert_eq!(local_path_kind(Path::new(path)), None, "{path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn path_kind_takes_windows_drive_paths_but_no_share_of_this_machine() {
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("notes.md");
        std::fs::write(&file, "notes").expect("write file");
        let readable = Some(LocalPath {
            kind: PathKind::File,
            readable: true,
        });
        let drive = file.to_string_lossy().to_string();
        assert_eq!(local_path_kind(Path::new(&drive)), readable);
        assert_eq!(
            local_path_kind(Path::new(&drive.replace('\\', "/"))),
            readable
        );
        assert_eq!(
            local_path_kind(&std::fs::canonicalize(&file).expect("canonical")),
            readable
        );
        let (letter, rest) = drive.split_once(":\\").expect("drive path");
        for share in [
            format!(r"\\localhost\{letter}$\{rest}"),
            format!("//localhost/{letter}$/{}", rest.replace('\\', "/")),
            format!(r"\\?\UNC\localhost\{letter}$\{rest}"),
        ] {
            assert_eq!(local_path_kind(Path::new(&share)), None, "{share}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn path_kind_tells_an_unreadable_file_or_folder_from_a_missing_one() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("secret.md");
        let folder = temp.path().join("private");
        std::fs::write(&file, "secret").expect("write file");
        std::fs::create_dir(&folder).expect("create folder");
        let closed = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(&file, closed.clone()).expect("close file");
        std::fs::set_permissions(&folder, closed).expect("close folder");
        let file_kind = local_path_kind(&file);
        let folder_kind = local_path_kind(&folder);
        let open = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&file, open.clone()).expect("open file");
        std::fs::set_permissions(&folder, open).expect("open folder");
        let unreadable = |kind| {
            Some(LocalPath {
                kind,
                readable: false,
            })
        };
        assert_eq!(file_kind, unreadable(PathKind::File));
        assert_eq!(folder_kind, unreadable(PathKind::Directory));
    }

    #[test]
    fn automatic_open_repairs_are_skipped_when_access_gate_denies() {
        let repository = Path::new("/project");
        assert!(!automatic_repairs_allowed(
            Err(AppError::RepositoryAccessDenied {
                repository_id: "repo".to_string(),
                status: "read_only".to_string(),
                reason: "auth_required".to_string(),
                blockers: Vec::new(),
            }),
            repository,
        ));
        assert!(automatic_repairs_allowed(
            Ok(RepositoryAccessSnapshot {
                repository_id: "repo".to_string(),
                generation: 1,
                status: RepositoryAccessStatus::Local,
                reason: None,
                checked_at: None,
                expires_at: None,
                last_known_status: None,
            }),
            repository,
        ));
    }

    #[test]
    fn home_activation_keeps_home_and_the_registry_unlike_open() {
        assert_eq!(ProjectEntry::Open.view(), WindowView::Project);
        assert!(ProjectEntry::Open.records_open());
        assert_eq!(ProjectEntry::HomeActivation.view(), WindowView::Home);
        assert!(!ProjectEntry::HomeActivation.records_open());
    }

    #[test]
    fn unavailable_projects_stay_in_the_list_as_missing_or_broken() {
        let temp = tempfile::tempdir().expect("temp dir");
        let ready = temp.path().join("ready");
        std::fs::create_dir_all(ready.join(".svode")).expect("svode dir");
        std::fs::write(
            ready.join(".svode/config.json"),
            r#"{"name":"Ready","icon":"🚀"}"#,
        )
        .expect("config");
        let broken = temp.path().join("broken");
        std::fs::create_dir_all(&broken).expect("broken dir");
        let unreadable_path = temp.path().join("unreadable");
        std::fs::create_dir_all(unreadable_path.join(".svode")).expect("svode dir");
        std::fs::write(unreadable_path.join(".svode/config.json"), "{").expect("config");
        let entry = |id: &str, path: &Path| RegistryEntry {
            last_opened: Some("2026-10-01T00:00:00Z".to_string()),
            ..RegistryEntry::new(id, &path.to_string_lossy())
        };

        let ready = listed_project_info(&entry("ready", &ready));
        let broken = listed_project_info(&entry("broken", &broken));
        let missing = listed_project_info(&entry("missing", &temp.path().join("gone")));
        let unreadable = listed_project_info(&entry("unreadable", &unreadable_path));

        assert_eq!(
            (ready.name.as_str(), ready.status),
            ("Ready", SpaceStatus::Ready)
        );
        assert!(ready.config_unreadable.is_none());
        assert_eq!(
            (unreadable.name.as_str(), unreadable.status),
            ("unreadable", SpaceStatus::Ready)
        );
        assert_eq!(unreadable.config_unreadable, Some(Unreadable::NotJson));
        assert!(!unreadable.has_spaces);
        assert_eq!(
            (broken.name.as_str(), broken.status),
            ("broken", SpaceStatus::Broken)
        );
        assert_eq!(
            (missing.name.as_str(), missing.status),
            ("gone", SpaceStatus::Missing)
        );
        assert_eq!(missing.last_opened.as_deref(), Some("2026-10-01T00:00:00Z"));
    }

    #[test]
    fn entry_results_tell_the_window_whether_it_serves_the_project() {
        assert_eq!(
            serde_json::to_value(EnterProjectResult::OtherWindow).expect("encode"),
            serde_json::json!({ "kind": "otherWindow" })
        );
    }
}
