//! Serialize project and Space mutations under the retained physical claims.

use super::*;
use svode_core::index::{CurrentShortSourceGuard, IndexError};

impl StartupGate {
    pub(super) fn changing_project(inventory: &Inventory, address: &ProjectAddress) -> bool {
        inventory.changing.as_ref().is_some_and(|root| {
            inventory
                .clean
                .get(address)
                .is_some_and(|clean| &clean.target.registration.root == root)
        })
    }

    pub(crate) fn topology_blocks_observation(&self, address: &ProjectAddress) -> bool {
        Self::changing_project(&self.inventory.lock().unwrap(), address)
    }

    pub(in crate::project_runtime) fn topology_blocks_store(&self, path: &Path) -> bool {
        let changing = self.inventory.lock().unwrap().changing.as_deref() == Some(path);
        changing && !self.allows_path(path)
    }

    pub(super) fn topology_current(&self) -> bool {
        self.topology_current_locked(&self.inventory.lock().unwrap())
    }

    pub(super) fn topology_current_locked(&self, inventory: &Inventory) -> bool {
        self.full_observation_locked(inventory)
            && inventory.registrations.as_ref().is_some_and(|cut| {
                cut.available.iter().all(|entry| {
                    inventory
                        .clean
                        .contains_key(&self.host.local_project_address(entry.id.clone()))
                })
            })
    }

    pub(super) fn full_observation_locked(&self, inventory: &Inventory) -> bool {
        inventory.publication == Publication::CompleteDriver
            && inventory
                .registrations
                .as_ref()
                .is_some_and(|registrations| {
                    self.registrations()
                        .is_ok_and(|current| current == *registrations)
                        && inventory
                            .clean
                            .iter()
                            .all(|(address, clean)| self.is_current(address, registrations, clean))
                })
    }

    pub(in crate::project_runtime) fn allows_preparation(
        &self,
        path: &Path,
        lease: &ProjectLease,
    ) -> bool {
        let inventory = self.inventory.lock().unwrap();
        if inventory.changing.as_deref() != Some(path)
            || !inventory
                .preparation
                .as_ref()
                .is_some_and(|(root, witness)| {
                    root == path
                        && lease.matches_generation(witness)
                        && lease.validate(path).is_ok()
                })
            || inventory.publication != Publication::CompleteDriver
        {
            return false;
        }
        let Some(previous) = &inventory.registrations else {
            return false;
        };
        let Ok(registrations) = self.registrations() else {
            return false;
        };
        previous
            .available
            .iter()
            .filter(|entry| entry.root != path)
            .eq(registrations
                .available
                .iter()
                .filter(|entry| entry.root != path))
            && inventory.clean.iter().all(|(address, clean)| {
                clean.target.registration.root == path
                    || self.is_current(address, &registrations, clean)
            })
    }
}

fn denied(error: impl std::fmt::Display) -> crate::error::AppError {
    tracing::warn!(%error, "Project topology verification failed");
    crate::error::AppError::General("Protected project topology: Could not verify the current project structure. Check the Space list and project folder before retrying.".into())
}

fn unverified() -> RoutineDiscoveryError {
    RoutineDiscoveryError::Unverified
}

/// The existing scan transaction, scoped to one actual topology consumer.
/// It owns no separate registry, operational store or physical lease owner.
pub struct ProtectedTopology<'a> {
    runtime: &'a ProjectRuntime,
    gate: &'a Arc<StartupGate>,
    _lifecycle: tokio::sync::OwnedMutexGuard<()>,
    _scan: tokio::sync::MutexGuard<'a, ()>,
    registrations: RegistrationCut,
    root: PathBuf,
    registration: Option<Registration>,
    created: Option<(PathBuf, Arc<same_file::Handle>)>,
    existing_creation: Option<same_file::Handle>,
    created_control: Option<Arc<same_file::Handle>>,
    cloned_children: Vec<(PathBuf, Arc<same_file::Handle>)>,
    preparation: Option<ProjectLease>,
    finished: bool,
    publishing: bool,
    space_changes: Option<HashSet<String>>,
    verified_spaces: HashMap<String, (PathBuf, Arc<same_file::Handle>)>,
}

impl ProjectRuntime {
    /// Start from a complete registration snapshot and retain its physical owners.
    pub async fn begin_protected_topology(
        &self,
        root: &Path,
    ) -> Result<Option<ProtectedTopology<'_>>, crate::error::AppError> {
        self.begin_protected_topology_for(root, None).await
    }

    pub(crate) async fn begin_protected_topology_for(
        &self,
        root: &Path,
        ephemeral: Option<&PreparedLocalMcpClaim>,
    ) -> Result<Option<ProtectedTopology<'_>>, crate::error::AppError> {
        let Some(gate) = &self.startup else {
            if ephemeral.is_some() {
                return Err(denied(unverified()));
            }
            return Ok(None);
        };
        // Use the same per-project-before-complete-scan lock order as
        // the initial owner. No watcher or ordinary open can reconcile
        // the selected source halfway through this native operation.
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let lifecycle = self.lifecycle_gate(&root).lock_owned().await;
        let scan = gate.scan.lock().await;
        if !gate.topology_current() {
            return Err(denied(unverified()));
        }
        let registrations = gate
            .inventory
            .lock()
            .unwrap()
            .registrations
            .clone()
            .ok_or_else(|| denied(unverified()))?;
        // Existing registration uses the native physical root. Missing
        // path candidates must have been resolved by the existing path
        // admission owner before this call.
        let registration = registrations
            .available
            .iter()
            .find(|entry| entry.root == root)
            .cloned();
        if let Some(entry) = &registration
            && !gate.allows_project(&gate.host.local_project_address(entry.id.clone()))
        {
            return Err(denied(unverified()));
        }
        // A short Space creator keeps its exact existing physical claim.
        // No other topology change can take over a short or foreign root.
        if let Some(claim) = ephemeral {
            if registration.is_some() || !claim.is_ephemeral() || root != claim.owner_project() {
                return Err(denied(unverified()));
            }
            self.recheck_local_mcp_claim(claim).map_err(denied)?;
        }
        if self.claims.lock().unwrap().iter().any(|(path, claim)| {
            (path.starts_with(&root) || root.starts_with(path))
                && !(path == &root
                    && registration.as_ref() == claim.startup_registration.as_ref()
                    && (registration.is_some() || ephemeral.is_some()))
        }) {
            return Err(denied(unverified()));
        }
        // Stop existing short readers before changing their ready sources.
        if (registration.is_some() || ephemeral.is_some()) && !self.sessions.close_at(&root).await {
            return Err(denied(unverified()));
        }
        let change = ProtectedTopology {
            runtime: self,
            gate,
            _lifecycle: lifecycle,
            _scan: scan,
            registrations,
            root,
            registration,
            created: None,
            existing_creation: None,
            created_control: None,
            cloned_children: Vec::new(),
            preparation: None,
            finished: false,
            publishing: false,
            space_changes: None,
            verified_spaces: HashMap::new(),
        };
        change.check_before().map_err(denied)?;
        {
            // Git authorizes preparation only for the exact generation
            // retained here. The normal Drop clears that witness as soon
            // as this transaction finishes, also on a failed creation.
            let existing = if let Some(claim) = ephemeral {
                self.recheck_local_mcp_claim(claim).map_err(denied)?;
                Some(claim.lease_generation())
            } else {
                change
                    .registration
                    .as_ref()
                    .and_then(|entry| gate.recovery_claim(entry))
                    .map(|lease| lease.observe_generation())
            };
            let mut inventory = gate.inventory.lock().unwrap();
            inventory.changing = Some(change.root.clone());
            inventory.preparation = existing.map(|generation| (change.root.clone(), generation));
        }
        // Recheck after closing new Work admission.
        change.check_before().map_err(denied)?;
        Ok(Some(change))
    }
}

impl ProtectedTopology<'_> {
    pub(crate) fn finish_ephemeral_space(
        mut self,
        claim: &PreparedLocalMcpClaim,
        created: &svode_core::project::space::SpaceCreated,
    ) -> Result<(), crate::error::AppError> {
        self.check_before().map_err(denied)?;
        claim
            .verify_created_space(&created.id, &created.path, &created.created_directory)
            .map_err(denied)?;
        self.finished = true;
        Ok(())
    }

    pub(crate) fn space_creation_current(&self, claim: Option<&PreparedLocalMcpClaim>) -> bool {
        self.check_before().is_ok()
            && claim.is_none_or(|claim| self.runtime.recheck_local_mcp_claim(claim).is_ok())
    }

    fn check_before(&self) -> Result<(), RoutineDiscoveryError> {
        if !self.gate.topology_current() || self.gate.registrations()? != self.registrations {
            return Err(unverified());
        }
        Ok(())
    }

    /// Only explicit Create can reserve a pre-existing, unmanaged folder.
    /// This is a physical lease, not yet proof of a new source.
    pub fn reserve_existing_creation(
        &mut self,
        original: &Path,
        identity: same_file::Handle,
    ) -> Result<(), crate::error::AppError> {
        self.check_before().map_err(denied)?;
        if self.registration.is_some()
            || !original.symlink_metadata()?.is_dir()
            || original.canonicalize()? != self.root
        {
            return Err(denied(unverified()));
        }
        self.claim_creation(&identity)?;
        self.existing_creation = Some(identity);
        Ok(())
    }

    pub fn creation_current(&self, path: &Path) -> bool {
        self.preparation.as_ref().is_some_and(|lease| {
            self.check_before().is_ok()
                && self.gate.allows_preparation(&self.root, lease)
                && path.canonicalize().ok().as_ref() == Some(&self.root)
                && self
                    .existing_creation
                    .as_ref()
                    .or_else(|| self.reserved_root())
                    .is_some_and(|expected| {
                        same_file::Handle::from_path(path).ok().as_ref() == Some(expected)
                    })
        })
    }

    pub async fn finish_creation(
        mut self,
        created: &svode_core::project::root::ProjectCreated,
    ) -> Result<(), crate::error::AppError> {
        self.created_control = Some(
            created
                .created_control
                .clone()
                .ok_or_else(|| denied(unverified()))?,
        );
        self.check_control().map_err(denied)?;
        self.finish().await
    }

    fn check_control(&self) -> Result<(), RoutineDiscoveryError> {
        for (path, identity) in self.created.iter().chain(&self.cloned_children) {
            if !path.symlink_metadata()?.is_dir()
                || same_file::Handle::from_path(path)? != **identity
            {
                return Err(unverified());
            }
        }
        if let Some(identity) = &self.created_control {
            let control = self.root.join(".svode");
            if control.canonicalize()? != control
                || same_file::Handle::from_path(&control)? != **identity
                || self.existing_creation.as_ref().is_some_and(|root| {
                    same_file::Handle::from_path(&self.root).ok().as_ref() != Some(root)
                })
            {
                return Err(unverified());
            }
        }
        Ok(())
    }

    /// Reserve the originally absent physical destination with an exclusive
    /// mkdir, before the shared project creator/clone writes files. An
    /// existing path (even empty) is not positive fresh evidence.
    pub fn reserve_new_root(&mut self) -> Result<(), crate::error::AppError> {
        self.check_before().map_err(denied)?;
        if self.registration.is_some() || self.root.symlink_metadata().is_ok() {
            return Err(denied(unverified()));
        }
        let parent = self.root.parent().ok_or_else(|| denied(unverified()))?;
        std::fs::create_dir_all(parent)?;
        // Never treat create_dir_all's success for the final directory as
        // proof that this operation created it.
        std::fs::create_dir(&self.root)?;
        let identity = Arc::new(same_file::Handle::from_path(&self.root)?);
        self.created = Some((self.root.clone(), identity.clone()));
        self.claim_creation(&identity)
    }

    fn claim_creation(
        &mut self,
        identity: &same_file::Handle,
    ) -> Result<(), crate::error::AppError> {
        let lease = self.gate.owner.claim_project(&self.root)?;
        if same_file::Handle::from_path(&self.root)? != *identity
            || self.root.canonicalize()? != self.root
        {
            return Err(denied(unverified()));
        }
        let mut claims = self.runtime.claims.lock().unwrap();
        if claims.iter().any(|(path, entry)| {
            path.starts_with(&self.root)
                || self.root.starts_with(path)
                || entry.lease.matches_generation(&lease.observe_generation())
        }) {
            return Err(denied(unverified()));
        }
        claims.insert(self.root.clone(), ProjectClaim::ordinary(lease.clone()));
        drop(claims);
        self.gate.inventory.lock().unwrap().preparation =
            Some((self.root.clone(), lease.observe_generation()));
        self.preparation = Some(lease);
        Ok(())
    }

    pub fn claim_existing_root(&mut self) -> Result<(), crate::error::AppError> {
        self.check_before().map_err(denied)?;
        if self.registration.is_some() {
            return Ok(());
        }
        if self.root.canonicalize()? != self.root || !self.root.is_dir() {
            return Err(denied(unverified()));
        }
        let lease = self.gate.owner.claim_project(&self.root)?;
        // This is observation of an existing known Svode source, not a
        // positive creation witness. No scaffolding or missing-store repair.
        match self.root.join(".svode").symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                lease.validate(&self.root)?;
                return Err(crate::error::AppError::ProjectFolderUninitialized);
            }
            Err(error) => return Err(error.into()),
            Ok(metadata) if !metadata.is_dir() => return Err(denied(unverified())),
            Ok(_) => {}
        }
        svode_core::space_config::read(&self.root)?;
        let mut directories = HashSet::from([LocalOwner::physical_directory_key(&self.root)?]);
        for space in observe_space_registrations(&self.root).map_err(denied)? {
            if space.readiness == SpaceReadiness::Ready
                && !directories.insert(LocalOwner::physical_directory_key(
                    &self.root.join(space.path),
                )?)
            {
                return Err(denied(unverified()));
            }
        }
        let mut claims = self.runtime.claims.lock().unwrap();
        if claims.iter().any(|(path, entry)| {
            path.starts_with(&self.root)
                || self.root.starts_with(path)
                || entry.lease.matches_generation(&lease.observe_generation())
        }) {
            return Err(denied(unverified()));
        }
        claims.insert(self.root.clone(), ProjectClaim::ordinary(lease.clone()));
        drop(claims);
        self.gate.inventory.lock().unwrap().preparation =
            Some((self.root.clone(), lease.observe_generation()));
        self.preparation = Some(lease);
        Ok(())
    }

    /// Only the original protected clone owner can present these
    /// checkout-created native descendant handles. No later path
    /// appearance, imported repository or repaired source gets this proof.
    pub fn accept_cloned_children(
        &mut self,
        children: Vec<(PathBuf, Arc<same_file::Handle>)>,
    ) -> Result<(), crate::error::AppError> {
        let root = self.reserved_root().ok_or_else(|| denied(unverified()))?;
        if same_file::Handle::from_path(&self.root)? != *root || self.preparation.is_none() {
            return Err(denied(unverified()));
        }
        for (path, identity) in &children {
            if path.parent() != Some(self.root.as_path())
                || path.canonicalize()? != *path
                || same_file::Handle::from_path(path)? != **identity
                || **identity == *root
            {
                return Err(denied(unverified()));
            }
        }
        self.cloned_children = children;
        Ok(())
    }

    pub fn reserved_root(&self) -> Option<&same_file::Handle> {
        self.created
            .as_ref()
            .filter(|(path, _)| path == &self.root)
            .map(|(_, identity)| identity.as_ref())
    }

    pub fn expect_space(&mut self, id: &str) {
        self.space_changes
            .get_or_insert_with(HashSet::new)
            .insert(id.to_owned());
    }

    /// Keep the exclusive creator's handle through registration readback.
    pub fn created_space(&mut self, id: &str, path: &Path, identity: Arc<same_file::Handle>) {
        self.bind_verified_space(id, (path.to_path_buf(), identity.clone()));
        self.created = Some((path.to_path_buf(), identity));
    }

    /// The two-step Clone Space or an explicit missing-source repair
    /// reserves the actual new directory before Git writes it. A previous
    /// ready source, unresolved path or unknown logical identity is not
    /// a candidate for fresh storage.
    pub fn reserve_child(&mut self, path: &Path) -> Result<(), crate::error::AppError> {
        self.check_before().map_err(denied)?;
        let parent = path
            .parent()
            .ok_or_else(|| denied(unverified()))?
            .canonicalize()?;
        if parent != self.root || self.registration.is_none() || path.symlink_metadata().is_ok() {
            return Err(denied(unverified()));
        }
        let name = path.file_name().ok_or_else(|| denied(unverified()))?;
        let path = parent.join(name);
        let spaces = observe_space_registrations(&self.root).map_err(denied)?;
        if spaces.iter().any(|space| {
            std::ffi::OsStr::new(&space.path) == name
                && !(space.readiness == SpaceReadiness::Missing
                    && self
                        .space_changes
                        .as_ref()
                        .is_some_and(|ids| ids.contains(&space.id)))
        }) {
            return Err(denied(unverified()));
        }
        std::fs::create_dir(&path)?;
        let identity = Arc::new(same_file::Handle::from_path(&path)?);
        self.created = Some((path, identity));
        Ok(())
    }

    /// Explicit missing-submodule repair may replace only the empty,
    /// native placeholder of this exact registered gitlink. It is never
    /// itself a fresh-directory witness; the exclusive creator still runs.
    /// Caller holds the same root and child Git mutation locks.
    pub(crate) async fn reserve_missing_gitlink(
        &mut self,
        cli: &svode_core::git::cli::GitCli,
        id: &str,
        path: &Path,
        folder: &str,
    ) -> Result<(), crate::error::AppError> {
        #[cfg(unix)]
        use std::{
            ffi::CString,
            fs::{File, OpenOptions},
            os::{
                fd::{AsRawFd, FromRawFd},
                unix::{
                    ffi::OsStrExt,
                    fs::{MetadataExt, OpenOptionsExt},
                },
            },
        };
        if path
            .parent()
            .ok_or_else(|| denied(unverified()))?
            .canonicalize()?
            != self.root
        {
            return Err(denied(unverified()));
        }
        let path = self
            .root
            .join(path.file_name().ok_or_else(|| denied(unverified()))?);
        if path != self.root.join(folder) {
            return Err(denied(unverified()));
        }
        self.check_before().map_err(denied)?;
        if !observe_space_registrations(&self.root)
            .map_err(denied)?
            .iter()
            .any(|space| {
                space.id == id
                    && space.path == folder
                    && space.repo.is_none()
                    && space.readiness == SpaceReadiness::Missing
            })
        {
            return Err(denied(unverified()));
        }
        svode_core::git::branch::require_gitlink(cli, &self.root, &path, folder).await?;
        self.check_before().map_err(denied)?;
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            #[cfg(windows)]
            Ok(_) => return Err(denied(unverified())),
            #[cfg(unix)]
            Ok(metadata) => {
                if !metadata.is_dir() || path.canonicalize()? != path {
                    return Err(denied(unverified()));
                }
                let parent = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&self.root)?;
                let parent_identity = same_file::Handle::from_file(parent.try_clone()?)?;
                let name = CString::new(
                    path.file_name()
                        .ok_or_else(|| denied(unverified()))?
                        .as_bytes(),
                )
                .map_err(|_| denied(unverified()))?;
                let open_child = || -> std::io::Result<File> {
                    // SAFETY: retained parent and component CString live for the call.
                    let fd = unsafe {
                        libc::openat(
                            parent.as_raw_fd(),
                            name.as_ptr(),
                            libc::O_RDONLY
                                | libc::O_DIRECTORY
                                | libc::O_NOFOLLOW
                                | libc::O_NONBLOCK,
                        )
                    };
                    if fd < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // SAFETY: openat returned an owned descriptor.
                    Ok(unsafe { File::from_raw_fd(fd) })
                };
                let child = open_child()?;
                let identity = same_file::Handle::from_file(child.try_clone()?)?;
                self.check_before().map_err(denied)?;
                if child.metadata()?.dev() != metadata.dev()
                    || child.metadata()?.ino() != metadata.ino()
                    || same_file::Handle::from_path(&self.root)? != parent_identity
                    || self.root.canonicalize()? != self.root
                    || same_file::Handle::from_file(open_child()?)? != identity
                    || path.canonicalize()? != path
                    || same_file::Handle::from_path(&path)? != identity
                    || std::fs::read_dir(&path)?.next().is_some()
                    || same_file::Handle::from_file(open_child()?)? != identity
                {
                    return Err(denied(unverified()));
                }
                // SAFETY: the exact held parent and single component; rmdir
                // cannot remove nonempty data or follow a substituted symlink.
                if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) }
                    != 0
                {
                    return Err(std::io::Error::last_os_error().into());
                }
                // Darwin retains the directory's original link count
                // until the last open descriptor closes. Its held vnode
                // path still distinguishes a moved-aside directory from
                // the removed original component. Also require absence
                // in the held parent's unchanged native identity.
                #[cfg(target_os = "macos")]
                let unlinked = {
                    let mut observed = [0u8; libc::MAXPATHLEN as usize];
                    // SAFETY: F_GETPATH receives its documented MAXPATHLEN
                    // caller-owned writable buffer.
                    let observed_path = unsafe {
                        libc::fcntl(child.as_raw_fd(), libc::F_GETPATH, observed.as_mut_ptr())
                    } == 0;
                    observed_path
                        && std::ffi::CStr::from_bytes_until_nul(&observed)
                            .is_ok_and(|value| value.to_bytes() == path.as_os_str().as_bytes())
                };
                #[cfg(target_os = "linux")]
                let unlinked = child.metadata()?.nlink() == 0;
                if !unlinked
                    || same_file::Handle::from_path(&self.root)? != parent_identity
                    || !path
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    return Err(denied(unverified()));
                }
            }
        }
        self.reserve_child(&path)
    }

    pub fn reserved_child(&self) -> Option<&same_file::Handle> {
        self.created.as_ref().map(|(_, identity)| identity.as_ref())
    }

    pub async fn prepare_detached_child(&self) -> Result<(), crate::error::AppError> {
        let (dir, identity) = self.created.as_ref().ok_or_else(|| denied(unverified()))?;
        let key = IndexKey::Root(dir.clone());
        let check = || -> Result<(), RoutineDiscoveryError> {
            self.check_before()?;
            let registration = self.registration.as_ref().ok_or_else(unverified)?;
            let lease = self
                .gate
                .recovery_claim(registration)
                .ok_or_else(unverified)?;
            lease.validate(&self.root)?;
            if dir.canonicalize()? != *dir
                || same_file::Handle::from_path(dir)? != **identity
                || observe_space_registrations(&self.root)?
                    .iter()
                    .any(|space| self.root.join(&space.path) == *dir)
            {
                return Err(unverified());
            }
            Ok(())
        };
        check().map_err(denied)?;
        let storage = dir.join(".svode");
        match std::fs::create_dir(&storage) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && storage.symlink_metadata()?.is_dir() => {}
            Err(error) => return Err(error.into()),
        }
        let source = TopologySourceGuard {
            key: &key,
            dir,
            check: &check,
        };
        self.runtime
            .routines()
            .prepare_verified_detached_topology_initial(&source)
            .await?;
        Ok(())
    }

    /// Retain the physical destination across the configuration write.
    pub fn check_space_config(
        &mut self,
        config: &svode_core::space_config::SpaceConfig,
    ) -> Result<(), crate::error::AppError> {
        let old = observe_space_registrations(&self.root).map_err(denied)?;
        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        self.space_changes = Some(HashSet::new());
        for space in config.spaces.iter().flatten() {
            if space.id.is_empty()
                || space.id == "root"
                || !ids.insert(space.id.clone())
                || space.path.is_empty()
                || matches!(space.path.as_str(), "." | "..")
                || space.path.contains(['/', '\\'])
                || !paths.insert(space.path.clone())
            {
                return Err(denied(unverified()));
            }
            let existing = old.iter().find(|item| item.id == space.id);
            if existing.is_some_and(|item| item.path == space.path && item.repo == space.repo) {
                continue;
            }
            self.expect_space(&space.id);
            let desired = self.root.join(&space.path);
            let ready = space_reference_status(&self.root, &space.path, space.repo.as_deref())
                == SpaceReadiness::Ready;
            if let Some(prior) = existing
                .filter(|item| item.readiness == SpaceReadiness::Ready && item.path != space.path)
            {
                if !ready {
                    return Err(denied(unverified()));
                }
                let old_dir = self.root.join(&prior.path);
                if LocalOwner::physical_directory_key(&old_dir)?
                    != LocalOwner::physical_directory_key(&desired)?
                {
                    let verified = self.verify_existing_space(&desired)?;
                    self.bind_verified_space(&space.id, verified);
                }
            } else if ready && !existing.is_some_and(|item| item.readiness == SpaceReadiness::Ready)
            {
                let verified = self.verify_existing_space(&desired)?;
                self.bind_verified_space(&space.id, verified);
            }
        }
        for space in old {
            if !ids.contains(&space.id) {
                self.expect_space(&space.id);
            }
        }
        Ok(())
    }

    pub fn verify_existing_space(
        &self,
        path: &Path,
    ) -> Result<(PathBuf, Arc<same_file::Handle>), crate::error::AppError> {
        self.require_existing_space(path)?;
        let dir = path.canonicalize()?;
        let identity = same_file::Handle::from_path(&dir)?;
        self.check_before().map_err(denied)?;
        let registration = self
            .registration
            .as_ref()
            .ok_or_else(|| denied(unverified()))?;
        self.gate
            .recovery_claim(registration)
            .ok_or_else(|| denied(unverified()))?
            .validate(&self.root)?;
        // A previously ready key already owns its physical pool.
        // This detached check is only for a distinct destination.
        let inventory = self.gate.inventory.lock().unwrap();
        let address = self
            .gate
            .host
            .local_project_address(registration.id.clone());
        let clean = inventory
            .clean
            .get(&address)
            .ok_or_else(|| denied(unverified()))?;
        for source in &clean.target.stores {
            if same_file::Handle::from_path(&source.dir)? == identity {
                return Err(denied(unverified()));
            }
        }
        if self
            .verified_spaces
            .values()
            .any(|(_, existing)| **existing == identity)
        {
            return Err(denied(unverified()));
        }
        Ok((dir, Arc::new(identity)))
    }

    pub fn bind_verified_space(&mut self, id: &str, verified: (PathBuf, Arc<same_file::Handle>)) {
        self.expect_space(id);
        self.verified_spaces.insert(id.to_owned(), verified);
    }

    pub fn expect_scaffold(&mut self, path: &Path) -> Result<(), crate::error::AppError> {
        let path = path.canonicalize()?;
        if path == self.root {
            self.space_changes = Some(HashSet::new());
            return Ok(());
        }
        let space = observe_space_registrations(&self.root)
            .map_err(denied)?
            .into_iter()
            .find(|space| self.root.join(&space.path).canonicalize().ok().as_ref() == Some(&path))
            .ok_or_else(|| denied(unverified()))?;
        self.require_existing_space(&path)?;
        if space.readiness != SpaceReadiness::Ready {
            let verified = self.verify_existing_space(&path)?;
            self.bind_verified_space(&space.id, verified);
        } else {
            self.expect_space(&space.id);
        }
        Ok(())
    }

    pub fn require_existing_space(&self, path: &Path) -> Result<(), crate::error::AppError> {
        if !path.symlink_metadata()?.is_dir()
            || path.canonicalize()?.parent() != Some(self.root.as_path())
        {
            return Err(denied(unverified()));
        }
        Ok(())
    }

    /// Publish only the selected root's positively observed post-effect
    /// topology, retaining all unrelated source/lease/store generations.
    pub async fn finish(mut self) -> Result<(), crate::error::AppError> {
        let result = self.finish_inner().await;
        if result.is_ok() {
            self.finished = true;
        }
        result.map_err(denied)
    }

    async fn finish_inner(&mut self) -> Result<(), RoutineDiscoveryError> {
        let registrations = self.gate.registrations()?;
        let current = registrations
            .available
            .iter()
            .find(|entry| entry.root == self.root)
            .cloned();
        // No unrelated registration movement, addition or removal is
        // attributable to this consumer. A changed logical ID is likewise
        // never a continuation of a previous clean physical root.
        if self
            .registrations
            .available
            .iter()
            .filter(|entry| entry.root != self.root)
            .ne(registrations
                .available
                .iter()
                .filter(|entry| entry.root != self.root))
            || self
                .registration
                .as_ref()
                .zip(current.as_ref())
                .is_some_and(|(old, new)| old != new)
        {
            return Err(unverified());
        }
        let address = current
            .as_ref()
            .or(self.registration.as_ref())
            .map(|entry| self.gate.host.local_project_address(entry.id.clone()))
            .ok_or_else(unverified)?;
        let old = {
            let mut inventory = self.gate.inventory.lock().unwrap();
            if inventory.registrations.as_ref() != Some(&self.registrations)
                || inventory.publication != Publication::CompleteDriver
                || inventory.clean.iter().any(|(id, clean)| {
                    id != &address && !self.gate.is_current(id, &registrations, clean)
                })
            {
                return Err(unverified());
            }
            // The unchanged sources will be rechecked below, but this
            // selected project's old target cannot authorize current writer
            // access until the complete post-effect cut is published.
            inventory.clean.remove(&address)
        };
        self.publishing = true;
        if let Some(registration) = &current {
            if let Some(lease) = &self.preparation {
                let mut claims = self.runtime.claims.lock().unwrap();
                let entry = claims.get_mut(&self.root).ok_or_else(unverified)?;
                if entry.startup_registration.is_some()
                    || !entry.lease.matches_generation(&lease.observe_generation())
                    || self.gate.owner.physical_project_keys(
                        &self.gate.host,
                        lease,
                        &self.root,
                        &self.root,
                    )?[2]
                        != registration.physical
                {
                    return Err(unverified());
                }
                entry.startup_registration = Some(registration.clone());
            } else if self.registration.is_none() {
                // Existing registered store admission must use the original
                // native claim, not a newly inferred physical path.
                self.gate
                    .retain_registered_claim_locked(&address, registration.clone())
                    .await?;
            }
            let lease = self
                .gate
                .recovery_claim(registration)
                .ok_or_else(unverified)?;
            let claim = lease.observe_generation();
            let target = self.gate.target(&address, &registrations, &lease)?;
            if self.created_control.is_some()
                && (!target.spaces.is_empty() || target.stores.len() != 1)
            {
                return Err(unverified());
            }
            if let Some(expected) = &self.space_changes {
                let old = old.as_ref().ok_or_else(unverified)?;
                if old
                    .target
                    .spaces
                    .iter()
                    .filter(|space| !expected.contains(&space.id))
                    .ne(target
                        .spaces
                        .iter()
                        .filter(|space| !expected.contains(&space.id)))
                {
                    return Err(unverified());
                }
            }
            self.check_control()?;
            for (id, (dir, identity)) in &self.verified_spaces {
                let canonical = dir.canonicalize()?;
                if !target.stores.iter().any(|source| {
                    matches!(&source.key, IndexKey::Space { space_id, .. } if space_id == id)
                        && source.dir == canonical
                }) || same_file::Handle::from_path(dir)? != **identity
                {
                    return Err(unverified());
                }
            }
            for source in &target.stores {
                let old_source = old.as_ref().and_then(|clean| {
                    clean
                        .target
                        .stores
                        .iter()
                        .find(|prior| prior.key == source.key)
                });
                let id = match &source.key {
                    IndexKey::Root(_) => "root",
                    IndexKey::Space { space_id, .. } => space_id,
                };
                if let Some(prior) = old_source
                    && prior.binding != source.binding
                {
                    if !self.verified_spaces.contains_key(id) {
                        return Err(unverified());
                    }
                    self.runtime.routines().close_key(&source.key).await;
                }
                let created =
                    self.created
                        .iter()
                        .chain(&self.cloned_children)
                        .find(|(path, identity)| {
                            path.canonicalize().is_ok_and(|path| path == source.dir)
                                && same_file::Handle::from_path(path)
                                    .is_ok_and(|current| current == **identity)
                        });
                let identity = created.map(|(_, identity)| identity.as_ref()).or_else(|| {
                    (self.created_control.is_some()
                        && source.dir == self.root
                        && matches!(source.key, IndexKey::Root(_)))
                    .then_some(self.existing_creation.as_ref())
                    .flatten()
                });
                if old_source.is_none()
                    && let Some(identity) = identity
                {
                    let hold = StartupStoreHold {
                        clean: false,
                        gate: Arc::downgrade(self.gate),
                        address: address.clone(),
                        registrations: registrations.clone(),
                        target: target.clone(),
                        lease: lease.clone(),
                    };
                    let check = || -> Result<(), RoutineDiscoveryError> {
                        hold.recheck()?;
                        self.check_control()?;
                        if same_file::Handle::from_path(&source.dir)? != *identity {
                            return Err(unverified());
                        }
                        Ok(())
                    };
                    let fresh = TopologySourceGuard {
                        key: &source.key,
                        dir: &source.dir,
                        check: &check,
                    };
                    self.runtime
                        .routines()
                        .prepare_verified_topology_initial(&fresh)
                        .await?;
                }
            }
            self.gate
                .publish_project(&address, &registrations, &lease, &target, claim)?;
        } else if self.registration.is_none() || old.is_none() {
            return Err(unverified());
        }
        self.check_control()?;
        self.gate.verify_complete_sources(&registrations)?;
        let mut inventory = self.gate.inventory.lock().unwrap();
        if inventory.registrations.as_ref() != Some(&self.registrations)
            || current.is_some() != inventory.clean.contains_key(&address)
        {
            return Err(unverified());
        }
        inventory.registrations = Some(registrations);
        inventory.preparation = None;
        if current.is_none() {
            self.runtime.claims.lock().unwrap().remove(&self.root);
        }
        Ok(())
    }
}

impl Drop for ProtectedTopology<'_> {
    fn drop(&mut self) {
        {
            let mut inventory = self.gate.inventory.lock().unwrap();
            inventory.preparation = None;
            inventory.changing = None;
        }
        if self.finished {
            return;
        }
        // Release only an unregistered preparation whose topology is
        // known unchanged; preserve native claim when a partial registration
        // or source cut could have taken effect.
        let unchanged = !self.publishing && self.gate.topology_current();
        if unchanged {
            if let Some(lease) = &self.preparation {
                let mut claims = self.runtime.claims.lock().unwrap();
                if claims.get(&self.root).is_some_and(|entry| {
                    entry.startup_registration.is_none()
                        && entry.lease.matches_generation(&lease.observe_generation())
                }) {
                    claims.remove(&self.root);
                }
            }
            if let Some((path, identity)) = &self.created
                && same_file::Handle::from_path(path).ok().as_ref() == Some(identity.as_ref())
            {
                // Remove only the still-empty exclusive directory reserved
                // by this failed operation, never a nonempty/replaced tree.
                let _ = std::fs::remove_dir(path);
            }
        } else {
            self.gate.unknown();
        }
    }
}

pub(super) struct TopologySourceGuard<'a> {
    pub(super) key: &'a IndexKey,
    pub(super) dir: &'a Path,
    pub(super) check: &'a (dyn Fn() -> Result<(), RoutineDiscoveryError> + Sync),
}

impl CurrentShortSourceGuard for TopologySourceGuard<'_> {
    fn key(&self) -> &IndexKey {
        self.key
    }
    fn space_dir(&self) -> &Path {
        self.dir
    }
    fn recheck(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), IndexError>> + Send + '_>>
    {
        Box::pin(async move {
            (self.check)().map_err(|_| IndexError::Index("Retained source changed".into()))
        })
    }
}
