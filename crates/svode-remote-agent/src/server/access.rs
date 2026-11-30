//! Project ownership shared by startup and explicit local openings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use svode_core::{project::registry, space_config};
use svode_runtime::error::AppError;
use svode_runtime::identity::ProjectAddress;
use svode_runtime::local::{LocalOwner, ProjectLease};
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
        let path = path.canonicalize()?;
        space_config::read(&path)?;
        let mut transient = self.transient.lock().await;
        if !self.placement.serves(&path) {
            let claim = self.owner.claim_project(&path)?;
            let config = self.placement.identity().config_dir();
            let id = registered(config, &path)?;
            self.open_claimed(&path, claim).await?;
            transient.insert(id, path.clone());
        }
        let host = self.placement.identity();
        let id = registry::find_by_path(host.config_dir(), &path)?.id;
        Ok(host.local_project_address(id))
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
