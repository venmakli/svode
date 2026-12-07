//! Prepared initial recovery protection. No live Work or persistent owner is
//! synthesized from historical markers, stores or a normal terminal outcome.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use svode_core::git::{access::RepositoryAccessState, cli::GitCli};
use svode_core::index::IndexKey;
use svode_core::page::{SpaceReadiness, registered_spaces, space_reference_status};
use svode_core::project::registry;
use svode_core::routines::boot_witness::{LocalBootObservation, RoutinePhysicalBootBinding};
use svode_core::routines::model::{RoutineActionType, RoutineOwnerDescriptor, RoutineOwnerKind};
use svode_core::routines::store_state::{DatabaseIncarnation, RoutineStoreState};

use crate::channel::RequestAddress;
use crate::identity::{ProjectAddress, RuntimeHost};
use crate::lifecycle::{Guarantees, Lifecycle, Work};
use crate::local::{
    LocalOwner, Placement, ProjectLease, RoutineDiscoveryCut, RoutineDiscoveryError,
    RoutineDiscoveryMarker,
};
use crate::routine_execution::boot_witness::{
    RoutineBootRecoveryError, observe_local_boot_session, resolve_registered_routine_source,
};

use super::ProjectRuntime;

type Claims = Mutex<HashMap<PathBuf, ProjectLease>>;

#[derive(Clone, PartialEq, Eq)]
struct Registration {
    id: String,
    path: String,
    root: PathBuf,
    physical: String,
}

#[derive(Clone, PartialEq, Eq)]
struct StoreSource {
    key: IndexKey,
    dir: PathBuf,
    binding: RoutinePhysicalBootBinding,
}

#[derive(Clone, PartialEq, Eq)]
struct SpaceRegistration {
    id: String,
    path: String,
    repo: Option<String>,
    readiness: SpaceReadiness,
}

#[derive(Clone, PartialEq, Eq)]
struct Target {
    registration: Registration,
    spaces: Vec<SpaceRegistration>,
    stores: Vec<StoreSource>,
}

struct CleanProject {
    target: Target,
    claim: crate::local::ProjectLeaseWitness,
    databases: Vec<DatabaseIncarnation>,
}

#[derive(Default)]
struct Inventory {
    // None is an unknown complete inventory, never a clean empty list.
    registrations: Option<Vec<Registration>>,
    anchor: Option<Arc<RoutineDiscoveryCut>>,
    prior: Vec<RoutineDiscoveryMarker>,
    clean: HashMap<ProjectAddress, CleanProject>,
}

/// One in-memory startup protection shared by the existing Lifecycle and
/// ProjectRuntime. The actual claim map remains the sole physical hold.
pub(crate) struct StartupGate {
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    claims: Weak<Claims>,
    inventory: Mutex<Inventory>,
    scan: tokio::sync::Mutex<()>,
}

impl StartupGate {
    fn new(host: Arc<RuntimeHost>, owner: LocalOwner, claims: &Arc<Claims>) -> Self {
        Self {
            host,
            owner,
            claims: Arc::downgrade(claims),
            inventory: Mutex::default(),
            scan: tokio::sync::Mutex::default(),
        }
    }

    // A missing registry cannot be treated as an empty installation.
    fn registrations(&self) -> Result<Vec<Registration>, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        if !registry::file(self.host.config_dir()).is_file() {
            return Err(unverified());
        }
        let registry = self.host.projects().map_err(|_| unverified())?;
        let mut ids = HashSet::new();
        let mut physical = HashSet::new();
        let mut registrations = Vec::with_capacity(registry.spaces.len());
        for entry in registry.spaces {
            let root = Path::new(&entry.path).canonicalize()?;
            let key = LocalOwner::physical_directory_key(&root)?;
            if entry.id.is_empty() || !ids.insert(entry.id.clone()) || !physical.insert(key.clone())
            {
                return Err(unverified());
            }
            registrations.push(Registration {
                id: entry.id,
                path: entry.path,
                root,
                physical: key,
            });
        }
        registrations.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(registrations)
    }

    fn target(
        &self,
        address: &ProjectAddress,
        registrations: &[Registration],
        lease: &ProjectLease,
    ) -> Result<Target, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        if address.machine_id != self.host.identity().machine.id {
            return Err(unverified());
        }
        let registration = registrations
            .iter()
            .find(|entry| entry.id == address.project_id)
            .cloned()
            .ok_or_else(unverified)?;
        let mut spaces = Vec::new();
        let mut store_ids = vec!["root".to_owned()];
        let mut ids = HashSet::from(["root".to_owned()]);
        let mut paths = HashSet::new();
        for reference in registered_spaces(&registration.root).map_err(|_| unverified())? {
            if reference.id.is_empty()
                || !ids.insert(reference.id.clone())
                || reference.path.is_empty()
                || matches!(reference.path.as_str(), "." | "..")
                || reference.path.contains(['/', '\\'])
                || !paths.insert(reference.path.clone())
            {
                return Err(unverified());
            }
            let readiness = space_reference_status(
                &registration.root,
                &reference.path,
                reference.repo.as_deref(),
            );
            if readiness == SpaceReadiness::Ready {
                store_ids.push(reference.id.clone());
            }
            spaces.push(SpaceRegistration {
                id: reference.id,
                path: reference.path,
                repo: reference.repo,
                readiness,
            });
        }
        spaces.sort_by(|left, right| left.id.cmp(&right.id));
        store_ids.sort();
        let mut stores = Vec::new();
        let mut source_keys = HashSet::new();
        for id in store_ids {
            let descriptor = RoutineOwnerDescriptor {
                kind: if id == "root" {
                    RoutineOwnerKind::Project
                } else {
                    RoutineOwnerKind::Space
                },
                space_id: id,
                owner_path: ".".into(),
            };
            let (source, binding) = resolve_registered_routine_source(
                &self.host,
                &self.owner,
                lease,
                &address.project_id,
                address.machine_id,
                &descriptor,
            )?;
            if source.project_path != registration.root
                || !binding.matches_project_key(&registration.physical)
                || !source_keys.insert(LocalOwner::physical_directory_key(&source.space_path)?)
            {
                return Err(unverified());
            }
            stores.push(StoreSource {
                key: source.index_key,
                dir: source.space_path,
                binding,
            });
        }
        Ok(Target {
            registration,
            spaces,
            stores,
        })
    }

    pub(crate) fn owns_claim(&self, root: &Path, lease: &ProjectLease) -> bool {
        root.canonicalize().is_ok_and(|canonical| canonical == root)
            // Read-only recovery may claim an exactly registered root even
            // if another source or the installation anchor is unknown. It
            // may not open arbitrary roots from a historic marker/hash.
            && self.host.projects().is_ok_and(|registry| registry.spaces.iter().any(|entry|
                Path::new(&entry.path).canonicalize().is_ok_and(|path| path == root)))
            && self
                .owner
                .physical_project_keys(&self.host, lease, root, root)
                .is_ok()
    }

    fn claim(&self, root: &Path) -> Option<ProjectLease> {
        self.claims.upgrade()?.lock().unwrap().get(root).cloned()
    }

    fn is_current(
        &self,
        address: &ProjectAddress,
        registrations: &[Registration],
        clean: &CleanProject,
    ) -> bool {
        let Some(lease) = self.claim(&clean.target.registration.root) else {
            return false;
        };
        lease.matches_generation(&clean.claim)
            && clean
                .target
                .stores
                .iter()
                .zip(&clean.databases)
                .all(|(source, identity)| identity.matches_existing_recovery_store(&source.dir))
            && self
                .target(address, registrations, &lease)
                .is_ok_and(|target| target == clean.target)
    }

    fn matches_prior(marker: &RoutineDiscoveryMarker, registration: &Registration) -> bool {
        marker.project_id() == registration.id
            || marker
                .physical_binding()
                .matches_project_key(&registration.physical)
    }

    fn is_prior(
        &self,
        marker: &RoutineDiscoveryMarker,
        registrations: &[Registration],
        inventory: &Inventory,
    ) -> bool {
        let address = self
            .host
            .local_project_address(marker.project_id().to_owned());
        marker.runtime().instance_id != self.host.identity().instance_id
            || !inventory.clean.get(&address).is_some_and(|clean| {
                marker
                    .physical_binding()
                    .matches_project_key(&clean.target.registration.physical)
                    && self.is_current(&address, registrations, clean)
            })
    }

    fn current_continuity(&self, inventory: &Inventory, registrations: &[Registration]) -> bool {
        let Some(anchor) = &inventory.anchor else {
            return false;
        };
        // The transaction may belong to an in-flight current marked Work.
        // Refuse this new admission/retirement rather than wait under the
        // Lifecycle lock or convert a busy/unknown anchor into an empty set.
        self.owner
            .try_reobserve_routine_discovery_cut(&self.host, anchor)
            .is_ok_and(|markers| {
                let prior: Vec<_> = markers
                    .into_iter()
                    .filter(|marker| self.is_prior(marker, registrations, inventory))
                    .collect();
                prior == inventory.prior
            })
    }

    fn allows_locked(&self, inventory: &Inventory, address: &ProjectAddress) -> bool {
        let Some(registrations) = &inventory.registrations else {
            return false;
        };
        let Some(clean) = inventory.clean.get(address) else {
            return false;
        };
        self.registrations()
            .is_ok_and(|current| &current == registrations)
            && self.current_continuity(inventory, registrations)
            && !inventory
                .prior
                .iter()
                .any(|marker| Self::matches_prior(marker, &clean.target.registration))
            && self.is_current(address, registrations, clean)
    }

    pub(crate) fn allows_project(&self, address: &ProjectAddress) -> bool {
        self.allows_locked(&self.inventory.lock().unwrap(), address)
    }

    pub(crate) fn allows_work(&self, work: &Work, project: Option<&ProjectAddress>) -> bool {
        let Some(project) = project else { return false };
        if let Work::Operation { address, .. } = work {
            if !matches!(address,
                RequestAddress::Project { project: addressed } |
                RequestAddress::Space { project: addressed, .. } if addressed == project)
            {
                return false;
            }
        }
        let inventory = self.inventory.lock().unwrap();
        if !self.allows_locked(&inventory, project) {
            return false;
        }
        if let Work::AgentTurn { cwd, .. } = work {
            return cwd.canonicalize().is_ok_and(|cwd| {
                cwd.starts_with(&inventory.clean[project].target.registration.root)
            });
        }
        true
    }

    /// Refuse release for unresolved logical IDs, the same original physical
    /// root (including an alias), or an unknown complete inventory.
    pub(crate) fn allows_path(&self, root: &Path) -> bool {
        let Ok(root) = root.canonicalize() else {
            return false;
        };
        let inventory = self.inventory.lock().unwrap();
        let Some(registrations) = &inventory.registrations else {
            return false;
        };
        let Some(entry) = registrations.iter().find(|entry| entry.root == root) else {
            return false;
        };
        self.allows_locked(
            &inventory,
            &self.host.local_project_address(entry.id.clone()),
        )
    }

    pub(crate) fn allows_shutdown(&self) -> bool {
        let inventory = self.inventory.lock().unwrap();
        let Some(registrations) = &inventory.registrations else {
            return false;
        };
        inventory.prior.is_empty()
            && self
                .registrations()
                .is_ok_and(|current| &current == registrations)
            && self.current_continuity(&inventory, registrations)
            && registrations.iter().all(|entry| {
                let address = self.host.local_project_address(entry.id.clone());
                inventory
                    .clean
                    .get(&address)
                    .is_some_and(|clean| self.is_current(&address, registrations, clean))
            })
    }

    fn unknown(&self) {
        self.inventory.lock().unwrap().registrations = None;
    }

    async fn observe(
        &self,
        address: &ProjectAddress,
        routines: &RoutineStoreState,
    ) -> Result<bool, RoutineDiscoveryError> {
        let _scan = self.scan.lock().await;
        // The selected project has no writer before a clean initial proof.
        // Do not reclassify current owner's ordinary runs as startup history.
        if self.allows_project(address) {
            return Ok(true);
        }
        // An old successful cut cannot be rebound to a changed source.
        // The later recovery/consumer composition owns that transition.
        if self.inventory.lock().unwrap().clean.contains_key(address) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let result = self.observe_initial(address, routines).await;
        if result.is_err() {
            self.unknown();
        }
        result
    }

    async fn recover_prior_action(
        &self,
        address: &ProjectAddress,
        runtime: &ProjectRuntime,
        action: RoutineActionType,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
        remote: Option<(&RepositoryAccessState, &GitCli)>,
    ) -> Result<bool, RoutineDiscoveryError> {
        let _scan = self.scan.lock().await;
        // No recovery writer may obtain authority from a previously clean
        // current owner or from an already-admitted current Work.
        if self.inventory.lock().unwrap().clean.contains_key(address) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let result = self
            .recover_prior_action_initial(address, runtime, action, observe_boot, remote)
            .await;
        if result.is_err() {
            self.unknown();
        }
        result
    }

    async fn recover_prior_action_initial(
        &self,
        address: &ProjectAddress,
        runtime: &ProjectRuntime,
        action: RoutineActionType,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
        remote: Option<(&RepositoryAccessState, &GitCli)>,
    ) -> Result<bool, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let registrations = self.registrations()?;
        let registration = registrations
            .iter()
            .find(|entry| entry.id == address.project_id)
            .ok_or_else(unverified)?;
        let lease = self.claim(&registration.root).ok_or_else(unverified)?;
        let claim = lease.observe_generation();
        let target = self.target(address, &registrations, &lease)?;
        let (anchor, markers) = self.owner.read_prior_recovery_inventory(&self.host)?;
        if let Some(previous) = &self.inventory.lock().unwrap().anchor {
            previous.same_incarnation(&anchor)?;
        }
        // Only the exact current registered original source may be
        // inspected. Retargets, logical/physical aliases and other action
        // types remain in the complete inventory and keep their fences.
        let current_startup = || {
            !self.inventory.lock().unwrap().clean.contains_key(address)
                && self
                    .registrations()
                    .is_ok_and(|current| current == registrations)
                && self
                    .target(address, &registrations, &lease)
                    .is_ok_and(|current| current == target)
                && self
                    .claim(&registration.root)
                    .is_some_and(|current| current.matches_generation(&claim))
        };
        for marker in markers {
            if marker.action() != action
                || marker.project_id() != registration.id
                || !marker
                    .physical_binding()
                    .matches_project_key(&registration.physical)
                || marker.runtime().instance_id == self.host.identity().instance_id
            {
                continue;
            }
            match action {
                RoutineActionType::RunAgent => {
                    self.owner
                        .recover_prior_marked_acp_after_boot(
                            &self.host,
                            &lease,
                            runtime,
                            &marker,
                            &anchor,
                            observe_boot,
                            remote,
                            current_startup,
                        )
                        .await?;
                }
                RoutineActionType::UpdateProperties => {
                    self.owner
                        .recover_prior_marked_property_after_boot(
                            &self.host,
                            &lease,
                            runtime,
                            &marker,
                            &anchor,
                            observe_boot,
                            remote,
                            current_startup,
                        )
                        .await?;
                }
            }
        }
        // Recovery/clearance alone is not a clean startup credential.
        // Re-read every applicable current verified store and the complete
        // anchored inventory under this same startup owner and lease.
        if !current_startup() {
            return Err(unverified());
        }
        self.observe_initial(address, runtime.routines()).await
    }

    async fn observe_initial(
        &self,
        address: &ProjectAddress,
        routines: &RoutineStoreState,
    ) -> Result<bool, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let registrations = self.registrations()?;
        let registration = registrations
            .iter()
            .find(|entry| entry.id == address.project_id)
            .cloned()
            .ok_or_else(unverified)?;
        let lease = self.claim(&registration.root).ok_or_else(unverified)?;
        let target = self.target(address, &registrations, &lease)?;
        let before = Arc::new(self.owner.begin_routine_discovery_cut(&self.host)?);
        // Hold every current verified store under the existing per-key lock
        // through the complete source/marker recheck and gate publication.
        let mut stores = Vec::with_capacity(target.stores.len());
        let mut blocked = false;
        for source in &target.stores {
            let store = routines
                .hold_verified_discovery_store(&source.key, &source.dir)
                .await?;
            blocked |= store.has_recovery_blockers().await?;
            stores.push(store);
        }
        let claim = lease.observe_generation();
        // Marker write and startup publication use the same actual namespace
        // transaction. No row is settled, no marker is removed.
        self.owner
            .finish_routine_discovery_cut(&self.host, &before, |after| {
                if self.registrations()? != registrations
                    || self.target(address, &registrations, &lease)? != target
                    || !self
                        .claim(&registration.root)
                        .is_some_and(|current| current.matches_generation(&claim))
                {
                    return Err(unverified());
                }
                for store in &stores {
                    store.recheck_incarnation()?;
                }
                let mut inventory = self.inventory.lock().unwrap();
                if let Some(anchor) = &inventory.anchor {
                    anchor.same_incarnation(&before)?;
                }
                let prior: Vec<_> = after
                    .into_iter()
                    .filter(|marker| self.is_prior(marker, &registrations, &inventory))
                    .collect();
                let clean = !blocked
                    && !prior
                        .iter()
                        .any(|marker| Self::matches_prior(marker, &registration));
                inventory.prior = prior;
                inventory.anchor = Some(before.clone());
                inventory.registrations = Some(registrations);
                if clean {
                    inventory.clean.insert(
                        address.clone(),
                        CleanProject {
                            target: target.clone(),
                            claim,
                            databases: stores.iter().map(|store| store.incarnation()).collect(),
                        },
                    );
                }
                Ok(clean)
            })
    }
}

impl ProjectRuntime {
    /// Explicit isolated prepared composition; ordinary embedded and existing
    /// standalone paths never select this startup gate. One real owner,
    /// lifecycle and ProjectRuntime, with the existing verified store owner.
    pub fn prepared_startup_recovery(
        host: Arc<RuntimeHost>,
        owner: LocalOwner,
        guarantees: Guarantees,
    ) -> Result<(Self, Lifecycle), RoutineDiscoveryError> {
        if owner.identity().placement != Placement::Standalone
            || owner.identity().instance_id != host.identity().instance_id
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let mut projects = Self::with_routine_policy(true, true);
        let gate = Arc::new(StartupGate::new(host.clone(), owner, &projects.claims));
        let lifecycle =
            Lifecycle::with_startup_gate(host.identity().instance_id, guarantees, gate.clone());
        projects.startup = Some(gate);
        Ok((projects, lifecycle))
    }

    /// Prepared ACP recovery of an installation's prior exact anchored
    /// markers for this project. No run, launch, scope or boot ID can be
    /// supplied by the caller. Only a fresh native local observation may
    /// establish the exceptional changed-boot settlement.
    pub async fn recover_startup_acp_project(
        &self,
        address: &ProjectAddress,
    ) -> Result<bool, RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let observe = || {
            observe_local_boot_session(&gate.host)
                .map_err(RoutineBootRecoveryError::from)
                .map_err(RoutineDiscoveryError::from)
        };
        self.recover_startup_action_inner(address, RoutineActionType::RunAgent, &observe, None)
            .await
    }

    /// Prepared startup with the host's existing Git/access owner, also
    /// recovering exact ACP remote intents that precede a run row. The
    /// repository is derived from the anchored registered source, not a
    /// supplied path, claim candidate, snapshot or proof.
    pub async fn recover_startup_acp_project_with_remote(
        &self,
        address: &ProjectAddress,
        access: &RepositoryAccessState,
        cli: &GitCli,
    ) -> Result<bool, RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let observe = || {
            observe_local_boot_session(&gate.host)
                .map_err(RoutineBootRecoveryError::from)
                .map_err(RoutineDiscoveryError::from)
        };
        self.recover_startup_action_inner(
            address,
            RoutineActionType::RunAgent,
            &observe,
            Some((access, cli)),
        )
        .await
    }

    /// Prepared prior admitted property recovery. No caller-selected run or
    /// action permit and no inference from current Page contents.
    pub async fn recover_startup_property_project(
        &self,
        address: &ProjectAddress,
    ) -> Result<bool, RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let observe = || {
            observe_local_boot_session(&gate.host)
                .map_err(RoutineBootRecoveryError::from)
                .map_err(RoutineDiscoveryError::from)
        };
        self.recover_startup_action_inner(
            address,
            RoutineActionType::UpdateProperties,
            &observe,
            None,
        )
        .await
    }

    /// Prepared exact prior property recovery, including an actual read-only
    /// observation of a pending remote claim. No current action permission.
    pub async fn recover_startup_property_project_with_remote(
        &self,
        address: &ProjectAddress,
        access: &RepositoryAccessState,
        cli: &GitCli,
    ) -> Result<bool, RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let observe = || {
            observe_local_boot_session(&gate.host)
                .map_err(RoutineBootRecoveryError::from)
                .map_err(RoutineDiscoveryError::from)
        };
        self.recover_startup_action_inner(
            address,
            RoutineActionType::UpdateProperties,
            &observe,
            Some((access, cli)),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn recover_startup_property_remote_with_test_observation(
        &self,
        address: &ProjectAddress,
        access: &RepositoryAccessState,
        cli: &GitCli,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
    ) -> Result<bool, RoutineDiscoveryError> {
        self.recover_startup_action_inner(
            address,
            RoutineActionType::UpdateProperties,
            observe_boot,
            Some((access, cli)),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn recover_startup_property_with_test_observation(
        &self,
        address: &ProjectAddress,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
    ) -> Result<bool, RoutineDiscoveryError> {
        self.recover_startup_action_inner(
            address,
            RoutineActionType::UpdateProperties,
            observe_boot,
            None,
        )
        .await
    }

    async fn recover_startup_action_inner(
        &self,
        address: &ProjectAddress,
        action: RoutineActionType,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
        remote: Option<(&RepositoryAccessState, &GitCli)>,
    ) -> Result<bool, RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let root = gate
            .host
            .resolve_project(address)
            .map_err(|_| RoutineDiscoveryError::Unverified)?;
        let root = Path::new(&root.path).canonicalize()?;
        let _project = self.lifecycle_gate(&root).lock_owned().await;
        gate.recover_prior_action(address, self, action, observe_boot, remote)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn recover_startup_acp_with_test_observation(
        &self,
        address: &ProjectAddress,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
    ) -> Result<bool, RoutineDiscoveryError> {
        self.recover_startup_action_inner(address, RoutineActionType::RunAgent, observe_boot, None)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn recover_startup_acp_remote_with_test_observation(
        &self,
        address: &ProjectAddress,
        access: &RepositoryAccessState,
        cli: &GitCli,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
    ) -> Result<bool, RoutineDiscoveryError> {
        self.recover_startup_action_inner(
            address,
            RoutineActionType::RunAgent,
            observe_boot,
            Some((access, cli)),
        )
        .await
    }

    /// Initial observation uses only the existing current physical claim and
    /// opened verified stores. A refused old claim or partial inventory cannot
    /// authorize a new Work, and a retry never creates a replacement store.
    pub async fn observe_startup_project(
        &self,
        address: &ProjectAddress,
    ) -> Result<bool, RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let root = gate
            .host
            .resolve_project(address)
            .map_err(|_| RoutineDiscoveryError::Unverified)?;
        let root = Path::new(&root.path).canonicalize()?;
        let _project = self.lifecycle_gate(&root).lock_owned().await;
        gate.observe(address, &self.routines).await
    }
}
