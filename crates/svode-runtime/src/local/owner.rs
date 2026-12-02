use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::identity::RuntimeHost;

use super::{CONNECT_TIMEOUT, LocalError, RETRY_INTERVAL, StateDir, try_exclusive};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Desktop,
    Standalone,
}

impl fmt::Display for Placement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Desktop => "Svode Desktop on this machine",
            Self::Standalone => "the local standalone runtime",
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerIdentity {
    pub placement: Placement,
    pub instance_id: Uuid,
}

/// One instance's exclusive project claims. Multiple consumers in this
/// instance hold the same lease until the last active consumer leaves.
#[derive(Clone)]
pub struct LocalOwner(Arc<Instance>);

struct Instance {
    dir: StateDir,
    identity: OwnerIdentity,
    projects: Mutex<HashMap<Folder, Weak<Claim>>>,
    liveness: File,
    election: Option<File>,
}

impl Drop for Instance {
    fn drop(&mut self) {
        // A child between fork and exec can still hold the same file
        // description. Closing the parent descriptor alone would keep it locked.
        let _ = self.liveness.unlock();
        if let Some(election) = &self.election {
            let _ = election.unlock();
        }
    }
}

/// A project remains owned throughout opening, service and live work.
#[derive(Clone)]
pub struct ProjectLease {
    _claim: Arc<Claim>,
}

impl ProjectLease {
    /// Recheck that the registered directory still has this physical owner.
    pub fn validate(&self, project: &Path) -> Result<(), LocalError> {
        if Folder::read(project)? != self._claim.folder {
            return Err(LocalError::WrongProject(project.to_path_buf()));
        }
        Ok(())
    }
}

struct Claim {
    folder: Folder,
    file: File,
    _instance: Arc<Instance>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Release the project's lock before dropping its instance evidence.
        let _ = self.file.unlock();
    }
}

/// The physical directory is the project, regardless of registry aliases,
/// symlink paths, spelling on a case-insensitive filesystem or renames.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Folder {
    device: u64,
    inode: u64,
}

impl Folder {
    fn read(project: &Path) -> Result<Self, LocalError> {
        let info = fs::metadata(project)?;
        if !info.is_dir() {
            return Err(LocalError::UnknownOwner(project.to_path_buf()));
        }
        Ok(Self {
            device: info.dev(),
            inode: info.ino(),
        })
    }

    fn lock_name(self) -> String {
        format!("p-{:x}-{:x}", self.device, self.inode)
    }
}

impl LocalOwner {
    /// The embedded runtime has its own instance evidence and shares the
    /// project namespace with the separately elected runtime.
    pub fn embedded(host: &RuntimeHost) -> Result<Self, LocalError> {
        let dir = StateDir::open(host.config_dir())?;
        Self::new(host, dir, Placement::Desktop, None)
    }

    pub(super) fn new(
        host: &RuntimeHost,
        dir: StateDir,
        placement: Placement,
        election: Option<File>,
    ) -> Result<Self, LocalError> {
        let instance_id = host.identity().instance_id;
        let liveness = dir.lock_file(&instance_file(instance_id), true)?;
        if !try_exclusive(&liveness)? {
            return Err(LocalError::DuplicateInstance(instance_id));
        }
        Ok(Self(Arc::new(Instance {
            dir,
            identity: OwnerIdentity {
                placement,
                instance_id,
            },
            projects: Mutex::default(),
            liveness,
            election,
        })))
    }

    pub fn identity(&self) -> OwnerIdentity {
        self.0.identity
    }

    pub(super) fn uid(&self) -> u32 {
        self.0.dir.uid
    }

    /// Open the same persistent instance file used by its owner. An absent
    /// or unreadable file leaves the outcome unknown to the caller.
    pub fn instance_alive(&self, instance: Uuid) -> Result<bool, LocalError> {
        let file = self.0.dir.lock_file(&instance_file(instance), false)?;
        Ok(!try_exclusive(&file)?)
    }

    pub fn claim_project(&self, project: &Path) -> Result<ProjectLease, LocalError> {
        let key = Folder::read(project)?;
        let mut projects = self.0.projects.lock().unwrap();
        if let Some(claim) = projects.get(&key).and_then(Weak::upgrade) {
            let lease = ProjectLease { _claim: claim };
            lease.validate(project)?;
            return Ok(lease);
        }
        projects.retain(|_, claim| claim.strong_count() > 0);

        let _transaction = self.ownership_transaction()?;
        let mut file = self.0.dir.lock_file(&key.lock_name(), true)?;
        if !try_exclusive(&file)? {
            return Err(LocalError::ProjectOwned(self.read_owner(&file, project)?));
        }
        // Validate the folder again before publishing a claim reached by a
        // mutable path. The lock belongs to the original directory inode.
        if Folder::read(project)? != key {
            return Err(LocalError::UnknownOwner(project.to_path_buf()));
        }
        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        let evidence = serde_json::to_vec(&self.0.identity).map_err(std::io::Error::other)?;
        file.write_all(&evidence)?;
        let claim = Arc::new(Claim {
            folder: key,
            file,
            _instance: self.0.clone(),
        });
        projects.insert(key, Arc::downgrade(&claim));
        Ok(ProjectLease { _claim: claim })
    }

    /// Get proof of the current owner. Free means the file was lockable at
    /// observation time. The caller still claims before starting work.
    pub fn project_owner(&self, project: &Path) -> Result<Option<OwnerIdentity>, LocalError> {
        let key = Folder::read(project)?;
        let _transaction = self.ownership_transaction()?;
        let file = self.0.dir.lock_file(&key.lock_name(), true)?;
        if try_exclusive(&file)? {
            return Ok(None);
        }
        self.read_owner(&file, project).map(Some)
    }

    fn read_owner(&self, file: &File, project: &Path) -> Result<OwnerIdentity, LocalError> {
        let unknown = || LocalError::UnknownOwner(project.to_path_buf());
        let mut evidence = Vec::new();
        const EVIDENCE_LIMIT: usize = 1024;
        file.take((EVIDENCE_LIMIT + 1) as u64)
            .read_to_end(&mut evidence)
            .map_err(|_| unknown())?;
        if evidence.len() > EVIDENCE_LIMIT {
            return Err(unknown());
        }
        let owner: OwnerIdentity = serde_json::from_slice(&evidence).map_err(|_| unknown())?;
        if !matches!(self.instance_alive(owner.instance_id), Ok(true)) {
            return Err(unknown());
        }
        Ok(owner)
    }

    /// Serialize acquiring a project lock and publishing its owner with
    /// inspecting a busy lock. After a crash stale bytes are irrelevant if
    /// the project lock is free.
    fn ownership_transaction(&self) -> Result<File, LocalError> {
        let file = self.0.dir.lock_file("p", true)?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            if try_exclusive(&file)? {
                return Ok(file);
            }
            if Instant::now() >= deadline {
                return Err(LocalError::OwnershipBusy);
            }
            std::thread::sleep(RETRY_INTERVAL);
        }
    }
}

fn instance_file(instance: Uuid) -> String {
    format!("i-{}", instance.simple())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releasing_the_last_owner_unlocks_descriptors_still_inherited_by_a_child() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let host = RuntimeHost::open(&config).unwrap();
        let directory = StateDir::open(&config).unwrap();
        let election = directory.lock_file("d", true).unwrap();
        assert!(try_exclusive(&election).unwrap());
        let observer_election = directory.lock_file("d", false).unwrap();
        let owner =
            LocalOwner::new(&host, directory, Placement::Standalone, Some(election)).unwrap();
        let instance = owner.identity().instance_id;
        let observer_host = RuntimeHost::open(&config).unwrap();
        let observer = LocalOwner::embedded(&observer_host).unwrap();

        // A cloned descriptor shares the same file description, as on fork.
        let _inherited_liveness = owner.0.liveness.try_clone().unwrap();
        let _inherited_election = owner.0.election.as_ref().unwrap().try_clone().unwrap();
        let lease = owner.claim_project(&project).unwrap();
        let _inherited_project = lease._claim.file.try_clone().unwrap();
        assert!(matches!(
            observer.claim_project(&project),
            Err(LocalError::ProjectOwned(_))
        ));
        drop(lease);
        assert!(observer.claim_project(&project).is_ok());

        assert!(observer.instance_alive(instance).unwrap());
        assert!(!try_exclusive(&observer_election).unwrap());
        drop(owner);
        assert!(!observer.instance_alive(instance).unwrap());
        assert!(try_exclusive(&observer_election).unwrap());
    }
}
