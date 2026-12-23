//! Registration observations used by the existing startup scan. A missing
//! folder is retained evidence, never a new or empty project.

use super::ephemeral::SourceTree;
use super::*;
use crate::projects::{ProjectRestriction, SpaceInfo};
use svode_core::index::resolver::SpaceStatus;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Unavailable {
    pub(super) id: String,
    path: String,
    // Keep the closest parent and the physical identity of each ancestor.
    // A mount alias can intersect a project above that closest parent.
    parent: PathBuf,
    ancestors: Vec<String>,
}

fn unverified() -> RoutineDiscoveryError {
    RoutineDiscoveryError::Unverified
}

fn ordinary(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    !metadata.file_type().is_symlink()
}

// An absent drive has no verified ancestor. This is only a reason for
// the diagnostic row, never proof that another project is independent.
#[cfg(windows)]
fn missing_drive(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let Some(root) = path.ancestors().last() else {
        return false;
    };
    let missing = |candidate: &Path| matches!(candidate.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound);
    matches!(prefix.kind(), Prefix::Disk(_)) && missing(root) && missing(path) && missing(root)
}

impl Unavailable {
    fn observe(entry: registry::RegistryEntry) -> Result<Self, RoutineDiscoveryError> {
        let path = Path::new(&entry.path);
        let mut parent = path;
        loop {
            match parent.symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    parent = parent.parent().ok_or_else(unverified)?;
                }
                Ok(metadata) if parent != path && metadata.is_dir() && ordinary(&metadata) => break,
                _ => return Err(unverified()),
            }
        }
        // Never reinterpret a dangling link, a denied parent, or a lexical
        // alias through ".." as an unplugged disk. On Windows canonical
        // paths carry the extended prefix; the registry uses display paths.
        let mut ancestors = Vec::new();
        for ancestor in parent.ancestors() {
            let metadata = ancestor.symlink_metadata()?;
            if !metadata.is_dir() || !ordinary(&metadata) {
                return Err(unverified());
            }
            ancestors.push(LocalOwner::physical_directory_key(ancestor)?);
        }
        let canonical = parent.canonicalize()?;
        if Path::new(&svode_core::system_path::user_facing_path(&canonical)) != parent {
            return Err(unverified());
        }
        if !matches!(path.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(unverified());
        }
        Ok(Self {
            id: entry.id,
            path: entry.path,
            parent: canonical,
            ancestors,
        })
    }

    fn same(&self, registration: &Registration) -> bool {
        self.id == registration.id && self.path == registration.path
    }

    fn returned(registration: &Registration) -> bool {
        let path = Path::new(&registration.path);
        Path::new(&svode_core::system_path::user_facing_path(
            &registration.root,
        )) == path
            && path.ancestors().all(|parent| {
                parent
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_dir() && ordinary(&metadata))
            })
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct RegistrationCut {
    pub(super) available: Vec<Registration>,
    pub(super) unavailable: Vec<Unavailable>,
    // A verified registry must survive even a failed physical observation.
    // These records authorize no claim, recovery or project work.
    unresolved: HashMap<String, String>,
    // Physical ownership of ready Spaces must remain unambiguous even
    // after the last detached folder returns.
    pub(super) trees: HashMap<String, SourceTree>,
}

impl RegistrationCut {
    pub(super) fn partial(&self) -> bool {
        !self.unavailable.is_empty()
    }

    pub(super) fn detached(&self, registration: &Registration) -> bool {
        self.unavailable
            .iter()
            .any(|entry| entry.same(registration))
    }

    pub(super) fn verified(&self) -> bool {
        let mut keys = HashSet::new();
        let mut roots = HashSet::new();
        self.unresolved.is_empty()
            && (!self.partial() || self.trees.len() == self.available.len())
            && self
                .available
                .iter()
                .all(|entry| keys.insert(&entry.physical) && roots.insert(&entry.root))
    }

    fn addresses(&self) -> HashMap<&str, &str> {
        self.available
            .iter()
            .map(|r| (r.id.as_str(), r.path.as_str()))
            .chain(
                self.unavailable
                    .iter()
                    .map(|r| (r.id.as_str(), r.path.as_str())),
            )
            .chain(
                self.unresolved
                    .iter()
                    .map(|(id, path)| (id.as_str(), path.as_str())),
            )
            .collect()
    }

    /// A physical change at another saved path cannot admit the changed
    /// project or a registry write. An unchanged, disjoint project may
    /// still use its retained lease without refreshing the publication.
    pub(super) fn readable(&self, inventory: &Inventory) -> bool {
        inventory.registrations.as_ref().is_some_and(|previous| {
            self == previous
                || (inventory.anchor.is_none()
                    && self.addresses() == previous.addresses()
                    && self.trees.len() == self.available.len())
        })
    }

    pub(super) fn same_topology(&self, previous: &Self, inventory: &Inventory) -> bool {
        self.addresses() == previous.addresses()
            && self.available.iter().all(|entry| {
                match previous.available.iter().find(|old| old.id == entry.id) {
                    Some(old) => old == entry && previous.trees.get(&entry.id)
                        .is_none_or(|tree| self.trees.get(&entry.id) == Some(tree)),
                    None => Unavailable::returned(entry),
                }
            })
            // The retained clean target includes the physical keys of its
            // ready Spaces. A root claim alone cannot prove separation
            // if an unverified ready Space moves out of a detached root.
            && previous.available.iter().all(|old| {
                !self.detached(old)
                    || inventory.clean.values().any(|clean| &clean.target.registration == old)
            })
    }

    pub(super) fn distinct(&self, entry: &Registration) -> bool {
        let own = self.trees.get(&entry.id);
        self.available
            .iter()
            .filter(|other| other.id != entry.id)
            .all(|other| {
                let other_tree = self.trees.get(&other.id);
                !own.is_some_and(|tree| tree.contains(&other.physical))
                    && !other_tree.is_some_and(|tree| tree.contains(&entry.physical))
                    && !own.zip(other_tree).is_some_and(|(a, b)| a.overlaps(b))
                    && (own.is_some() || other.root.parent() != Some(entry.root.as_path()))
                    && (other_tree.is_some() || entry.root.parent() != Some(other.root.as_path()))
            })
    }

    pub(super) fn separated(
        &self,
        gate: &StartupGate,
        entry: &Registration,
        inventory: &Inventory,
    ) -> bool {
        if !self.distinct(entry) {
            return false;
        }
        if !self.partial() {
            return true;
        }
        let Some(tree) = self.trees.get(&entry.id) else {
            return false;
        };
        let root = PathBuf::from(svode_core::system_path::user_facing_path(&entry.root));
        self.unavailable.iter().all(|missing| {
            let path = Path::new(&missing.path);
            !path.starts_with(&root)
                && !path.starts_with(&entry.path)
                && !root.starts_with(path)
                && !Path::new(&entry.path).starts_with(path)
                && !missing.ancestors.iter().any(|key| tree.contains(key))
        }) && inventory.clean.values().all(|old| {
                !self.detached(&old.target.registration)
                    || !old.target.stores.iter().any(|source| tree.contains(&source.physical))
            })
            // A prior physical claim can outlive an unavailable target
            // even when a store problem prevented clean publication.
            && gate.claims.upgrade().is_some_and(|claims| {
                claims.lock().unwrap().values().all(|claim| {
                    !claim.startup_registration.as_ref().is_some_and(|old| {
                        self.detached(old) && tree.contains(&old.physical)
                    }) && !claim.ephemeral.as_ref().is_some_and(|short| short.overlaps(tree))
                })
            })
    }

    pub(super) fn after_config_repair(&self, previous: &Self, target: &Registration) -> bool {
        !self.partial()
            && self.available == previous.available
            && !previous.trees.contains_key(&target.id)
            && self.trees.contains_key(&target.id)
            && self.trees.len() == previous.trees.len() + 1
            && previous
                .trees
                .iter()
                .all(|(id, tree)| self.trees.get(id) == Some(tree))
            && self.distinct(target)
    }

    pub(super) fn affects(&self, marker: &RoutineDiscoveryMarker, entry: &Registration) -> bool {
        StartupGate::matches_prior(marker, entry)
            || self
                .trees
                .get(&entry.id)
                .is_some_and(|tree| tree.matches_marker(marker))
    }
}

impl StartupGate {
    pub(crate) fn matches_catalogue_host(&self, runtime: &RuntimeHost) -> bool {
        std::ptr::eq(self.host.as_ref(), runtime)
    }

    pub(crate) fn saved_registry(
        &self,
    ) -> Result<registry::ProjectRegistry, RoutineDiscoveryError> {
        self.catalogue_snapshot()?.ok_or_else(unverified)
    }

    /// Only a passive catalogue reader may wait for an in-flight publication.
    /// None is never an empty registry or permission to use unverified paths.
    pub(crate) fn catalogue_snapshot(
        &self,
    ) -> Result<Option<registry::ProjectRegistry>, RoutineDiscoveryError> {
        let current = self.checked_registry()?;
        let inventory = self.inventory.lock().unwrap();
        if let Some(snapshot) = &inventory.registrations {
            let addresses = snapshot.addresses();
            if addresses.len() != current.spaces.len()
                || current.spaces.iter().any(|entry| {
                    addresses.get(entry.id.as_str()).copied() != Some(entry.path.as_str())
                })
            {
                if inventory.changing.is_some() {
                    return Ok(None);
                }
                // In particular, never turn an externally edited file
                // into a deletion signal for linked-copy reconciliation.
                return Err(unverified());
            }
        }
        Ok(Some(current))
    }

    pub(crate) async fn catalogue_publication(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.scan.lock().await
    }

    // Read without creating the registry. The elected owner's namespace
    // remains mandatory even for a diagnostic-only projection.
    pub(crate) fn checked_registry(
        &self,
    ) -> Result<registry::ProjectRegistry, RoutineDiscoveryError> {
        let dir = self.host.config_dir();
        self.owner.verify_catalogue_owner(&self.host)?;
        let file = registry::file(dir);
        let metadata = file.symlink_metadata()?;
        if !ordinary(&metadata) || !metadata.is_file() {
            return Err(unverified());
        }
        let identity = same_file::Handle::from_path(&file)?;
        let registry = registry::read_existing(dir).map_err(|_| unverified())?;
        if !ordinary(&file.symlink_metadata()?) || identity != same_file::Handle::from_path(&file)?
        {
            return Err(unverified());
        }
        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        for entry in &registry.spaces {
            let path = Path::new(&entry.path);
            if entry.id.trim().is_empty()
                || entry.path.contains('\0')
                || !ids.insert(&entry.id)
                || !path.is_absolute()
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
                || !paths.insert(path)
            {
                return Err(unverified());
            }
        }
        self.owner.verify_catalogue_owner(&self.host)?;
        Ok(registry)
    }

    pub(super) fn registration_snapshot(&self) -> Result<RegistrationCut, RoutineDiscoveryError> {
        Ok(Self::observe_registry(self.checked_registry()?))
    }

    pub(super) fn observe_registrations(&self) -> Result<RegistrationCut, RoutineDiscoveryError> {
        let snapshot = self.registration_snapshot()?;
        snapshot
            .verified()
            .then_some(snapshot)
            .ok_or_else(unverified)
    }

    fn observe_registry(registry: registry::ProjectRegistry) -> RegistrationCut {
        let mut available = Vec::new();
        let mut unavailable = Vec::new();
        let mut unresolved = HashMap::new();
        let mut trees = HashMap::new();
        for entry in registry.spaces {
            match Path::new(&entry.path).canonicalize() {
                Ok(root) => {
                    if let Ok(physical) = LocalOwner::physical_directory_key(&root) {
                        if let Ok(tree) = SourceTree::observe(&root) {
                            if !tree.has_root(&physical) {
                                unresolved.insert(entry.id, entry.path);
                                continue;
                            }
                            trees.insert(entry.id.clone(), tree);
                        }
                        available.push(Registration {
                            id: entry.id,
                            path: entry.path,
                            root,
                            physical,
                        });
                        continue;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if let Ok(missing) = Unavailable::observe(entry.clone()) {
                        unavailable.push(missing);
                        continue;
                    }
                }
                Err(_) => {}
            }
            unresolved.insert(entry.id, entry.path);
        }
        available.sort_by(|left, right| left.id.cmp(&right.id));
        unavailable.sort_by(|left, right| left.id.cmp(&right.id));
        RegistrationCut {
            available,
            unavailable,
            unresolved,
            trees,
        }
    }

    // Bootstrap, single-source recovery and topology transitions still
    // require every registration. Only the complete driver may publish
    // an explicitly partial observation.
    pub(super) fn registrations(&self) -> Result<RegistrationCut, RoutineDiscoveryError> {
        let cut = self.observe_registrations()?;
        if cut.partial() {
            return Err(unverified());
        }
        Ok(cut)
    }

    pub(super) fn allows_config_fallback(
        &self,
        inventory: &Inventory,
        registration: &Registration,
        expected: Option<&ProjectLease>,
    ) -> bool {
        let address = self.host.local_project_address(registration.id.clone());
        inventory.changing.is_none()
            && !inventory.clean.contains_key(&address)
            && inventory
                .registrations
                .as_ref()
                .is_some_and(|cut| cut.distinct(registration))
            && inventory.prior.is_empty()
            && self.full_observation_locked(inventory)
            && self.recovery_claim(registration).is_some_and(|lease| {
                expected.is_none_or(|claim| lease.matches_generation(&claim.observe_generation()))
                    && self
                        .owner
                        .physical_project_keys(
                            &self.host,
                            &lease,
                            &registration.root,
                            &registration.root,
                        )
                        .is_ok_and(|keys| keys[2] == registration.physical)
            })
    }

    /// Project the whole list (or one snapshot) under a single inventory.
    /// No row reads a config until its retained source has been verified.
    pub(crate) fn catalogue_rows(
        &self,
        registry: &registry::ProjectRegistry,
        entries: &[registry::RegistryEntry],
    ) -> Result<Vec<SpaceInfo>, RuntimeError> {
        use crate::project_provisioning::{listed_project_info, unavailable_project_info};
        let inventory = self.inventory.lock().unwrap();
        let observed = Self::observe_registry(registry.clone());
        let verified = Some(&observed).filter(|cut| {
            inventory.publication != Publication::Closed
                && cut.verified()
                && cut.readable(&inventory)
                && self.current_continuity(&inventory, cut)
        });
        if registry.spaces.is_empty() && verified.is_none() {
            // There is no diagnostic row on which to convey refusal.
            return Err(RuntimeError::AddressDenied);
        }
        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            let address = self.host.local_project_address(entry.id.clone());
            if let Some(cut) = verified
                && let Some(registration) = cut.available.iter().find(|r| r.id == entry.id)
                && !Self::changing_project(&inventory, &address)
            {
                if self.allows_in_cut(&inventory, cut, &address) {
                    let mut info = listed_project_info(entry);
                    if cut.partial()
                        || cut.available.len() != inventory.clean.len()
                        || inventory.registrations.as_ref() != Some(cut)
                    {
                        info.project_restriction = Some(ProjectRestriction::TopologyLocked);
                    }
                    rows.push(info);
                    continue;
                }
                // The existing explicit config repair has no operational
                // route or store. Only a full observation may offer it.
                if self.allows_config_fallback(&inventory, registration, None) {
                    let info = listed_project_info(entry);
                    if info.config_unreadable.is_some() {
                        rows.push(info);
                        continue;
                    }
                }
            }
            let missing = observed.unavailable.iter().any(|r| r.id == entry.id);
            #[cfg(windows)]
            let missing = missing
                || (observed.unresolved.contains_key(&entry.id)
                    && missing_drive(Path::new(&entry.path)));
            let (status, restriction) = if missing {
                (SpaceStatus::Missing, ProjectRestriction::MissingFolder)
            } else {
                (SpaceStatus::Broken, ProjectRestriction::Unverified)
            };
            let mut info = unavailable_project_info(entry, status);
            info.project_restriction = Some(restriction);
            rows.push(info);
        }
        if self.checked_registry().as_ref().ok() != Some(registry)
            || verified.is_some_and(|cut| {
                self.observe_registrations().as_ref().ok() != Some(cut)
                    || !self.current_continuity(&inventory, cut)
                    || rows
                        .iter()
                        .filter(|row| {
                            row.status == SpaceStatus::Ready && row.config_unreadable.is_none()
                        })
                        .any(|row| {
                            !self.allows_in_cut(
                                &inventory,
                                cut,
                                &self.host.local_project_address(row.id.clone()),
                            )
                        })
            })
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(rows)
    }
}

impl ProjectRuntime {
    pub fn startup_catalogue_available(&self) -> bool {
        self.startup.as_ref().is_some_and(|gate| {
            gate.saved_registry()
                .is_ok_and(|registry| !registry.spaces.is_empty() || gate.topology_current())
        })
    }

    /// An exact clean registration can be opened directly, without
    /// topology preparation or recording an opening during a partial cut.
    pub fn isolated_selection(&self, root: &Path) -> bool {
        self.startup.as_ref().is_some_and(|gate| {
            let inventory = gate.inventory.lock().unwrap();
            let Some(registrations) = inventory
                .registrations
                .as_ref()
                .filter(|_| !gate.topology_current_locked(&inventory))
            else {
                return false;
            };
            registrations.available.iter().any(|registration| {
                registration.root == root
                    && gate.allows_locked(
                        &inventory,
                        &gate.host.local_project_address(registration.id.clone()),
                    )
            })
        })
    }

    pub fn startup_allows_config_repair(
        &self,
        id: &str,
        root: &Path,
        claim: &ProjectLease,
    ) -> bool {
        self.startup.as_ref().is_none_or(|gate| {
            let inventory = gate.inventory.lock().unwrap();
            inventory.registrations.as_ref().is_some_and(|cut| {
                cut.available.iter().any(|registration| {
                    registration.id == id
                        && registration.root == root
                        && gate.allows_config_fallback(&inventory, registration, Some(claim))
                })
            })
        })
    }
}
