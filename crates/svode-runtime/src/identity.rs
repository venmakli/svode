//! Identity and project addresses shared by both runtime placements.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use svode_core::page::{PageSourceError, ResolvedSpaceTarget, resolve_space_target};
use svode_core::project::registry::{self, ProjectRegistry, RegistryEntry, RegistryError};
use svode_core::runtime::identity::{IdentityError, ProfileSnapshot, RuntimeIdentity};
use uuid::Uuid;

use crate::outcomes::OperationOutcomes;
use crate::{Connection, Projection};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectAddress {
    pub machine_id: Uuid,
    pub project_id: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ProjectAddressError {
    #[error("The project address belongs to another machine")]
    WrongMachine,
    #[error(transparent)]
    Registry(#[from] RegistryError),
    #[error(transparent)]
    Space(#[from] PageSourceError),
}

pub struct RuntimeHost {
    config_dir: PathBuf,
    identity: RuntimeIdentity,
    pub(crate) outcomes: OperationOutcomes,
}

impl RuntimeHost {
    pub fn open(config_dir: &Path) -> Result<Self, IdentityError> {
        Ok(Self {
            config_dir: config_dir.to_path_buf(),
            identity: RuntimeIdentity::load(config_dir)?,
            outcomes: OperationOutcomes::default(),
        })
    }

    pub fn identity(&self) -> &RuntimeIdentity {
        &self.identity
    }

    pub fn embedded_connection(&self) -> Connection {
        Connection::authenticated(Projection::Interface, self.identity.owner())
    }

    /// Current profile source at admission; the version owner must snapshot it
    /// at the start of managed work (never re-read it during a later commit).
    pub fn caller_author_profile(
        &self,
        connection: &Connection,
    ) -> Result<Option<ProfileSnapshot>, IdentityError> {
        match connection.author_source() {
            crate::AuthorSource::GitConfig => Ok(None),
            crate::AuthorSource::ParticipantProfile => self
                .identity
                .read_owner_profile(self.config_dir(), connection.identity())
                .map(Some),
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn projects(&self) -> Result<ProjectRegistry, RegistryError> {
        registry::read(&self.config_dir)
    }

    pub fn local_project_address(&self, project_id: String) -> ProjectAddress {
        ProjectAddress {
            machine_id: self.identity.machine.id,
            project_id,
        }
    }

    /// Resolve a project registry address. The accepting placement separately
    /// admits projects according to its serving and connection access policy.
    pub fn resolve_project(
        &self,
        address: &ProjectAddress,
    ) -> Result<RegistryEntry, ProjectAddressError> {
        if address.machine_id != self.identity.machine.id {
            return Err(ProjectAddressError::WrongMachine);
        }
        Ok(registry::resolve_id(&self.config_dir, &address.project_id)?)
    }

    pub fn resolve_space(
        &self,
        address: &ProjectAddress,
        space_id: Option<&str>,
    ) -> Result<ResolvedSpaceTarget, ProjectAddressError> {
        let project = self.resolve_project(address)?;
        Ok(resolve_space_target(Path::new(&project.path), space_id)?)
    }
}
