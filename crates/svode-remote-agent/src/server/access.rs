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
    transient: Arc<Mutex<BTreeMap<String, PathBuf>>>,
}

impl ProjectAccess {
    pub(super) fn new(placement: ProjectPlacement, owner: LocalOwner) -> Self {
        Self {
            placement,
            owner,
            transient: Arc::default(),
        }
    }

    pub(super) async fn open(
        &self,
        path: PathBuf,
    ) -> std::result::Result<ProjectAddress, AppError> {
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
        Ok(self
            .open_project(path, expected.as_deref(), |id| {
                service::record_selection(&startup, host, id)
                    .map_err(|error| AppError::Storage(error.to_string()))
            })
            .await?)
    }

    async fn open_project(
        &self,
        path: PathBuf,
        expected: Option<&str>,
        approve: impl FnOnce(&str) -> std::result::Result<(), AppError>,
    ) -> std::result::Result<ProjectAddress, AppError> {
        let path = path.canonicalize()?;
        space_config::read(&path)?;
        let mut transient = self.transient.lock().await;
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
                    transient.insert(id.clone(), path);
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

    pub(super) async fn open_claimed(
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
        let mut transient = self.transient.lock().await;
        for (id, path) in std::mem::take(&mut *transient) {
            if !approved.contains(&id) {
                self.placement
                    .projects()
                    .close_project(&self.placement, &path, false)
                    .await;
            }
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
