//! Project ownership shared by startup and explicit local openings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use svode_core::{project::registry, space_config};
use svode_runtime::RuntimeError;
use svode_runtime::error::AppError;
use svode_runtime::identity::{ProjectAddress, ProjectAddressError};
use svode_runtime::local::{LocalOwner, ProjectLease, try_lock_startup};
use svode_runtime::project_open::{LocalSelectionOutcome, ProjectSelection};
use tokio::sync::Mutex;

use super::project_host::ProjectPlacement;
#[cfg(unix)]
use super::{Result, service};

/// The accepting server establishes this from authenticated connection
/// identity, never from an operation's capability or request fields.
#[derive(Clone, Copy)]
pub(super) enum CallerAuthority {
    Local,
    OwnerDevice,
}

impl CallerAuthority {
    pub(super) fn is_local(self) -> bool {
        matches!(self, Self::Local)
    }
}

#[derive(Clone)]
pub(super) struct ProjectAccess {
    placement: ProjectPlacement,
    owner: LocalOwner,
    hosted: Arc<Mutex<BTreeMap<String, HostedProject>>>,
    provisioning: Arc<Mutex<()>>,
    path_work: Arc<std::sync::Mutex<PathWork>>,
}

struct HostedProject {
    root: PathBuf,
    // Startup projects already have an explicit lifetime; a selected
    // project follows service approvals once its temporary access ends.
    #[cfg(unix)]
    transient: bool,
}

#[derive(Default)]
struct PathWork {
    preparing: Option<PathBuf>,
    removing: Option<PathBuf>,
}

struct PreparingPath(Arc<std::sync::Mutex<PathWork>>);

impl Drop for PreparingPath {
    fn drop(&mut self) {
        self.0.lock().unwrap().preparing = None;
    }
}

struct RemovingPath(Arc<std::sync::Mutex<PathWork>>);

impl Drop for RemovingPath {
    fn drop(&mut self) {
        self.0.lock().unwrap().removing = None;
    }
}

/// Preserve the physical admission key across creation/removal of a
/// destination, including a new tree below an existing directory alias.
fn admission_path(path: &Path) -> PathBuf {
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

impl ProjectAccess {
    pub(super) fn new(placement: ProjectPlacement, owner: LocalOwner) -> Self {
        Self {
            placement,
            owner,
            hosted: Arc::default(),
            provisioning: Arc::default(),
            path_work: Arc::default(),
        }
    }

    /// Registered metadata and exact degraded repair retain one physical
    /// owner without registering or opening operational project stores.
    fn claim_registered_project(
        &self,
        root: &Path,
        selected_path: &Path,
        expected_id: Option<&str>,
    ) -> std::result::Result<ProjectLease, AppError> {
        let claim = self.owner.claim_project(root)?;
        claim.validate(selected_path)?;
        check_registration(self.placement.identity().config_dir(), root, expected_id)?;
        Ok(claim)
    }

    pub(super) fn claim_metadata(
        &self,
        path: &Path,
    ) -> std::result::Result<ProjectLease, AppError> {
        let claim = self.claim_registered_project(path, path, None)?;
        if !self.placement.projects().startup_allows_path(path) {
            return Err(AppError::PathNotAccessible(path.display().to_string()));
        }
        Ok(claim)
    }

    pub(super) async fn recheck_startup(&self) -> std::result::Result<(), RuntimeError> {
        let gate = self.provisioning.clone().lock_owned().await;
        let startup = try_lock_startup(self.placement.identity().config_dir())
            .await
            .map_err(AppError::from)?;
        if !self.placement.projects().routines().is_protected() {
            return Ok(());
        }
        let placement = self.placement.clone();
        let executor = tokio::runtime::Handle::current();
        // The existing recovery future borrows its store verification
        // callbacks. Poll it on one thread and keep both guards through
        // readback, even if the requesting connection is dropped.
        tokio::task::spawn_blocking(move || {
            let _guards = (gate, startup);
            executor.block_on(async {
                Box::pin(placement.recover_prepared_startup())
                    .await
                    .map_err(|_| RuntimeError::AddressDenied)?;
                if !placement.projects().startup_catalogue_available() {
                    return Err(RuntimeError::AddressDenied);
                }
                placement
                    .signals()
                    .publish(&svode_runtime::signals::Signal::Project(
                        svode_runtime::signals::ProjectSignal::RegistryChanged(()),
                    ));
                Ok(())
            })
        })
        .await
        .map_err(|_| RuntimeError::RuntimeUnavailable)?
    }

    /// Automation may open only an existing, exact clean registration.
    /// Unlike explicit user selection, this never registers/records opening
    /// a folder and does not acquire a watcher. The ordinary project owner
    /// consumes the same startup-held physical claim.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) async fn open_automation_project(
        &self,
        candidate: &svode_runtime::project_open::KnownProject,
    ) -> std::result::Result<(), AppError> {
        let _gate = self.provisioning.lock().await;
        let host = self.placement.identity();
        let entry = host
            .resolve_project(&candidate.address)
            .map_err(|error| AppError::General(error.to_string()))?;
        if entry.path != candidate.path {
            return Err(AppError::PathNotAccessible(candidate.path.clone()));
        }
        let path = PathBuf::from(&entry.path);
        let (_preparing, _lease) = self.prepare_path(&path)?;
        self.open_project(path, Some(&entry.id), false, |_| Ok(()))
            .await?;
        Ok(())
    }

    pub(super) async fn open(
        &self,
        path: PathBuf,
    ) -> std::result::Result<ProjectAddress, AppError> {
        let _gate = self.provisioning.lock().await;
        self.open_project(path, None, false, |_| Ok(())).await
    }

    pub(super) async fn select(
        &self,
        selection: ProjectSelection,
        authority: CallerAuthority,
        record_open: bool,
        expected_path: Option<PathBuf>,
    ) -> std::result::Result<LocalSelectionOutcome, RuntimeError> {
        let _gate = self.provisioning.lock().await;
        let host = self.placement.identity();
        // Local startup commands already hold this lock when calling the
        // legacy open operation. Owner selection takes it before project access.
        let _startup = try_lock_startup(host.config_dir())
            .await
            .map_err(AppError::from)?;
        #[cfg(windows)]
        if !authority.is_local() {
            return Err(RuntimeError::AddressDenied);
        }
        let (path, expected) = match selection {
            ProjectSelection::Path { path } => (path, None),
            ProjectSelection::Registered { address } => {
                let entry = host
                    .resolve_project(&address)
                    .map_err(|error| match error {
                        ProjectAddressError::WrongMachine => RuntimeError::AddressDenied,
                        ProjectAddressError::Registry(error) => {
                            registry_error(error, &address.project_id).into()
                        }
                        ProjectAddressError::Space(error) => AppError::from(error).into(),
                    })?;
                if expected_path
                    .as_ref()
                    .is_some_and(|expected| expected != Path::new(&entry.path))
                {
                    return Err(RuntimeError::AddressDenied);
                }
                (PathBuf::from(entry.path), Some(address.project_id))
            }
        };
        let selected_path = path.clone();
        let mut isolated = false;
        // The old embedded open still returned its fallback project snapshot
        // when an existing config was unreadable. Retain that explicit
        // selection under the physical lease, but do not open or publish
        // operational stores for an unresolvable project.
        let _local_claim = if authority.is_local() {
            let canonical = path.canonicalize().map_err(AppError::from)?;
            let claim = self
                .owner
                .claim_project(&canonical)
                .map_err(AppError::from)?;
            claim.validate(&path).map_err(AppError::from)?;
            let id = check_registration(host.config_dir(), &canonical, expected.as_deref())?;
            let entry = registry::resolve_id(host.config_dir(), &id)
                .map_err(|error| registry_error(error, &id))?;
            if Path::new(&entry.path) != selected_path {
                return Err(RuntimeError::AddressDenied);
            }
            if !self.placement.projects().startup_allows_path(&canonical)
                && !self
                    .placement
                    .projects()
                    .startup_allows_config_repair(&id, &canonical, &claim)
            {
                return Err(RuntimeError::AddressDenied);
            }
            let (cfg, unreadable) =
                svode_runtime::project_provisioning::read_registered_config(&path)?;
            if unreadable.is_some() {
                if !self
                    .placement
                    .projects()
                    .startup_allows_config_repair(&id, &canonical, &claim)
                {
                    return Err(RuntimeError::AddressDenied);
                }
                if record_open {
                    registry::record_opened_exact(host.config_dir(), &id, &selected_path)
                        .map_err(AppError::from)?;
                }
                let project = svode_runtime::project_provisioning::root_project_info(
                    id.clone(),
                    &path,
                    &cfg,
                    entry.last_opened,
                    unreadable,
                );
                return Ok(LocalSelectionOutcome::ConfigUnreadable {
                    address: host.local_project_address(id),
                    project: Box::new(project),
                    canonical_path: canonical,
                });
            }
            isolated = self.placement.projects().isolated_selection(&canonical);
            if !self.placement.projects().startup_allows_path(&canonical) {
                return Err(RuntimeError::AddressDenied);
            }
            Some(claim)
        } else {
            None
        };
        let address = self
            .open_project(
                path,
                expected.as_deref(),
                authority.is_local() && !isolated,
                |id| {
                    if authority.is_local() {
                        if record_open && !isolated {
                            registry::record_opened_exact(host.config_dir(), id, &selected_path)?;
                        }
                        Ok(())
                    } else {
                        #[cfg(unix)]
                        {
                            service::record_selection(&_startup, host, id)
                                .map_err(|error| AppError::Storage(error.to_string()))
                        }
                        #[cfg(windows)]
                        Err(AppError::General(
                            "Non-local selection is not available on Windows".into(),
                        ))
                    }
                },
            )
            .await?;
        Ok(LocalSelectionOutcome::Opened { address })
    }

    pub(super) async fn repair_config(
        &self,
        address: ProjectAddress,
        expected_path: PathBuf,
        expected_canonical: PathBuf,
        action: svode_runtime::git::config_repair::ConfigRepairAction,
        host: &(
             impl svode_runtime::git::operations_host::GitOperationHost
             + svode_runtime::git::GitWorkingTreeOperations
             + svode_runtime::git::GitInspectionStatsOperations
         ),
    ) -> std::result::Result<serde_json::Value, RuntimeError> {
        use svode_runtime::git::{GitOperations, config_repair};
        let _gate = self.provisioning.lock().await;
        let runtime = self.placement.identity();
        let _startup = try_lock_startup(runtime.config_dir())
            .await
            .map_err(AppError::from)?;
        let entry = runtime
            .resolve_project(&address)
            .map_err(|_| RuntimeError::AddressDenied)?;
        if Path::new(&entry.path) != expected_path {
            return Err(RuntimeError::AddressDenied);
        }
        let root = expected_path.canonicalize().map_err(AppError::from)?;
        if root != expected_canonical {
            return Err(RuntimeError::AddressDenied);
        }
        // An operational route has its own normal Changes flow.
        if self.placement.serves(&root) {
            return Err(RuntimeError::AddressDenied);
        }
        let claim =
            self.claim_registered_project(&root, &expected_path, Some(&address.project_id))?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(repair) = self
            .placement
            .projects()
            .begin_protected_config_repair(&address, &expected_path, &root, claim.clone())
            .await?
        {
            let cli = self
                .placement
                .git_runtime()
                .require_cli()
                .map_err(AppError::from)?;
            if svode_core::git::access::resolve_repository(&cli, &root)
                .await
                .map_err(AppError::from)?
                != root
            {
                return Err(RuntimeError::AddressDenied);
            }
            return config_repair::execute(host, &root, action, Some(repair)).await;
        }
        let (_preparing, _lease) = self.prepare_path(&root)?;
        if !self.placement.projects().startup_allows_config_repair(
            &address.project_id,
            &root,
            &claim,
        ) {
            return Err(RuntimeError::AddressDenied);
        }
        let _claim = self.placement.projects().preparation_claim(&root, claim)?;
        config_repair::exact_file(&root)?;
        let (_, unreadable) = svode_runtime::project_provisioning::read_registered_config(&root)?;
        if action.needs_conflict()
            && !matches!(unreadable, Some(space_config::Unreadable::Conflict))
        {
            return Err(RuntimeError::AddressDenied);
        }
        let cli = self
            .placement
            .git_runtime()
            .require_cli()
            .map_err(AppError::from)?;
        if svode_core::git::access::resolve_repository(&cli, &root)
            .await
            .map_err(AppError::from)?
            != root
        {
            return Err(RuntimeError::AddressDenied);
        }
        if action.needs_conflict()
            && !host
                .git_conflict_kinds(svode_core::system_path::user_facing_path(&root))
                .await?
                .iter()
                .any(|kind| kind.path == config_repair::CONFIG_PATH && kind.also.is_empty())
        {
            return Err(RuntimeError::AddressDenied);
        }
        config_repair::execute(
            host,
            &root,
            action,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            None,
        )
        .await
    }

    /// Preparation and retirement enter the same short path fence. Accept
    /// the existing maintenance lease before publishing preparation, so
    /// exact-target retirement observes its ordinary live-work evidence.
    /// Unrelated project retirement never waits on the provisioning mutex.
    fn prepare_path(
        &self,
        path: &Path,
    ) -> std::result::Result<(PreparingPath, Option<svode_runtime::lifecycle::WorkLease>), AppError>
    {
        let mut work = self.path_work.lock().unwrap();
        let path_key = admission_path(path);
        if work.removing.as_ref() == Some(&path_key) {
            return Err(AppError::PathNotAccessible(
                svode_core::system_path::user_facing_path(path),
            ));
        }
        let lease = self.existing_lease(path)?;
        work.preparing = Some(path_key);
        Ok((PreparingPath(self.path_work.clone()), lease))
    }

    // A stale registry row may exist for an unprepared destination. Retain
    // the existing exact project maintenance admission if it does, so
    // deletion continues to return its ordinary live-work refusal.
    fn existing_lease(
        &self,
        path: &Path,
    ) -> std::result::Result<Option<svode_runtime::lifecycle::WorkLease>, AppError> {
        match path.symlink_metadata() {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // A missing folder with a still-saved host registration
                // is not a fresh destination. Resolve/remove that existing
                // record explicitly, never re-create a retiring project.
                let shown = svode_core::system_path::user_facing_path(path);
                if self
                    .placement
                    .identity()
                    .projects()?
                    .spaces
                    .iter()
                    .any(|entry| entry.path == shown)
                {
                    return Err(AppError::ProjectAlreadyExists(shown));
                }
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
        match registry::find_by_path(self.placement.identity().config_dir(), path) {
            Ok(_) => self
                .placement
                .admit_runtime_work(path, "project_provisioning")
                .map_err(|e| AppError::General(format!("{e:?}"))),
            Err(registry::RegistryError::NotRegistered) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn register_existing_protected_source(
        &self,
        path: &Path,
    ) -> std::result::Result<(), AppError> {
        let config = self.placement.identity().config_dir();
        if matches!(
            registry::find_by_path(config, path),
            Err(registry::RegistryError::NotRegistered)
        ) && let Some(mut topology) = self
            .placement
            .projects()
            .begin_protected_topology(path)
            .await?
        {
            topology.claim_existing_root()?;
            let original = self.owner.claim_project(path)?;
            let id = registry::register(config, path)?;
            if let Err(error) = topology.finish().await {
                // No ordinary scaffold/file write has happened. Undo only
                // this exact registration if it still names the same root.
                registry::mutate(config, |registry| {
                    if original.validate(path).is_ok() {
                        registry.spaces.retain(|entry| {
                            entry.id != id
                                || Path::new(&entry.path).canonicalize().ok().as_deref()
                                    != Some(path)
                        });
                    }
                })?;
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) async fn open_folder(
        &self,
        path: PathBuf,
    ) -> std::result::Result<svode_runtime::projects::SpaceInfo, AppError> {
        let _gate = self.provisioning.lock().await;
        if !path.is_dir() {
            return Err(AppError::PathNotAccessible(
                svode_core::system_path::user_facing_path(&path),
            ));
        }
        let path = path.canonicalize()?;
        let config = self.placement.identity().config_dir();
        let (_preparing, _lease) = self.prepare_path(&path)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        self.register_existing_protected_source(&path).await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let topology = self
            .placement
            .projects()
            .begin_protected_topology(&path)
            .await?;
        // A selected alias is the existing physical registration, not a new
        // spelling that can create a second registry ID.
        let chosen = match registry::find_by_path(config, &path) {
            Ok(entry) => PathBuf::from(entry.path),
            Err(registry::RegistryError::NotRegistered) => path.clone(),
            Err(error) => return Err(error.into()),
        };
        let claim = self.owner.claim_project(&path)?;
        claim.validate(&chosen)?;
        let _claim = self.placement.projects().preparation_claim(&path, claim)?;
        let project = svode_runtime::project_provisioning::open_folder(
            self.placement.git_runtime(),
            self.placement.git_service(),
            config,
            &chosen,
            || {},
        )
        .await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(topology) = topology {
            topology.finish().await?;
        }
        Ok(project)
    }

    pub(super) async fn create_project(
        &self,
        name: String,
        icon: String,
        description: Option<String>,
        path: PathBuf,
    ) -> std::result::Result<svode_runtime::projects::SpaceInfo, AppError> {
        let created = self
            .create_project_result::<AppError>(
                svode_core::project::root::ProjectCreate {
                    path,
                    name: Some(name),
                    icon: Some(icon),
                    description,
                },
                async { Ok(()) },
            )
            .await?;
        svode_runtime::project_provisioning::project_created_info(created)
    }

    // Same provisioning lock and path/native lease for both operation
    // vocabularies. Keep the domain error exact for the shared ToolHost.
    pub(super) async fn create_project_result<E>(
        &self,
        mut request: svode_core::project::root::ProjectCreate,
        check_origin: impl std::future::Future<Output = std::result::Result<(), E>> + Send,
    ) -> std::result::Result<svode_core::project::root::ProjectCreated, E>
    where
        E: From<AppError> + From<svode_core::project::ProjectError>,
    {
        let path = request.path.clone();
        let _gate = self.provisioning.lock().await;
        let existing = svode_core::project::root::check_create_target(&path)?;
        let (_preparing, _lease) = self.prepare_path(&path)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let mut topology = self
            .placement
            .projects()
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
            let claim = self.owner.claim_project(&path).map_err(AppError::from)?;
            let path = match registry::find_by_path(self.placement.identity().config_dir(), &path) {
                Ok(entry) => PathBuf::from(entry.path),
                Err(registry::RegistryError::NotRegistered) => path,
                Err(error) => return Err(AppError::from(error).into()),
            };
            claim.validate(&path).map_err(AppError::from)?;
            let held = self.placement.projects().preparation_claim(&path, claim)?;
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
        let project = svode_core::project::root::create_checked(
            self.placement.git_runtime(),
            self.placement.git_service().as_ref(),
            Some(self.placement.identity().config_dir()),
            request,
            guard,
        )
        .await?;
        drop(claim);
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(topology) = topology {
            topology.finish_creation(&project).await?;
        }
        Ok(project)
    }

    pub(super) async fn clone_project(
        &self,
        url: &str,
        path: &Path,
        progress: Option<&svode_runtime::stream::Stream>,
        authority: CallerAuthority,
    ) -> std::result::Result<svode_runtime::projects::SpaceInfo, AppError> {
        let _gate = self.provisioning.lock().await;
        let (preparing, lease) = self.prepare_path(path)?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let mut topology = self
            .placement
            .projects()
            .begin_protected_topology(&admission_path(path))
            .await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(topology) = topology.as_mut() {
            topology.reserve_new_root()?;
        }
        let (project, cloned_children) = svode_runtime::project_provisioning::clone(
            self.placement.git_runtime(),
            self.placement.git_service(),
            self.placement.identity().config_dir(),
            url,
            path,
            progress,
            if authority.is_local() {
                svode_runtime::project_provisioning::CloneRegistration::BeforeRepairs
            } else {
                svode_runtime::project_provisioning::CloneRegistration::AfterRepairs
            },
            topology.as_ref().and_then(|change| change.reserved_root()),
            || {
                let claim = self.owner.claim_project(path)?;
                let preparation = if authority.is_local() {
                    Some(
                        self.placement
                            .projects()
                            .preparation_claim(path, claim.clone())?,
                    )
                } else {
                    None
                };
                Ok((claim, preparation))
            },
            || {},
        )
        .await?;
        if let Some(mut topology) = topology {
            topology.accept_cloned_children(cloned_children)?;
            topology.finish().await?;
        }
        drop(lease);
        drop(preparing);
        drop(_gate);
        // The existing opening owner records approvals and serves the new
        // clone. The background LFS materializer needs that exact served
        // project address. A later window opening attaches to this claim.
        let address = self
            .placement
            .identity()
            .local_project_address(project.id.clone());
        match self
            .select(
                ProjectSelection::Registered { address },
                authority,
                false,
                None,
            )
            .await
        {
            Ok(LocalSelectionOutcome::Opened { .. }) => {
                if let Ok(root) = path.canonicalize() {
                    self.placement
                        .download_lfs(svode_core::index::IndexKey::Root(root));
                }
            }
            Ok(LocalSelectionOutcome::ConfigUnreadable { .. }) => {}
            Err(error) => {
                tracing::warn!(?error, "clone registered but could not start its service")
            }
        }
        Ok(project)
    }

    async fn open_project(
        &self,
        path: PathBuf,
        expected: Option<&str>,
        prepare: bool,
        approve: impl FnOnce(&str) -> std::result::Result<(), AppError>,
    ) -> std::result::Result<ProjectAddress, AppError> {
        let path = path.canonicalize()?;
        if prepare {
            svode_runtime::project_provisioning::read_registered_config(&path)?;
        } else {
            space_config::read(&path)?;
        }
        let mut hosted = self.hosted.lock().await;
        let host = self.placement.identity();
        let config = host.config_dir();
        let opened = !self.placement.serves(&path);
        if opened {
            let claim = self.owner.claim_project(&path)?;
            if let Some(id) = expected {
                check_registration(config, &path, Some(id))?;
            } else {
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                self.register_existing_protected_source(&path).await?;
                registered(config, &path)?;
            }
            if prepare {
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                let topology = self
                    .placement
                    .projects()
                    .begin_protected_topology(&path)
                    .await?;
                let _preparation = self
                    .placement
                    .projects()
                    .preparation_claim(&path, claim.clone())?;
                svode_runtime::project_provisioning::prepare_project(
                    self.placement.git_runtime(),
                    self.placement.git_service(),
                    &path,
                )
                .await?;
                #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                if let Some(topology) = topology {
                    topology.finish().await?;
                }
            }
            self.open_claimed(&path, claim).await?;
        }
        let result = check_registration(config, &path, expected).and_then(|id| {
            if !self.placement.projects().startup_allows_path(&path) {
                return Err(AppError::PathNotAccessible(path.display().to_string()));
            }
            approve(&id)?;
            Ok(id)
        });
        match result {
            Ok(id) => {
                if opened {
                    hosted.insert(
                        id.clone(),
                        HostedProject {
                            root: path,
                            #[cfg(unix)]
                            transient: true,
                        },
                    );
                }
                Ok(host.local_project_address(id))
            }
            Err(error) => {
                if opened {
                    self.placement
                        .projects()
                        .close_project(&self.placement, &path, false)
                        .await;
                }
                Err(error)
            }
        }
    }

    pub(super) async fn remove_project(
        &self,
        lifecycle: &svode_runtime::lifecycle::Lifecycle,
        address: ProjectAddress,
        delete_files: bool,
    ) -> std::result::Result<(), AppError> {
        let host = self.placement.identity();
        let _startup = try_lock_startup(host.config_dir())
            .await
            .map_err(AppError::from)?;
        let mut hosted = self.hosted.lock().await;
        let id = address.project_id.clone();
        let entry = host
            .resolve_project(&address)
            .map_err(|error| AppError::General(error.to_string()))?;
        let expected_path = entry.path;
        let registered_path = PathBuf::from(&expected_path);
        let project = match registered_path.canonicalize() {
            Ok(path) => {
                if hosted.get(&id).is_some_and(|hosted| hosted.root != path) {
                    return Err(AppError::PathNotAccessible(id));
                }
                path
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => hosted
                .get(&id)
                .map(|hosted| hosted.root.clone())
                .unwrap_or(registered_path),
            Err(error) => return Err(error.into()),
        };
        // Do not wait through accepted same-project preparation and then
        // reinterpret the removal. Different projects keep their normal
        // retirement path independently of the provisioning mutex.
        let (mut retirement, _removing) = {
            let mut work = self.path_work.lock().unwrap();
            let key = admission_path(&project);
            let retirement = lifecycle.begin_project_retirement(address.clone(), &project)?;
            if work.preparing.as_ref() == Some(&key) {
                // A newly registered folder/clone may not have had a
                // maintenance lease at the start of provisioning yet.
                return Err(AppError::General(
                    "The project is still being prepared on this host.".into(),
                ));
            }
            work.removing = Some(key);
            (retirement, RemovingPath(self.path_work.clone()))
        };
        // A registration can outlast service or its directory. Never open
        // it just to remove it; retain or acquire the exclusive project claim.
        let claim = if project.exists() {
            Some(self.owner.claim_project(&project)?)
        } else {
            None
        };
        if delete_files && project.exists() {
            self.placement.authorize_repository(&project).await?;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        // Preflight complete cut before touching selection/service or index
        // resources. Closing the project's current service consumes its
        // lifecycle gate, so reacquire exact topology after the close.
        drop(
            self.placement
                .projects()
                .begin_protected_topology(&project)
                .await?,
        );
        #[cfg(unix)]
        let previous = service::remove_selection(&_startup, host, &id)
            .map_err(|error| AppError::Storage(error.to_string()))?;
        if hosted.contains_key(&id)
            || self
                .placement
                .projects()
                .project_for_path(&project)
                .as_ref()
                == Some(&project)
        {
            self.placement
                .projects()
                .close_project(&self.placement, &project, false)
                .await;
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        let topology = match self
            .placement
            .projects()
            .begin_protected_topology(&project)
            .await
        {
            Ok(topology) => topology,
            Err(error) => {
                #[cfg(unix)]
                if let Some(previous) = previous
                    && let Err(restore) = service::restore_selection(&_startup, previous)
                {
                    tracing::warn!(%restore, "could not restore project approval after topology refusal");
                }
                return Err(error);
            }
        };
        let config = host.config_dir().to_path_buf();
        let id_owned = id.clone();
        let expected_project = project.clone();
        let result = tokio::task::spawn_blocking(move || -> std::result::Result<(), AppError> {
            if let Some(claim) = &claim {
                claim.validate(&expected_project)?;
                let recorded = Path::new(&expected_path);
                if recorded.exists() && recorded.canonicalize()? != expected_project {
                    return Err(AppError::PathNotAccessible(expected_path));
                }
            } else if Path::new(&expected_path).exists() {
                // A fresh directory appeared since admission. It has not
                // been claimed by this operation.
                return Err(AppError::FileAlreadyExists(expected_path));
            }
            svode_core::project::root::delete_registered(
                &config,
                &id_owned,
                Some(&expected_path),
                delete_files,
            )?;
            Ok(())
        })
        .await
        .map_err(|error| AppError::General(format!("Project removal failed: {error}")))
        .and_then(|result| result);
        if let Err(error) = result {
            #[cfg(unix)]
            if let Some(previous) = previous {
                if let Err(restore) = service::restore_selection(&_startup, previous) {
                    tracing::warn!(%restore, "could not restore project approval after removal failure");
                }
            }
            // Re-open is an explicit user action on failure; do not resume
            // writers while the failed filesystem operation may be partial.
            return Err(error);
        }
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(topology) = topology {
            topology.finish().await?;
        }
        hosted.remove(&id);
        retirement.commit();
        self.placement.terminals().forget_retired_project(&address);
        self.placement
            .signals()
            .publish(&svode_runtime::signals::Signal::Project(
                svode_runtime::signals::ProjectSignal::ProjectRetired {
                    project_path: svode_core::system_path::user_facing_path(&project),
                },
            ));
        Ok(())
    }

    pub(super) async fn open_startup_project(
        &self,
        path: &Path,
        claim: ProjectLease,
    ) -> std::result::Result<(), AppError> {
        let mut hosted = self.hosted.lock().await;
        let id = check_registration(self.placement.identity().config_dir(), path, None)?;
        self.open_claimed(path, claim).await?;
        hosted.insert(
            id,
            HostedProject {
                root: path.to_path_buf(),
                #[cfg(unix)]
                transient: false,
            },
        );
        Ok(())
    }

    async fn open_claimed(
        &self,
        path: &Path,
        claim: ProjectLease,
    ) -> std::result::Result<(), AppError> {
        let projects = self.placement.projects();
        if let Err(error) = projects
            .open_claimed_project(&self.placement, path, claim)
            .await
        {
            projects.close_project(&self.placement, path, false).await;
            return Err(error);
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(super) async fn reap(&self) -> Result<()> {
        let approved = service::Config::read(self.placement.identity().config_dir())?.projects;
        let mut hosted = self.hosted.lock().await;
        for (id, project) in hosted.iter_mut() {
            if approved.contains(id) {
                project.transient = false;
            }
        }
        let departing = hosted
            .iter()
            .filter(|(id, project)| project.transient && !approved.contains(*id))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in departing {
            let path = hosted
                .remove(&id)
                .expect("entry selected from this owner")
                .root;
            self.placement
                .projects()
                .close_project(&self.placement, &path, false)
                .await;
        }
        Ok(())
    }
}

fn registered(config: &Path, path: &Path) -> std::result::Result<String, AppError> {
    Ok(match registry::find_by_path(config, path) {
        Ok(entry) => entry.id,
        Err(registry::RegistryError::NotRegistered) => registry::register(config, path)?,
        Err(error) => return Err(error.into()),
    })
}

fn check_registration(
    config: &Path,
    path: &Path,
    expected: Option<&str>,
) -> std::result::Result<String, AppError> {
    let entry = registry::find_by_path(config, path).map_err(|error| match expected {
        Some(id) => registry_error(error, id),
        None => error.into(),
    })?;
    if let Some(id) = expected
        && id != entry.id
    {
        return Err(AppError::SpaceNotFound(id.to_owned()));
    }
    Ok(entry.id)
}

fn registry_error(error: registry::RegistryError, id: &str) -> AppError {
    match error {
        registry::RegistryError::NotRegistered => AppError::SpaceNotFound(id.to_owned()),
        error => error.into(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::admission_path;

    #[test]
    fn admission_key_is_stable_across_missing_alias_parent_creation_and_removal() {
        let fixture = tempfile::tempdir().unwrap();
        let physical = fixture.path().join("physical");
        let alias = fixture.path().join("alias");
        std::fs::create_dir(&physical).unwrap();
        std::os::unix::fs::symlink(&physical, &alias).unwrap();
        let through_alias = alias.join("new/project");
        let expected = physical.canonicalize().unwrap().join("new/project");
        assert_eq!(admission_path(&through_alias), expected);
        std::fs::create_dir_all(&through_alias).unwrap();
        assert_eq!(admission_path(&through_alias), expected);
        std::fs::remove_dir_all(physical.join("new")).unwrap();
        assert_eq!(admission_path(&through_alias), expected);
    }
}
