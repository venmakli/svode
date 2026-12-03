//! Project ownership shared by startup and explicit local openings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use svode_core::{project::registry, space_config};
use svode_runtime::RuntimeError;
use svode_runtime::error::AppError;
use svode_runtime::identity::{ProjectAddress, ProjectAddressError};
use svode_runtime::local::{LocalOwner, ProjectLease, try_lock_startup};
use svode_runtime::project_open::ProjectSelection;
use tokio::sync::Mutex;

use super::{Result, project_host::ProjectPlacement, service};

#[derive(Clone)]
pub(super) struct ProjectAccess {
    placement: ProjectPlacement,
    owner: LocalOwner,
    hosted: Arc<Mutex<BTreeMap<String, HostedProject>>>,
    provisioning: Arc<Mutex<()>>,
    preparing_path: Arc<std::sync::Mutex<Option<PathBuf>>>,
}

struct HostedProject {
    root: PathBuf,
    // Startup projects already have an explicit lifetime; a selected
    // project follows service approvals once its temporary access ends.
    transient: bool,
}

struct PreparingPath(Arc<std::sync::Mutex<Option<PathBuf>>>);

impl Drop for PreparingPath {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = None;
    }
}

impl ProjectAccess {
    pub(super) fn new(placement: ProjectPlacement, owner: LocalOwner) -> Self {
        Self {
            placement,
            owner,
            hosted: Arc::default(),
            provisioning: Arc::default(),
            preparing_path: Arc::default(),
        }
    }

    pub(super) async fn open(
        &self,
        path: PathBuf,
    ) -> std::result::Result<ProjectAddress, AppError> {
        if self.is_preparing(&path) {
            return Err(AppError::General(
                "The project is still being prepared on this host.".into(),
            ));
        }
        self.open_project(path, None, |_| Ok(())).await
    }

    pub(super) async fn select(
        &self,
        selection: ProjectSelection,
    ) -> std::result::Result<ProjectAddress, RuntimeError> {
        let host = self.placement.identity();
        // Local startup commands already hold this lock when calling the
        // legacy open operation. Owner selection takes it before project access.
        let startup = try_lock_startup(host.config_dir())
            .await
            .map_err(AppError::from)?;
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
                (PathBuf::from(entry.path), Some(address.project_id))
            }
        };
        if self.is_preparing(&path) {
            return Err(AppError::General(
                "The project is still being prepared on this host.".into(),
            )
            .into());
        }
        Ok(self
            .open_project(path, expected.as_deref(), |id| {
                service::record_selection(&startup, host, id)
                    .map_err(|error| AppError::Storage(error.to_string()))
            })
            .await?)
    }

    fn prepare_path(&self, path: &Path) -> PreparingPath {
        *self.preparing_path.lock().unwrap() = Some(path.to_path_buf());
        PreparingPath(self.preparing_path.clone())
    }

    fn is_preparing(&self, path: &Path) -> bool {
        self.preparing_path
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|active| {
                active == path
                    || active
                        .canonicalize()
                        .ok()
                        .zip(path.canonicalize().ok())
                        .is_some_and(|(a, b)| a == b)
            })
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

    pub(super) async fn create_project(
        &self,
        name: String,
        icon: String,
        description: Option<String>,
        path: PathBuf,
    ) -> std::result::Result<svode_runtime::projects::SpaceInfo, AppError> {
        let _gate = self.provisioning.lock().await;
        let _preparing = self.prepare_path(&path);
        let _lease = self.existing_lease(&path)?;
        // Existing folders can be initialized, as in Desktop. Respect any
        // other runtime's existing claim before touching their files.
        let claim = if path.is_dir() {
            Some(self.owner.claim_project(&path)?)
        } else {
            None
        };
        let project = svode_runtime::project_provisioning::create(
            self.placement.git_runtime(),
            self.placement.git_service(),
            self.placement.identity().config_dir(),
            name,
            icon,
            description,
            path,
        )
        .await?;
        drop(claim);
        Ok(project)
    }

    pub(super) async fn clone_project(
        &self,
        url: &str,
        path: &Path,
        progress: Option<&svode_runtime::stream::Stream>,
    ) -> std::result::Result<svode_runtime::projects::SpaceInfo, AppError> {
        let _gate = self.provisioning.lock().await;
        let preparing = self.prepare_path(path);
        let _lease = self.existing_lease(path)?;
        let project = svode_runtime::project_provisioning::clone(
            self.placement.git_runtime(),
            self.placement.git_service(),
            self.placement.identity().config_dir(),
            url,
            path,
            progress,
            svode_runtime::project_provisioning::CloneRegistration::AfterRepairs,
            || Ok(self.owner.claim_project(path)?),
            || {},
        )
        .await?;
        drop(preparing);
        // The existing opening owner records approvals and serves the new
        // clone. The background LFS materializer needs that exact served
        // project address. A later window opening attaches to this claim.
        let address = self
            .placement
            .identity()
            .local_project_address(project.id.clone());
        if let Err(error) = self.select(ProjectSelection::Registered { address }).await {
            tracing::warn!(?error, "clone registered but could not start its service");
        } else if let Ok(root) = path.canonicalize() {
            self.placement
                .download_lfs(svode_core::index::IndexKey::Root(root));
        }
        Ok(project)
    }

    async fn open_project(
        &self,
        path: PathBuf,
        expected: Option<&str>,
        approve: impl FnOnce(&str) -> std::result::Result<(), AppError>,
    ) -> std::result::Result<ProjectAddress, AppError> {
        let path = path.canonicalize()?;
        space_config::read(&path)?;
        let mut hosted = self.hosted.lock().await;
        let host = self.placement.identity();
        let config = host.config_dir();
        let opened = !self.placement.serves(&path);
        if opened {
            let claim = self.owner.claim_project(&path)?;
            if let Some(id) = expected {
                check_registration(config, &path, Some(id))?;
            } else {
                registered(config, &path)?;
            }
            self.open_claimed(&path, claim).await?;
        }
        let result = check_registration(config, &path, expected).and_then(|id| {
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
        let startup = try_lock_startup(host.config_dir())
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
        let mut retirement = lifecycle.begin_project_retirement(address.clone(), &project)?;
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
        let previous = service::remove_selection(&startup, host, &id)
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
            if let Some(previous) = previous {
                if let Err(restore) = service::restore_selection(&startup, previous) {
                    tracing::warn!(%restore, "could not restore project approval after removal failure");
                }
            }
            // Re-open is an explicit user action on failure; do not resume
            // writers while the failed filesystem operation may be partial.
            return Err(error);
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
