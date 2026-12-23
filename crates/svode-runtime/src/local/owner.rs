use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::{identity::RuntimeHost, locked_file::LockedFile};

use super::platform::{Folder, StateDir};
use super::{CONNECT_TIMEOUT, LocalError, OwnerIdentity, Placement, RETRY_INTERVAL, try_exclusive};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Debug, thiserror::Error)]
pub enum ProjectStartupError {
    #[error(transparent)]
    Ownership(#[from] LocalError),
    #[error(transparent)]
    Source(#[from] crate::routine_execution::attempt::RoutineAttemptError),
    #[error(transparent)]
    Store(#[from] svode_core::routines::RoutineStoreError),
    #[error(transparent)]
    Git(#[from] svode_core::git::GitError),
    #[error("Cannot verify the project or installation")]
    Unverified,
    #[error("Cannot access the project or installation: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod bootstrap;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use bootstrap::{
    FirstOpenMode, prepare_controlled_installed_generation, prepare_installed_first_open,
};

/// One instance's exclusive project claims. Multiple consumers in this
/// instance hold the same lease until the last active consumer leaves.
#[derive(Clone)]
pub struct LocalOwner(Arc<Instance>);

/// The actual elected local owner at Agent listener binding. Retaining
/// this evidence cannot retain the instance lock or any project claim.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) struct AgentOwnerWitness(Weak<Instance>);

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl AgentOwnerWitness {
    pub(super) fn same_owner(&self, owner: &LocalOwner) -> bool {
        self.0.ptr_eq(&Arc::downgrade(&owner.0))
    }

    pub(super) fn is_present(&self) -> bool {
        self.0.strong_count() != 0
    }
}

struct Instance {
    // Release ownership before the platform state directory handle.
    _liveness: LockedFile,
    _election: Option<(&'static str, Arc<LockedFile>)>,
    short_binding: Option<bootstrap::HeldFile>,
    dir: StateDir,
    identity: OwnerIdentity,
    physical_folders: Option<(Folder, Folder)>,
    projects: Mutex<HashMap<Folder, Weak<Claim>>>,
}

/// A project remains owned throughout opening, service and live work.
#[derive(Clone)]
pub struct ProjectLease {
    _claim: Arc<Claim>,
}

/// Weak generation of the existing physical claim; never extends its
/// lock or instance lifetime, even during comparison.
#[derive(Clone)]
pub(crate) struct ProjectLeaseWitness(Weak<Claim>);

impl ProjectLease {
    pub(crate) fn is_standalone(&self) -> bool {
        self._claim._instance.identity.placement == Placement::Standalone
    }

    pub(crate) fn observe_generation(&self) -> ProjectLeaseWitness {
        ProjectLeaseWitness(Arc::downgrade(&self._claim))
    }

    pub(crate) fn matches_generation(&self, witness: &ProjectLeaseWitness) -> bool {
        witness.0.ptr_eq(&Arc::downgrade(&self._claim))
    }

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
    // Fields drop in declaration order: release the project's lock before
    // releasing its instance evidence.
    _file: LockedFile,
    _instance: Arc<Instance>,
}

impl LocalOwner {
    /// The embedded runtime has its own instance evidence and shares the
    /// project namespace with the separately elected runtime.
    pub fn embedded(host: &RuntimeHost) -> Result<Self, LocalError> {
        let dir = StateDir::open(host.config_dir())?;
        Self::new(host, dir, Placement::Desktop, None, None)
    }

    fn new(
        host: &RuntimeHost,
        dir: StateDir,
        placement: Placement,
        election: Option<(&'static str, Arc<LockedFile>)>,
        short_binding: Option<bootstrap::HeldFile>,
    ) -> Result<Self, LocalError> {
        // Publish and inspect instance evidence under the same transaction.
        // A temporary lock acquired by an observer is not a live owner.
        let _transaction = ownership_transaction(&dir)?;
        let physical_folders = || -> Result<_, LocalError> {
            Ok((Folder::read(host.config_dir())?, dir.physical_folder()?))
        };
        #[cfg(unix)]
        let physical_folders = Some(physical_folders()?);
        // A configured Windows volume may not expose FileIdInfo. Preserve
        // ordinary ownership; only the prepared physical observation refuses.
        #[cfg(windows)]
        let physical_folders = physical_folders().ok();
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
            physical_folders,
            projects: Mutex::default(),
            _liveness: LockedFile::new(liveness),
            _election: election,
            short_binding,
        })))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn elect_for_test(host: &RuntimeHost) -> Result<Self, LocalError> {
        let dir = StateDir::open(host.config_dir())?;
        dir.lock_file("d", true)?;
        try_elect(host, &dir)?.ok_or(LocalError::OwnershipBusy)
    }

    pub fn identity(&self) -> OwnerIdentity {
        self.0.identity
    }

    /// Catalogue diagnostics need the actual elected owner even when
    /// the registry cannot be verified.
    pub(crate) fn verify_catalogue_owner(&self, host: &RuntimeHost) -> Result<(), LocalError> {
        self.verified_namespace(host, host.config_dir()).map(|_| ())
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) fn observe_agent_accepting_owner(
        &self,
        host: &RuntimeHost,
    ) -> Result<AgentOwnerWitness, LocalError> {
        self.verified_namespace(host, host.config_dir())?;
        Ok(AgentOwnerWitness(Arc::downgrade(&self.0)))
    }

    #[cfg(unix)]
    pub(super) fn uid(&self) -> u32 {
        self.0.dir.uid
    }

    /// Open the same persistent instance file used by its owner. An absent
    /// or unreadable file leaves the outcome unknown to the caller.
    pub fn instance_alive(&self, instance: Uuid) -> Result<bool, LocalError> {
        instance_alive(&self.0.dir, instance)
    }

    // Recheck the installation and the standalone instance leases even for
    // discovery of old sources whose project claim cannot be established.
    fn verified_namespace(
        &self,
        host: &RuntimeHost,
        subject: &Path,
    ) -> Result<(StateDir, Folder, Folder), LocalError> {
        let unknown = || LocalError::UnknownOwner(subject.to_path_buf());
        if self.identity().placement != Placement::Standalone
            || self.identity().instance_id != host.identity().instance_id
        {
            return Err(unknown());
        }
        let dir = StateDir::existing(host.config_dir())?;
        let installation = Folder::read(host.config_dir())?;
        let ownership = dir.physical_folder()?;
        if self.0.physical_folders != Some((installation, ownership))
            || self.0.dir.physical_folder()? != ownership
        {
            return Err(unknown());
        }
        let (lock_name, election) = self.0._election.as_ref().ok_or_else(unknown)?;
        if let Some(binding) = &self.0.short_binding {
            binding.verify().map_err(|_| unknown())?;
        }
        if !dir.matches_lock(lock_name, election)?
            || !dir.matches_lock(
                &instance_file(self.identity().instance_id),
                &self.0._liveness,
            )?
        {
            return Err(unknown());
        }
        Ok((dir, installation, ownership))
    }

    /// Observe the existing physical Folder keys under this exact live
    /// standalone owner and project lease. Replacing an ownership directory
    /// or any of the held lock files does not carry the former lease to the
    /// replacement. No claim is taken or reconstructed here.
    pub(crate) fn physical_project_keys(
        &self,
        host: &RuntimeHost,
        lease: &ProjectLease,
        project: &Path,
        space: &Path,
    ) -> Result<[String; 4], LocalError> {
        let unknown = || LocalError::UnknownOwner(project.to_path_buf());
        if self.identity().placement != Placement::Standalone
            || self.identity().instance_id != host.identity().instance_id
            || !Arc::ptr_eq(&self.0, &lease._claim._instance)
        {
            return Err(unknown());
        }
        lease.validate(project)?;
        let (dir, installation, ownership) = self.verified_namespace(host, project)?;
        let project_key = lease._claim.folder.lock_name();
        if !dir.matches_lock(&project_key, &lease._claim._file)? {
            return Err(unknown());
        }
        let space_folder = Folder::read(space)?;
        lease.validate(project)?;
        Ok([
            installation.lock_name(),
            ownership.lock_name(),
            project_key,
            space_folder.lock_name(),
        ])
    }

    /// Physical incarnation of an already resolved directory, using the
    /// same native Folder identity as project leases. Not a claim.
    pub(crate) fn physical_directory_key(path: &Path) -> Result<String, LocalError> {
        Ok(Folder::read(path)?.lock_name())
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

        let _transaction = ownership_transaction(&self.0.dir)?;
        let name = key.lock_name();
        let file = self.0.dir.lock_file(&name, true)?;
        if !try_exclusive(&file)? {
            let owner = self.read_owner(&file, &name, project)?;
            if Folder::read(project)? != key {
                return Err(LocalError::UnknownOwner(project.to_path_buf()));
            }
            return Err(LocalError::ProjectOwned(owner));
        }
        let file = LockedFile::new(file);
        // Validate the folder again before publishing a claim reached by a
        // mutable path. The lock belongs to the original physical directory.
        if Folder::read(project)? != key {
            return Err(LocalError::UnknownOwner(project.to_path_buf()));
        }
        let mut record = self.0.dir.owner_record(&file, &name, true)?;
        record.seek(SeekFrom::Start(0))?;
        record.set_len(0)?;
        let evidence = serde_json::to_vec(&self.0.identity).map_err(std::io::Error::other)?;
        record.write_all(&evidence)?;
        drop(record);
        let claim = Arc::new(Claim {
            folder: key,
            _file: file,
            _instance: self.0.clone(),
        });
        projects.insert(key, Arc::downgrade(&claim));
        Ok(ProjectLease { _claim: claim })
    }

    /// Get proof of the current owner. Free means the file was lockable at
    /// observation time. The caller still claims before starting work.
    pub fn project_owner(&self, project: &Path) -> Result<Option<OwnerIdentity>, LocalError> {
        let key = Folder::read(project)?;
        let _transaction = ownership_transaction(&self.0.dir)?;
        let name = key.lock_name();
        let file = self.0.dir.lock_file(&name, true)?;
        let (temporary, evidence) = if try_exclusive(&file)? {
            (Some(LockedFile::new(file)), None)
        } else {
            (None, Some(self.read_owner(&file, &name, project)?))
        };
        if Folder::read(project)? != key {
            return Err(LocalError::UnknownOwner(project.to_path_buf()));
        }
        if let Some(temporary) = temporary {
            temporary.release()?;
        }
        Ok(evidence)
    }

    fn read_owner(
        &self,
        file: &File,
        name: &str,
        project: &Path,
    ) -> Result<OwnerIdentity, LocalError> {
        let unknown = || LocalError::UnknownOwner(project.to_path_buf());
        let mut record = self
            .0
            .dir
            .owner_record(file, name, false)
            .map_err(|_| unknown())?;
        record.seek(SeekFrom::Start(0)).map_err(|_| unknown())?;
        let mut evidence = Vec::new();
        const EVIDENCE_LIMIT: usize = 1024;
        record
            .take((EVIDENCE_LIMIT + 1) as u64)
            .read_to_end(&mut evidence)
            .map_err(|_| unknown())?;
        if evidence.len() > EVIDENCE_LIMIT {
            return Err(unknown());
        }
        let owner: OwnerIdentity = serde_json::from_slice(&evidence).map_err(|_| unknown())?;
        if !matches!(
            instance_alive_locked(&self.0.dir, owner.instance_id),
            Ok(true)
        ) {
            return Err(unknown());
        }
        Ok(owner)
    }
}

/// Serialize project publication and instance probes. Stale project record
/// bytes are irrelevant if the project lock is free; an inspector's temporary
/// instance lock is never reported as the owner being alive.
fn ownership_transaction(dir: &StateDir) -> Result<LockedFile, LocalError> {
    lock_ownership_transaction(dir.lock_file("p", true)?)
}

fn lock_ownership_transaction(file: File) -> Result<LockedFile, LocalError> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        if try_exclusive(&file)? {
            return Ok(LockedFile::new(file));
        }
        if Instant::now() >= deadline {
            return Err(LocalError::OwnershipBusy);
        }
        std::thread::sleep(RETRY_INTERVAL);
    }
}

/// A probe shares the publication transaction with owners. A temporary
/// inspector lock never counts as liveness evidence.
pub(super) fn instance_alive(dir: &StateDir, instance: Uuid) -> Result<bool, LocalError> {
    let _transaction = ownership_transaction(dir)?;
    instance_alive_locked(dir, instance)
}

fn instance_alive_locked(dir: &StateDir, instance: Uuid) -> Result<bool, LocalError> {
    let file = dir.lock_file(&instance_file(instance), false)?;
    if !try_exclusive(&file)? {
        return Ok(true);
    }
    LockedFile::new(file).release()?;
    Ok(false)
}

fn instance_file(instance: Uuid) -> String {
    format!("i-{}", instance.simple())
}

/// Read only existing evidence for an earlier authenticated channel. A
/// successor may already own the election, but the old instance must be free.
pub(super) fn instance_released(config: &Path, instance: Uuid) -> Result<bool, LocalError> {
    let dir = StateDir::existing(config)?;
    let _election = dir.lock_file("d", false)?;
    let _transaction = lock_ownership_transaction(dir.lock_file("p", false)?)?;
    Ok(!instance_alive_locked(&dir, instance)?)
}

/// Read-only evidence of a live elected server and its announced instance.
pub(super) async fn verify_server_instance(
    config_dir: &Path,
    instance: uuid::Uuid,
) -> Result<bool, LocalError> {
    let config = config_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let dir = StateDir::existing(&config)?;
        let election = dir.lock_file("d", false)?;
        if try_exclusive(&election)? {
            LockedFile::new(election).release()?;
            return Ok(false);
        }
        // Peer checks, including passive observation, must not recreate
        // a missing transaction file in a running owner's namespace.
        let _transaction = lock_ownership_transaction(dir.lock_file("p", false)?)?;
        instance_alive_locked(&dir, instance)
    })
    .await?
}

/// Checks the server election lease, including startup and shutdown when a
/// listener may be bound but cannot answer a handshake.
pub async fn server_lease_held(config_dir: &Path) -> Result<bool, LocalError> {
    let config = config_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        match StateDir::existing(&config).and_then(|dir| dir.lock_file("d", false)) {
            Ok(lease) => {
                if try_exclusive(&lease)? {
                    LockedFile::new(lease).release()?;
                    Ok(false)
                } else {
                    Ok(true)
                }
            }
            Err(LocalError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    })
    .await?
}

pub(crate) fn has_protected_state(config: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(config.join(".rt/d")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

pub(crate) enum ShortTopology {
    Active,
    Legacy(svode_install::InstallationTransaction),
    Idle(
        Arc<RuntimeHost>,
        LocalOwner,
        svode_install::InstallationTransaction,
    ),
}

/// Never create an election file here. The legacy absence check must
/// remain true under the install transaction through the direct write.
pub(crate) async fn short_topology(config: &Path) -> Result<ShortTopology, LocalError> {
    let config = config.to_owned();
    tokio::task::spawn_blocking(move || {
        let unknown = || LocalError::UnknownOwner(config.clone());
        let publication = || svode_install::hold_short_topology().map_err(|_| unknown());
        let dir = match StateDir::existing(&config) {
            Ok(dir) => dir,
            Err(LocalError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                let held = publication()?;
                if has_protected_state(&config)
                    || !matches!(std::fs::symlink_metadata(config.join(".rt")),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound)
                {
                    return Err(unknown());
                }
                return Ok(ShortTopology::Legacy(held));
            }
            Err(error) => return Err(error),
        };
        let Some(election) = try_election(&dir, false)? else {
            return Ok(ShortTopology::Active);
        };
        let held = publication()?;
        let binding = bootstrap::HeldFile::read(&config.join("runtime-identity.json"))
            .map_err(|_| unknown())?;

        let host = Arc::new(RuntimeHost::open_existing(&config).map_err(|_| unknown())?);
        let owner = LocalOwner::new(
            &host,
            dir,
            Placement::Standalone,
            Some(("d", Arc::new(LockedFile::new(election)))),
            Some(binding),
        )?;
        owner.verify_catalogue_owner(&host)?;
        Ok(ShortTopology::Idle(host, owner, held))
    })
    .await?
}

/// Serializes explicit launch requests and their manager configuration.
pub struct LocalStartup {
    _lock: Arc<LockedFile>,
    dir: StateDir,
}

impl LocalStartup {
    pub fn directory(&self) -> &Path {
        self.dir.directory()
    }
}

pub async fn lock_startup(config_dir: &Path) -> Result<LocalStartup, LocalError> {
    startup_lock(config_dir, Duration::from_secs(20)).await
}

/// A running operation must not wait for a startup command that may be
/// waiting for this runtime to retire.
pub async fn try_lock_startup(config_dir: &Path) -> Result<LocalStartup, LocalError> {
    startup_lock(config_dir, Duration::ZERO).await
}

async fn startup_lock(config_dir: &Path, timeout: Duration) -> Result<LocalStartup, LocalError> {
    let config = config_dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let dir = StateDir::open(&config)?;
        let lock = dir.lock_file("start", true)?;
        let deadline = Instant::now() + timeout;
        while !try_exclusive(&lock)? {
            if Instant::now() >= deadline {
                return Err(LocalError::OwnershipBusy);
            }
            std::thread::sleep(RETRY_INTERVAL);
        }
        Ok(LocalStartup {
            _lock: Arc::new(LockedFile::new(lock)),
            dir,
        })
    })
    .await?
}

/// Acquire the installation election before the receiving transport binds.
pub(super) fn try_elect(
    host: &RuntimeHost,
    dir: &StateDir,
) -> Result<Option<LocalOwner>, LocalError> {
    // Installed profiles publish the election file only after first-open succeeds.
    // Standalone development and fixture scopes have no installer.
    let installed = host
        .config_dir()
        .file_name()
        .and_then(|id| id.to_str())
        .is_some_and(|id| id.eq_ignore_ascii_case(svode_core::runtime::device::PRODUCT_IDENTIFIER));
    let Some(election) = try_election(dir, !installed)? else {
        return Ok(None);
    };
    LocalOwner::new(
        host,
        dir.clone(),
        Placement::Standalone,
        Some(("d", Arc::new(LockedFile::new(election)))),
        None,
    )
    .map(Some)
}

fn try_election(dir: &StateDir, create: bool) -> Result<Option<File>, LocalError> {
    let election = dir.lock_file("d", create)?;
    Ok(try_exclusive(&election)?.then_some(election))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn physical_observation_retains_the_current_owner_and_project_claim() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let host = RuntimeHost::open(&config).unwrap();
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let observer_host = RuntimeHost::open(&config).unwrap();
        let observer = LocalOwner::embedded(&observer_host).unwrap();
        let foreign_host = RuntimeHost::open(&root.path().join("other-config")).unwrap();
        let foreign_owner = LocalOwner::elect_for_test(&foreign_host).unwrap();

        let project = root.path().join("project");
        let space = project.join("space");
        fs::create_dir_all(&space).unwrap();
        let lease = owner.claim_project(&project).unwrap();
        let keys = owner
            .physical_project_keys(&host, &lease, &project, &space)
            .unwrap();
        assert_eq!(
            keys,
            [
                Folder::read(&config).unwrap().lock_name(),
                Folder::read(&config.join(".rt")).unwrap().lock_name(),
                Folder::read(&project).unwrap().lock_name(),
                Folder::read(&space).unwrap().lock_name(),
            ]
        );
        for _ in 0..3 {
            assert_eq!(
                owner
                    .physical_project_keys(&host, &lease, &project.join("."), &space.join("."))
                    .unwrap(),
                keys,
            );
            assert!(
                observer
                    .instance_alive(owner.identity().instance_id)
                    .unwrap()
            );
            assert!(matches!(
                observer.claim_project(&project),
                Err(LocalError::ProjectOwned(identity)) if identity == owner.identity()
            ));
            let election = owner.0.dir.lock_file("d", false).unwrap();
            assert!(!try_exclusive(&election).unwrap());
        }

        // The same folder need not belong to the same actual owner: a
        // different installation's lease cannot supply this instance's proof.
        let foreign_lease = foreign_owner.claim_project(&project).unwrap();
        assert!(
            owner
                .physical_project_keys(&host, &foreign_lease, &project, &space)
                .is_err()
        );
        assert!(
            owner
                .physical_project_keys(&foreign_host, &lease, &project, &space)
                .is_err()
        );
        assert!(
            owner
                .physical_project_keys(&observer_host, &lease, &project, &space)
                .is_err()
        );

        let other = root.path().join("other-project");
        fs::create_dir(&other).unwrap();
        let embedded_lease = observer.claim_project(&other).unwrap();
        assert!(
            observer
                .physical_project_keys(&observer_host, &embedded_lease, &other, &other)
                .is_err()
        );
        assert!(
            owner
                .physical_project_keys(&host, &lease, &other, &other)
                .is_err()
        );
        assert!(
            owner
                .physical_project_keys(&host, &lease, &project, &project.join("missing"))
                .is_err()
        );

        // A project claim binds the original folder, not a new folder at
        // its textual address. Restore the original to check alias parity.
        let parked = root.path().join("parked");
        fs::rename(&project, &parked).unwrap();
        fs::create_dir_all(&space).unwrap();
        assert!(
            owner
                .physical_project_keys(&host, &lease, &project, &space)
                .is_err()
        );
        fs::remove_dir_all(&project).unwrap();
        fs::rename(&parked, &project).unwrap();
        assert_eq!(
            owner
                .physical_project_keys(&host, &lease, &project, &space)
                .unwrap(),
            keys
        );

        // A different current Space has a different physical binding, for
        // the eventual caller to compare with its immutable source evidence.
        let parked_space = project.join("parked-space");
        fs::rename(&space, &parked_space).unwrap();
        fs::create_dir(&space).unwrap();
        let other_space = owner
            .physical_project_keys(&host, &lease, &project, &space)
            .unwrap();
        assert_eq!(other_space[..3], keys[..3]);
        assert_ne!(other_space[3], keys[3]);

        drop(lease);
        assert!(observer.claim_project(&project).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn physical_observation_refuses_unavailable_lock_identity_and_retains_private_directory() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let host = RuntimeHost::open(&config).unwrap();
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let lease = owner.claim_project(&project).unwrap();
        let keys = owner
            .physical_project_keys(&host, &lease, &project, &project)
            .unwrap();
        let project_key = &keys[2];
        let dir = StateDir::existing(&config).unwrap();
        // Existing private lock objects can be compared while their byte
        // ranges remain locked; a distinct private file has a distinct ID.
        assert!(dir.matches_lock(project_key, &lease._claim._file).unwrap());
        assert!(!dir.matches_lock("d", &lease._claim._file).unwrap());
        assert!(
            dir.matches_lock("no-such-lock", &lease._claim._file)
                .is_err()
        );
        assert!(!dir.directory().join("no-such-lock").exists());

        // On Windows these handles exclude delete sharing; the supported
        // operation cannot rename a currently held file/private directory.
        assert!(
            fs::rename(
                dir.directory().join(project_key),
                dir.directory().join("parked")
            )
            .is_err()
        );
        assert!(fs::rename(dir.directory(), config.join(".rt-parked")).is_err());

        // Reopening a private lock must verify the metadata path before
        // comparing IDs, even when the file has never held a claim.
        drop(dir.lock_file("unclaimed", true).unwrap());
        fs::hard_link(
            dir.directory().join("unclaimed"),
            dir.directory().join("alias"),
        )
        .unwrap();
        assert!(matches!(
            dir.matches_lock("unclaimed", &lease._claim._file),
            Err(LocalError::UnsafePath(_))
        ));
        assert_eq!(
            owner
                .physical_project_keys(&host, &lease, &project, &project)
                .unwrap(),
            keys
        );

        let inspector = dir.lock_file(project_key, false).unwrap();
        assert!(!try_exclusive(&inspector).unwrap());
        drop(lease);
        assert!(try_exclusive(&inspector).unwrap());
        inspector.unlock().unwrap();
    }

    #[test]
    fn duplicate_instance_cannot_publish_over_a_live_instance() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let host = RuntimeHost::open(&config).unwrap();
        let owner = LocalOwner::embedded(&host).unwrap();
        let instance = owner.identity().instance_id;
        assert!(matches!(
            LocalOwner::embedded(&host),
            Err(LocalError::DuplicateInstance(id)) if id == instance
        ));
        assert!(owner.instance_alive(instance).unwrap());
    }

    #[test]
    fn unavailable_or_corrupt_project_owner_evidence_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(&root.path().join("config")).unwrap();
        let owner = LocalOwner::embedded(&host).unwrap();
        let project = root.path().join("project");
        fs::create_dir(&project).unwrap();
        let name = Folder::read(&project).unwrap().lock_name();
        let file = owner.0.dir.lock_file(&name, true).unwrap();
        assert!(try_exclusive(&file).unwrap());
        assert!(matches!(
            owner.project_owner(&project),
            Err(LocalError::UnknownOwner(_))
        ));
        let mut record = owner.0.dir.owner_record(&file, &name, true).unwrap();
        record.write_all(b"unreadable").unwrap();
        drop(record);
        assert!(matches!(
            owner.claim_project(&project),
            Err(LocalError::UnknownOwner(_))
        ));
        assert!(owner.instance_alive(Uuid::new_v4()).is_err());
        file.unlock().unwrap();
        drop(file);
        assert!(owner.claim_project(&project).is_ok());
    }

    #[test]
    fn inspector_temporary_lock_cannot_look_like_a_live_instance() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let former = LocalOwner::embedded(&RuntimeHost::open(&config).unwrap()).unwrap();
        let instance = former.identity().instance_id;
        drop(former);
        let observer = LocalOwner::embedded(&RuntimeHost::open(&config).unwrap()).unwrap();
        let transaction = ownership_transaction(&observer.0.dir).unwrap();
        let inspected = observer
            .0
            .dir
            .lock_file(&instance_file(instance), false)
            .unwrap();
        assert!(try_exclusive(&inspected).unwrap());
        let (send, receive) = std::sync::mpsc::channel();
        let inspector = observer.clone();
        let thread = std::thread::spawn(move || {
            send.send(inspector.instance_alive(instance)).unwrap();
        });
        assert!(matches!(
            receive.recv_timeout(std::time::Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        inspected.unlock().unwrap();
        drop(inspected);
        drop(transaction);
        assert!(!receive.recv_timeout(CONNECT_TIMEOUT).unwrap().unwrap());
        thread.join().unwrap();
    }

    #[cfg(unix)]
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
        let owner = LocalOwner::new(
            &host,
            directory,
            Placement::Standalone,
            Some(("d", Arc::new(LockedFile::new(election)))),
            None,
        )
        .unwrap();
        let instance = owner.identity().instance_id;
        let observer_host = RuntimeHost::open(&config).unwrap();
        let observer = LocalOwner::embedded(&observer_host).unwrap();

        // A cloned descriptor shares the same file description, as on fork.
        let transaction = ownership_transaction(&owner.0.dir).unwrap();
        let _inherited_transaction = transaction.try_clone().unwrap();
        let inspector = owner.0.dir.lock_file("p", false).unwrap();
        assert!(!try_exclusive(&inspector).unwrap());
        drop(transaction);
        assert!(try_exclusive(&inspector).unwrap());
        inspector.unlock().unwrap();

        let _inherited_liveness = owner.0._liveness.try_clone().unwrap();
        let _inherited_election = owner.0._election.as_ref().unwrap().1.try_clone().unwrap();
        let lease = owner.claim_project(&project).unwrap();
        let _inherited_project = lease._claim._file.try_clone().unwrap();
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

#[cfg(all(test, unix))]
#[path = "owner/project_catalogue_tests.rs"]
mod project_catalogue_tests;
