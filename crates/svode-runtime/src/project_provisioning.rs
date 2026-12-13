//! Project provisioning. Desktop and the authenticated host use the same
//! creation/scaffold/clone owner. Window navigation and service claims remain
//! placement effects.
use std::path::{Path, PathBuf};

use crate::{
    Address, error::AppError, git::service::GitService, projects::SpaceInfo, registry::operations,
    stream::Stream,
};
use svode_core::git::path::{RootMode, normalize_repo_relative};
use svode_core::git::{
    autocommit::SystemCommitKind,
    local_repair,
    ops::{self, SubmoduleConfig},
    state::GitRuntime,
};
use svode_core::index::resolver::SpaceStatus;
use svode_core::project::root as project_create;
use svode_core::project::{
    registry::RegistryEntry,
    scaffold::{self, folder_name},
};
use svode_core::space_config::{SpaceConfig, SpaceConfigError, SpaceRef, Unreadable};
use svode_core::storage::lfs::LfsState;
use svode_core::system_path;

operations! {
    capability ProjectProvisioning;
    trait ProjectProvisioningOperations {
        CreateProject => create_project(name: String, icon: String, description: Option<String>, path: String)
          -> SpaceInfo, AppError; Host, Create; |_p| Address::Host;
          @channel [];
        ProjectClone => project_clone(url: String, target_path: String, progress_id: Option<String>)
          -> SpaceInfo, AppError; Host, Create; |_p| Address::Host;
          @channel [];
        ProjectTargetExists => project_target_exists(path: String)
          -> bool, AppError; Host, Read; |_p| Address::Host;
          @channel [];
        GitCredentialPlanClone => git_credential_plan_clone(target_path: String, remote_url: String)
          -> crate::git::credentials::Plan, AppError; Host, Read; |_p| Address::Host;
          @channel [];
        GitCredentialSaveClone => git_credential_save_clone(target_path: String, remote_url: String, plan_id: String, username: String, password: String)
          -> (), AppError; Host, Change; |_p| Address::Host;
          @channel [];
        GitCredentialCheckClone => git_credential_check_clone(target_path: String, remote_url: String, plan_id: String)
          -> crate::git::credentials::SaveOutcome, AppError; Host, Read; |_p| Address::Host;
          @channel [];
    }
}

/// Preserve the physical admission key across creation/removal of a
/// destination, including a new tree below an existing directory alias.
pub fn admission_path(path: &Path) -> PathBuf {
    let mut current = path;
    let mut missing = Vec::new();
    loop {
        if let Ok(mut physical) = current.canonicalize() {
            for name in missing.into_iter().rev() {
                physical.push(name);
            }
            return physical;
        }
        let Some((parent, name)) = current.parent().zip(current.file_name()) else {
            return path.to_path_buf();
        };
        missing.push(name);
        current = parent;
    }
}

/// One protected creator for the elected server and a single short call.
/// Keep the server's admission guard alive across the entire transaction.
pub async fn create_project_result<E, P: Send>(
    projects: &crate::project_runtime::ProjectRuntime,
    owner: &crate::local::LocalOwner,
    config_dir: &Path,
    runtime: &GitRuntime,
    git: &dyn svode_core::git::host::GitHost,
    mut request: project_create::ProjectCreate,
    prepare_path: impl FnOnce(&Path) -> Result<P, AppError> + Send,
    check_origin: impl std::future::Future<Output = Result<(), E>> + Send,
) -> Result<project_create::ProjectCreated, E>
where
    E: From<AppError> + From<svode_core::project::ProjectError>,
{
    use svode_core::project::registry;
    let path = request.path.clone();
    let existing = svode_core::project::root::check_create_target(&path)?;
    let _preparation = prepare_path(&path)?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let mut topology = projects
        .begin_protected_topology(&admission_path(&path))
        .await?;
    // Re-observe an admitted managed producer after waiting on the
    // actual provisioning/scan locks and before any creation effect.
    check_origin.await?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(topology) = topology.as_mut() {
        if let Some(identity) = existing {
            topology.reserve_existing_creation(&path, identity)?;
        } else {
            topology.reserve_new_root()?;
        }
    }
    // Existing folders can be initialized, as in Desktop. Respect any
    // other runtime's existing claim before touching their files.
    let (path, claim) = if path.is_dir() {
        let claim = owner.claim_project(&path).map_err(AppError::from)?;
        let path = match registry::find_by_path(config_dir, &path) {
            Ok(entry) => PathBuf::from(entry.path),
            Err(registry::RegistryError::NotRegistered) => path,
            Err(error) => return Err(AppError::from(error).into()),
        };
        claim.validate(&path).map_err(AppError::from)?;
        let held = projects.preparation_claim(&path, claim)?;
        (path, Some(held))
    } else {
        (path, None)
    };
    request.path = path.clone();
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let recheck = || {
        topology
            .as_ref()
            .is_some_and(|change| change.creation_current(&path))
    };
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    let guard = topology
        .as_ref()
        .map(|_| &recheck as &(dyn Fn() -> bool + Sync));
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let guard = None;
    let project =
        svode_core::project::root::create_checked(runtime, git, Some(config_dir), request, guard)
            .await?;
    drop(claim);
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(topology) = topology {
        topology.finish_creation(&project).await?;
    }
    Ok(project)
}

pub async fn create(
    runtime: &GitRuntime,
    git: &GitService,
    config_dir: &Path,
    name: String,
    icon: String,
    description: Option<String>,
    path: PathBuf,
) -> Result<SpaceInfo, AppError> {
    let created = project_create::create(
        runtime,
        git,
        Some(config_dir),
        project_create::ProjectCreate {
            path,
            name: Some(name),
            icon: Some(icon),
            description,
        },
    )
    .await?;
    project_created_info(created)
}

pub fn project_created_info(
    created: project_create::ProjectCreated,
) -> Result<SpaceInfo, AppError> {
    let project_create::Registration::Registered { id } = created.registration else {
        return Err(AppError::General("The project was not registered".into()));
    };
    let config = SpaceConfig {
        icon: created.icon,
        description: created.description,
        ..SpaceConfig::named(&created.name)
    };
    Ok(root_project_info(id, &created.path, &config, None, None))
}

fn automatic_repairs_allowed(result: Result<(), AppError>, repository: &Path) -> bool {
    match result {
        Ok(()) => true,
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

/// Explicit opening of a selected native folder: initialize if needed,
/// retain existing bytes/identity and repair only with host Git permission.
pub async fn open_folder(
    runtime: &GitRuntime,
    git: &GitService,
    config_dir: &Path,
    sp_path: &Path,
    registered: impl FnOnce() + Send,
) -> Result<SpaceInfo, AppError> {
    use svode_core::git::host::GitHost;
    // Track whether `.svode/` was present before we touched the folder —
    // only commit scaffold when we created it or added the scope README.
    let svode_existed_before = sp_path.join(".svode").join("config.json").exists();
    let readme_existed_before = sp_path.join("README.md").exists();

    let had_git_before = sp_path.join(".git").exists();
    let preauthorized_readme_repair =
        had_git_before && svode_existed_before && !readme_existed_before;
    if preauthorized_readme_repair {
        git.authorize_repository(sp_path).await?;
    }
    let project_create::OpenedProject {
        id,
        config: mut cfg,
        config_unreadable,
    } = project_create::open_folder(config_dir, sp_path)?;
    registered();
    let repairs_allowed = !had_git_before
        || !svode_existed_before
        || preauthorized_readme_repair
        || automatic_repairs_allowed(
            git.authorize_repository(sp_path).await.map_err(Into::into),
            sp_path,
        );
    let gitignore_changed = if had_git_before && repairs_allowed {
        git.repair_scope(sp_path, sp_path).await? == local_repair::RepairOutcome::Changed
    } else {
        false
    };
    let imported_submodules = if repairs_allowed {
        import_existing_submodules_if_possible(runtime, sp_path).await
    } else {
        0
    };
    if imported_submodules > 0 {
        cfg = svode_core::space_config::read(sp_path)?;
    }

    if !had_git_before {
        if let Some(cli) = runtime.detected() {
            let lock = runtime.get_lock(sp_path).await;
            let _guard = lock.lock().await;
            if let Err(e) = ops::init_with_optional_scaffold_commit(
                cli,
                sp_path,
                svode_core::git::policy::effective_user_policy(sp_path).auto_commit_structural,
            )
            .await
            {
                tracing::warn!("git init failed for opened folder: {e}");
            }
        }
    }

    // If the folder was already a git repo but we just scaffolded .svode/
    // or README.md into it, commit the scaffold on top of HEAD.
    let autocommit = git.autocommit();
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

    git.repair_project(sp_path).await;

    Ok(root_project_info(
        id,
        sp_path,
        &cfg,
        None,
        config_unreadable,
    ))
}

/// Preserve the root-project open repair policy before serving a selected copy.
pub async fn prepare_project(
    runtime: &GitRuntime,
    git: &GitService,
    project_path: &Path,
) -> Result<(), AppError> {
    use svode_core::git::host::GitHost;
    let autocommit = git.autocommit();
    let project_path = project_path.to_path_buf();
    let readme_existed_before = project_path.join("README.md").exists();
    let has_git = project_path.join(".git").exists();
    let repairs_allowed = !has_git
        || automatic_repairs_allowed(
            git.authorize_repository(&project_path)
                .await
                .map_err(Into::into),
            &project_path,
        );
    let gitignore_changed = if repairs_allowed {
        git.repair_scope(&project_path, &project_path).await?
            == local_repair::RepairOutcome::Changed
    } else {
        false
    };
    // An imported submodule waits for its creation commit, which opening the
    // project makes (05 «Коммиты создания» n. 2).
    if repairs_allowed {
        import_existing_submodules_if_possible(runtime, &project_path).await;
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
    let (cfg, config_unreadable) = read_registered_config(&project_path)?;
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

/// Local clones preserve their existing early registration, including a
/// later repair error. Paired owner-device clones register after preparation.
#[derive(Clone, Copy)]
pub enum CloneRegistration {
    BeforeRepairs,
    AfterRepairs,
}

pub async fn clone<G: Send>(
    runtime: &GitRuntime,
    git: &GitService,
    config_dir: &Path,
    url: &str,
    path: &Path,
    progress: Option<&Stream>,
    registration: CloneRegistration,
    reserved: Option<&same_file::Handle>,
    claim: impl FnOnce() -> Result<G, AppError> + Send,
    registered: impl FnOnce() + Send,
) -> Result<(SpaceInfo, Vec<(PathBuf, std::sync::Arc<same_file::Handle>)>), AppError> {
    if !valid_clone_url(url) {
        return Err(AppError::General("Invalid repository URL".into()));
    }
    let cli = runtime.require_cli()?;
    let lock = runtime.get_lock(path).await;
    let guard = lock.lock().await;
    crate::git::clone::clone_with_progress(&cli, progress, url, path, reserved).await?;
    // Capture checkout-created ready child directories immediately,
    // with the original exclusive empty-root reservation still held.
    // A tracked child config in this actual checkout distinguishes
    // children created by this clone from later imported/attached paths.
    let mut cloned_children = Vec::new();
    if let Some(root_identity) = reserved {
        let root = path.canonicalize()?;
        if same_file::Handle::from_path(&root)? != *root_identity {
            return Err(AppError::PathNotAccessible(system_path::user_facing_path(
                path,
            )));
        }
        if let Ok(spaces) = svode_core::page::registered_spaces(&root) {
            for space in spaces {
                if svode_core::page::space_reference_status(
                    &root,
                    &space.path,
                    space.repo.as_deref(),
                ) != svode_core::page::SpaceReadiness::Ready
                {
                    continue;
                }
                let folder = svode_core::git::path::normalize_space_folder(&space.path)?;
                let child = root.join(&folder);
                if !child.symlink_metadata()?.is_dir()
                    || child.canonicalize()? != child
                    || !child.join(".svode").symlink_metadata()?.is_dir()
                    || !child
                        .join(".svode/config.json")
                        .symlink_metadata()?
                        .is_file()
                {
                    return Err(AppError::PathNotAccessible(system_path::user_facing_path(
                        &child,
                    )));
                }
                let config_path = format!("{folder}/.svode/config.json");
                let tracked = cli
                    .exec(&root, &["ls-files", "--error-unmatch", "--", &config_path])
                    .await?;
                if tracked.exit_code != 0 {
                    // No creation proof for this source. Later strict
                    // topology verification may admit an existing DB,
                    // but never initialize merely because it appeared.
                    continue;
                }
                let identity = std::sync::Arc::new(same_file::Handle::from_path(&child)?);
                if *identity == *root_identity
                    || cloned_children.iter().any(
                        |(_, prior): &(PathBuf, std::sync::Arc<same_file::Handle>)| {
                            **prior == *identity
                        },
                    )
                {
                    return Err(AppError::PathNotAccessible(system_path::user_facing_path(
                        &child,
                    )));
                }
                cloned_children.push((child, identity));
            }
        }
        if same_file::Handle::from_path(&root)? != *root_identity {
            return Err(AppError::PathNotAccessible(system_path::user_facing_path(
                path,
            )));
        }
    }
    drop(guard);

    let svode_existed_before = path.join(".svode/config.json").exists();
    let readme_existed_before = path.join("README.md").exists();
    let _claim = claim()?;
    if !path.is_dir() {
        return Err(AppError::PathNotAccessible(system_path::user_facing_path(
            path,
        )));
    }
    svode_core::git::version_context::admit_repositories([path.to_path_buf()]).await?;
    let scaffold = svode_core::project::scaffold::open(
        path,
        &folder_name(path),
        "",
        "",
        svode_core::project::scaffold::Storage::Own,
    )?;
    let mut cfg = scaffold.config;
    let config_unreadable = scaffold.config_unreadable;
    // Local catalogue/menu/scheduler observers keep their early registration
    // semantics. Paired preparation remains private until complete.
    let early_id = if matches!(registration, CloneRegistration::BeforeRepairs) {
        let id = svode_core::project::registry::register(config_dir, path)?;
        registered();
        Some(id)
    } else {
        None
    };
    let gitignore_changed =
        git.repair_scope(path, path).await? == local_repair::RepairOutcome::Changed;
    let imported_submodules = import_existing_submodules_if_possible(runtime, path).await;
    if imported_submodules > 0 {
        cfg = svode_core::space_config::read(path)?;
    }
    let autocommit = git.autocommit();
    let readme_created = !readme_existed_before && path.join("README.md").exists();
    if !svode_existed_before || readme_created {
        let commit_result = if !svode_existed_before && readme_existed_before {
            autocommit
                .commit_scaffold(path.to_path_buf(), path.to_path_buf())
                .await
        } else if !svode_existed_before {
            autocommit
                .commit_scaffold_with_readme(path.to_path_buf(), path.to_path_buf())
                .await
        } else {
            autocommit
                .commit_scope_readme(path.to_path_buf(), path.to_path_buf())
                .await
        };
        if let Err(e) = commit_result {
            tracing::warn!("commit_scaffold failed after project clone: {e}");
        }
    } else if gitignore_changed
        && let Err(e) = autocommit
            .commit_system_now(
                path.to_path_buf(),
                path.to_path_buf(),
                SystemCommitKind::Gitignore,
            )
            .await
    {
        tracing::warn!("commit .gitignore repair failed after project clone: {e}");
    }
    git.repair_project(path).await;
    let id = match early_id {
        Some(id) => id,
        None => svode_core::project::registry::register(config_dir, path)?,
    };
    Ok((
        root_project_info(id, path, &cfg, None, config_unreadable),
        cloned_children,
    ))
}

pub async fn import_existing_submodules_if_possible(
    git_state: &GitRuntime,
    project_path: &Path,
) -> usize {
    let Some(cli) = git_state.detected() else {
        return 0;
    };

    match ops::list_submodules(cli, project_path).await {
        Ok(submodules) => match import_existing_submodule_spaces(project_path, &submodules) {
            Ok(imported) => imported,
            Err(e) => {
                tracing::warn!(
                    "import existing submodules failed for {}: {e}",
                    project_path.display()
                );
                0
            }
        },
        Err(e) => {
            tracing::warn!("list submodules failed for {}: {e}", project_path.display());
            0
        }
    }
}

/// Register direct git submodules from an existing project as Svode spaces.
///
/// This is intentionally conservative: nested submodule paths are skipped
/// because the current resolver treats project spaces as direct children.
pub fn import_existing_submodule_spaces(
    parent_path: &Path,
    submodules: &[SubmoduleConfig],
) -> Result<usize, AppError> {
    if submodules.is_empty() {
        return Ok(0);
    }

    let mut parent_config = svode_core::space_config::read(parent_path)?;
    let spaces = parent_config.spaces.get_or_insert_with(Vec::new);
    let mut imported = 0usize;

    for submodule in submodules {
        let normalized =
            match normalize_repo_relative(&submodule.path.replace('\\', "/"), RootMode::Reject) {
                Ok(path) => path,
                Err(e) => {
                    tracing::warn!("Skipping invalid submodule path {}: {e}", submodule.path);
                    continue;
                }
            };

        if normalized.contains('/') {
            tracing::warn!(
                "Skipping nested submodule path {} during Svode import",
                normalized
            );
            continue;
        }

        if spaces.iter().any(|space| space.path == normalized) {
            continue;
        }

        spaces.push(SpaceRef {
            id: ulid::Ulid::new().to_string().to_lowercase(),
            path: normalized,
            // For submodules, `.gitmodules` remains the source of truth.
            repo: None,
            extensions: Default::default(),
        });
        imported += 1;
    }

    if imported > 0 {
        svode_core::space_config::write(parent_path, &parent_config)?;
    }

    Ok(imported)
}

/// The config of a registered project or space. A missing file is an error;
/// one that cannot be read gives the name of its folder and the reason.
pub fn read_registered_config(path: &Path) -> Result<(SpaceConfig, Option<Unreadable>), AppError> {
    match svode_core::space_config::read(path) {
        Ok(config) => Ok((config, None)),
        Err(SpaceConfigError::Unreadable(reason)) => {
            Ok((SpaceConfig::named(&folder_name(path)), Some(reason)))
        }
        Err(error) => Err(error.into()),
    }
}

/// A project of the list; one whose folder or config is gone stays in the
/// list as missing or broken, named after its folder. A config that exists
/// but cannot be read leaves the project ready under its folder name.
pub fn listed_project_info(entry: &RegistryEntry) -> SpaceInfo {
    let path = Path::new(&entry.path);
    if let Ok((cfg, config_unreadable)) = read_registered_config(path) {
        return root_project_info(
            entry.id.clone(),
            path,
            &cfg,
            entry.last_opened.clone(),
            config_unreadable,
        );
    }
    unavailable_project_info(
        entry,
        if path.is_dir() {
            SpaceStatus::Broken
        } else {
            SpaceStatus::Missing
        },
    )
}

/// A diagnostic row needs only the validated registry entry. Do not
/// follow a replaced path into a different project's config or stores.
pub(crate) fn unavailable_project_info(entry: &RegistryEntry, status: SpaceStatus) -> SpaceInfo {
    let path = Path::new(&entry.path);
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
        relative_path: None,
        machine_name: None,
        machine_address: None,
        has_spaces: false,
        has_schema: false,
        has_app: false,
        last_opened: entry.last_opened.clone(),
        status,
        project_restriction: None,
        lfs_state: LfsState::NotApplicable,
        config_unreadable: None,
    }
}

pub fn root_project_info(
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
        relative_path: None,
        machine_name: None,
        machine_address: None,
        has_spaces: cfg.spaces.as_ref().map(|s| !s.is_empty()).unwrap_or(false),
        has_schema: has_schema_capability(path, SpaceStatus::Ready),
        has_app: svode_core::apps::manifest::has_direct_app_manifest(path),
        last_opened,
        status: SpaceStatus::Ready,
        project_restriction: None,
        lfs_state: LfsState::NotApplicable,
        config_unreadable,
    }
}

// Restrict the remote intent to the same URL forms as the Desktop dialog.
// Git remote helper command syntax is not a repository URL.
pub fn valid_clone_url(url: &str) -> bool {
    if url.is_empty()
        || url.chars().any(char::is_whitespace)
        || url.contains('\0')
        || (url.contains("://") && url.contains(['?', '#']))
        || svode_core::git::auth::credentials::contains_url_credentials(url)
        || (svode_core::git::auth::remote_auth_method(url)
            == svode_core::git::auth::GitRemoteAuthMethod::Https
            && svode_core::git::auth::credentials::validate_public_http_remote(url).is_err())
    {
        return false;
    }
    if ["https://", "http://", "ssh://", "git://", "file://"]
        .iter()
        .any(|prefix| {
            url.strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty())
        })
    {
        return true;
    }
    let Some((login, path)) = url.split_once(':') else {
        return false;
    };
    let Some((user, host)) = login.split_once('@') else {
        return false;
    };
    let component = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    component(user) && component(host) && !path.is_empty()
}
/// Return the Collection capability signal for a directory-backed Space.
///
/// Capability depends only on a direct child `schema.yaml` file. Schema
/// parsing and validation belong to the Collection surface.
pub fn has_schema_capability(path: &Path, status: SpaceStatus) -> bool {
    matches!(status, SpaceStatus::Ready) && svode_core::content_tree::has_direct_schema(path)
}

#[cfg(test)]
mod tests {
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
        assert!(automatic_repairs_allowed(Ok(()), repository,));
    }

    use super::*;

    #[test]
    fn host_clone_accepts_repository_urls_not_commands_or_plain_paths() {
        for url in [
            "https://example.test/repo.git",
            "ssh://user@example.test/repo",
            "git://example.test/repo",
            "file:///host/repo",
            "user@example.test:dir/repo.git",
        ] {
            assert!(valid_clone_url(url), "{url}");
        }
        for url in [
            "",
            "/client/repo",
            "https://",
            "https://host/repo with spaces",
            "-o",
            "unsupported:something",
        ] {
            assert!(!valid_clone_url(url), "{url}");
        }
    }
}
