//! Server catalogue, registration and physical project ownership.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use crate::routine_execution::attempt::RoutinePhysicalSource;
use svode_core::git::access::RepositoryAccessState;
use svode_core::index::IndexKey;
use svode_core::page::{SpaceReadiness, registered_spaces, space_reference_status};
use svode_core::project::registry;
use svode_core::routines::RoutineStoreError;
use svode_core::routines::model::{RoutineOwnerDescriptor, RoutineOwnerKind};

use svode_core::routines::store_state::{
    DatabaseIncarnation, RoutineStoreState, StartupRoutineStoreHold,
};

use crate::identity::RuntimeHost;
use crate::lifecycle::{Guarantees, Lifecycle, Work};
use crate::local::{LocalOwner, Placement, ProjectLease, ProjectStartupError};
use crate::registry::OperationMembership;
use crate::routine_execution::attempt::resolve_registered_routine_source;
use svode_protocol::{
    ProjectAddress, RequestAddress, RuntimeError,
    routing::{Kind, Scope},
};

use super::{Claims, ProjectClaim, ProjectRuntime};

mod active_projection;
mod availability;
mod config_repair;
pub use active_projection::LocalMcpActiveContextUpdate;
use availability::RegistrationCut;
pub use config_repair::ProtectedConfigRepair;
mod current_dispatch;
pub use current_dispatch::{
    AcceptedCurrentRoutineExecution, CurrentAutomaticDispatchError, CurrentAutomaticRoutineRequest,
    CurrentLocalAutomaticRefusal, CurrentManualAdmissionRefusal, CurrentManualDispatchError,
    CurrentRoutineAction, CurrentRoutineDispatch, CurrentRoutineDispatchRequest,
    CurrentRoutinePreflightError, CurrentRoutinePromptRefusal, CurrentRoutinePromptResult,
    CurrentRoutineReady, CurrentRoutineTaskOutcome, CurrentRoutineUnavailable,
    CurrentSchedulerDispatches, PreparedCurrentAutomaticAcpDispatch,
    PreparedCurrentAutomaticDispatch, PreparedCurrentAutomaticIntent,
    PreparedCurrentAutomaticPropertyDispatch, PreparedCurrentManualDispatch,
    PreparedCurrentManualExecution, PreparedCurrentRoutineExecution, RoutineCatalogReadSource,
};
pub(crate) use current_dispatch::{CurrentPropertySelection, CurrentRoutineExecutionCustody};
mod driver;
mod ephemeral;
mod managed_agent;
pub use managed_agent::ManagedAgentOrigin;
mod topology;
pub use driver::{StartupRecoveryProject, StartupRecoveryReport, StartupRecoveryState};
pub(super) use ephemeral::EphemeralClaimEntry;
pub use ephemeral::PreparedLocalMcpClaim;
pub use topology::ProtectedTopology;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Registration {
    id: String,
    path: String,
    root: PathBuf,
    physical: String,
}

impl Registration {
    fn conflicts_with(&self, other: &Self) -> bool {
        self.id == other.id || self.root == other.root || self.physical == other.physical
    }
}

#[derive(Clone, PartialEq, Eq)]
struct StoreSource {
    key: IndexKey,
    dir: PathBuf,
    physical: String,
    binding: RoutinePhysicalSource,
}

#[derive(Clone, PartialEq, Eq)]
struct SpaceRegistration {
    id: String,
    path: String,
    repo: Option<String>,
    readiness: SpaceReadiness,
}

fn observe_space_registrations(root: &Path) -> Result<Vec<SpaceRegistration>, ProjectStartupError> {
    let unverified = || ProjectStartupError::Unverified;
    let mut spaces = Vec::new();
    let mut ids = HashSet::from(["root".to_owned()]);
    let mut paths = HashSet::new();
    for reference in registered_spaces(root).map_err(|_| unverified())? {
        if reference.id.is_empty()
            || !ids.insert(reference.id.clone())
            || reference.path.is_empty()
            || matches!(reference.path.as_str(), "." | "..")
            || reference.path.contains(['/', '\\'])
            || !paths.insert(reference.path.clone())
        {
            return Err(unverified());
        }
        let readiness = space_reference_status(root, &reference.path, reference.repo.as_deref());
        spaces.push(SpaceRegistration {
            id: reference.id,
            path: reference.path,
            repo: reference.repo,
            readiness,
        });
    }
    spaces.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(spaces)
}

#[derive(Clone, PartialEq, Eq)]
struct Target {
    registration: Registration,
    spaces: Vec<SpaceRegistration>,
    stores: Vec<StoreSource>,
}

/// A non-index store hold retains the exact registered recovery-only
/// generation and complete target; it cannot keep a replaced gate alive.
struct StartupStoreHold {
    clean: bool,
    gate: Weak<StartupGate>,
    address: ProjectAddress,
    registrations: RegistrationCut,
    target: Target,
    lease: ProjectLease,
}

fn unavailable_startup_source() -> RoutineStoreError {
    RoutineStoreError::General(
        "Startup Routines source is not an exact retained registered recovery claim".into(),
    )
}

impl StartupRoutineStoreHold for StartupStoreHold {
    fn recheck(&self) -> Result<(), RoutineStoreError> {
        let gate = self.gate.upgrade().ok_or_else(unavailable_startup_source)?;
        let clean = gate
            .inventory
            .lock()
            .unwrap()
            .clean
            .contains_key(&self.address);
        if clean != self.clean
            || (self.clean && !gate.allows_project(&self.address))
            || !gate
                .observe_registrations()
                .is_ok_and(|current| current == self.registrations)
            || !gate
                .recovery_claim(&self.target.registration)
                .is_some_and(|claim| claim.matches_generation(&self.lease.observe_generation()))
            || !gate
                .target(&self.address, &self.registrations, &self.lease)
                .is_ok_and(|target| target == self.target)
        {
            return Err(unavailable_startup_source());
        }
        Ok(())
    }
}

struct CleanProject {
    target: Target,
    claim: crate::local::ProjectLeaseWitness,
}

#[derive(Default, PartialEq, Eq)]
enum Publication {
    #[default]
    Closed,
    CompleteDriver,
}

#[derive(Default)]
struct Inventory {
    // Retain the last topology even while closed. A retry may reobserve
    // availability, but can never publish external changes to the registry.
    registrations: Option<RegistrationCut>,
    publication: Publication,
    clean: HashMap<ProjectAddress, Arc<CleanProject>>,
    // A provisioning claim is visible only to the existing preparation
    // Git host, never to ordinary Work, stores or service open.
    preparation: Option<(PathBuf, crate::local::ProjectLeaseWitness)>,
    // The existing topology scan owns this exact native root until
    // publication. New Work cannot enter a changing source.
    changing: Option<PathBuf>,
}

/// One in-memory startup protection shared by the existing Lifecycle and
/// ProjectRuntime. The actual claim map remains the sole physical hold.
pub(crate) struct StartupGate {
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    claims: Weak<Claims>,
    inventory: Mutex<Inventory>,
    scan: tokio::sync::Mutex<()>,
    active_projection: Mutex<active_projection::ActiveProjectionState>,
}

impl StartupGate {
    fn new(host: Arc<RuntimeHost>, owner: LocalOwner, claims: &Arc<Claims>) -> Self {
        Self {
            host,
            owner,
            claims: Arc::downgrade(claims),
            inventory: Mutex::default(),
            scan: tokio::sync::Mutex::default(),
            active_projection: Mutex::default(),
        }
    }

    fn target(
        &self,
        address: &ProjectAddress,
        registrations: &RegistrationCut,
        lease: &ProjectLease,
    ) -> Result<Target, ProjectStartupError> {
        let unverified = || ProjectStartupError::Unverified;
        if address.machine_id != self.host.identity().machine.id {
            return Err(unverified());
        }
        let registration = registrations
            .available
            .iter()
            .find(|entry| entry.id == address.project_id)
            .cloned()
            .ok_or_else(unverified)?;
        if !registrations.distinct(&registration) {
            return Err(unverified());
        }
        let spaces = observe_space_registrations(&registration.root)?;
        let mut store_ids = vec!["root".to_owned()];
        store_ids.extend(
            spaces
                .iter()
                .filter(|space| space.readiness == SpaceReadiness::Ready)
                .map(|space| space.id.clone()),
        );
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
            let physical = LocalOwner::physical_directory_key(&source.space_path)?;
            if source.project_path != registration.root
                || !binding.matches_project_key(&registration.physical)
                || !source_keys.insert(physical.clone())
            {
                return Err(unverified());
            }
            stores.push(StoreSource {
                key: source.index_key,
                dir: source.space_path,
                physical,
                binding,
            });
        }
        Ok(Target {
            registration,
            spaces,
            stores,
        })
    }

    fn registration_for_recovery_claim(
        &self,
        address: &ProjectAddress,
    ) -> Result<Registration, ProjectStartupError> {
        if address.machine_id != self.host.identity().machine.id {
            return Err(ProjectStartupError::Unverified);
        }
        self.observe_registrations()?
            .available
            .into_iter()
            .find(|entry| entry.id == address.project_id)
            .ok_or(ProjectStartupError::Unverified)
    }

    // Called with the existing per-project lifecycle gate held. Check the
    // exact registration again after waiting for that gate and for native
    // ownership. No project service or routine store participates in this
    // acquisition.
    async fn retain_registered_claim(
        &self,
        address: &ProjectAddress,
        registration: Registration,
    ) -> Result<(), ProjectStartupError> {
        let _scan = self.scan.lock().await;
        self.retain_registered_claim_locked(address, registration)
            .await
    }

    async fn retain_registered_claim_locked(
        &self,
        address: &ProjectAddress,
        registration: Registration,
    ) -> Result<(), ProjectStartupError> {
        let unverified = || ProjectStartupError::Unverified;
        if self.registration_for_recovery_claim(address)? != registration {
            return Err(unverified());
        }
        let claims = self.claims.upgrade().ok_or_else(unverified)?;
        let compatible = |claims: &HashMap<PathBuf, ProjectClaim>, lease: Option<&ProjectLease>| {
            claims.iter().all(|(root, entry)| {
                let same_generation = lease.is_some_and(|lease| {
                    entry.lease.matches_generation(&lease.observe_generation())
                });
                let conflicts = root == &registration.root
                    || entry
                        .startup_registration
                        .as_ref()
                        .is_some_and(|bound| bound.conflicts_with(&registration))
                    || entry.ephemeral.as_ref().is_some_and(|ephemeral| {
                        ephemeral.contains_physical(&registration.physical)
                    })
                    || same_generation;
                !conflicts
                    || (root == &registration.root
                        && entry.startup_registration.as_ref() == Some(&registration)
                        && (lease.is_none() || same_generation))
            })
        };
        {
            let claims = claims.lock().unwrap();
            if !compatible(&claims, None) {
                return Err(unverified());
            }
        }

        let owner = self.owner.clone();
        let root = registration.root.clone();
        let lease = tokio::task::spawn_blocking(move || owner.claim_project(&root))
            .await
            .map_err(crate::local::LocalError::from)??;

        let mut claims = claims.lock().unwrap();
        if self.registration_for_recovery_claim(address)? != registration
            || self.owner.physical_project_keys(
                &self.host,
                &lease,
                &registration.root,
                &registration.root,
            )?[2]
                != registration.physical
            || !compatible(&claims, Some(&lease))
        {
            return Err(unverified());
        }
        // An exact retry observes the existing generation. Its witness and
        // retained lease are never replaced by another registered target.
        claims
            .entry(registration.root.clone())
            .or_insert(ProjectClaim {
                lease,
                startup_registration: Some(registration),
                ephemeral: None,
            });
        Ok(())
    }

    pub(super) fn allows_project_open(&self, root: &Path, lease: &ProjectLease) -> bool {
        if !(root.canonicalize().is_ok_and(|canonical| canonical == root)
            && self.host.projects().is_ok_and(|registry| {
                registry.spaces.iter().any(|entry| {
                    Path::new(&entry.path)
                        .canonicalize()
                        .is_ok_and(|path| path == root)
                })
            })
            && self
                .owner
                .physical_project_keys(&self.host, lease, root, root)
                .is_ok())
        {
            return false;
        }

        // Ordinary open consumes this exact retained startup lease only
        // after a clean cut. There is no unbound preclean ordinary path.
        let Ok(registrations) = self.observe_registrations() else {
            return false;
        };
        let Some(registration) = registrations
            .available
            .iter()
            .find(|entry| entry.root == root)
        else {
            return false;
        };
        self.recovery_claim(registration)
            .is_some_and(|current| current.matches_generation(&lease.observe_generation()))
            && self.allows_project(&self.host.local_project_address(registration.id.clone()))
    }

    fn recovery_claim(&self, registration: &Registration) -> Option<ProjectLease> {
        self.claims
            .upgrade()?
            .lock()
            .unwrap()
            .get(&registration.root)
            .filter(|entry| entry.startup_registration.as_ref() == Some(registration))
            .map(|entry| entry.lease.clone())
    }

    pub(super) fn hold_store(
        self: &Arc<Self>,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<Box<dyn StartupRoutineStoreHold>, RoutineStoreError> {
        self.hold_registered_store(key, space_dir, false)
    }

    pub(super) fn hold_registered_store(
        self: &Arc<Self>,
        key: &IndexKey,
        space_dir: &Path,
        clean: bool,
    ) -> Result<Box<dyn StartupRoutineStoreHold>, RoutineStoreError> {
        let denied = unavailable_startup_source;
        let registrations = self.observe_registrations().map_err(|_| denied())?;
        let registration = registrations
            .available
            .iter()
            .find(|entry| entry.root == key.project())
            .ok_or_else(denied)?;
        let address = self.host.local_project_address(registration.id.clone());
        let lease = self.recovery_claim(registration).ok_or_else(denied)?;
        let target = self
            .target(&address, &registrations, &lease)
            .map_err(|_| denied())?;
        if !target
            .stores
            .iter()
            .any(|source| &source.key == key && source.dir == space_dir)
        {
            return Err(denied());
        }
        let hold = StartupStoreHold {
            clean,
            gate: Arc::downgrade(self),
            address,
            registrations,
            target,
            lease,
        };
        hold.recheck()?;
        Ok(Box::new(hold))
    }

    /// Publish only a retained project generation. Routine history is
    /// never a credential for ordinary project use.
    fn publish_project(
        &self,
        address: &ProjectAddress,
        registrations: &RegistrationCut,
        lease: &ProjectLease,
        target: &Target,
        claim: crate::local::ProjectLeaseWitness,
    ) -> Result<(), ProjectStartupError> {
        if self.observe_registrations()? != *registrations
            || self.target(address, registrations, lease)? != *target
            || !self
                .recovery_claim(&target.registration)
                .is_some_and(|current| current.matches_generation(&claim))
        {
            return Err(ProjectStartupError::Unverified);
        }
        let mut inventory = self.inventory.lock().unwrap();
        if inventory
            .clean
            .get(address)
            .is_some_and(|old| old.target == *target && lease.matches_generation(&old.claim))
        {
            return Ok(());
        }
        inventory.clean.insert(
            address.clone(),
            Arc::new(CleanProject {
                target: target.clone(),
                claim,
            }),
        );
        Ok(())
    }

    fn is_current(
        &self,
        address: &ProjectAddress,
        registrations: &RegistrationCut,
        clean: &CleanProject,
    ) -> bool {
        let Some(lease) = self.recovery_claim(&clean.target.registration) else {
            return false;
        };
        lease.matches_generation(&clean.claim)
            && self
                .target(address, registrations, &lease)
                .is_ok_and(|target| target == clean.target)
    }

    fn retains_clean_claim(&self, clean: &CleanProject) -> bool {
        self.recovery_claim(&clean.target.registration)
            .is_some_and(|lease| lease.matches_generation(&clean.claim))
    }

    fn allows_locked(&self, inventory: &Inventory, address: &ProjectAddress) -> bool {
        let Ok(current) = self.observe_registrations() else {
            return false;
        };
        inventory.publication != Publication::Closed
            && current.readable(inventory)
            && self.allows_in_cut(inventory, &current, address)
    }

    fn allows_in_cut(
        &self,
        inventory: &Inventory,
        registrations: &RegistrationCut,
        address: &ProjectAddress,
    ) -> bool {
        let Some(clean) = inventory.clean.get(address) else {
            return false;
        };
        registrations.available.contains(&clean.target.registration)
            && inventory.registrations.as_ref().is_some_and(|published| {
                published.available.contains(&clean.target.registration)
                    && published.trees.get(&address.project_id)
                        == registrations.trees.get(&address.project_id)
            })
            && registrations.separated(self, &clean.target.registration, inventory)
            && self.is_current(address, registrations, clean)
    }

    pub(crate) fn allows_project(&self, address: &ProjectAddress) -> bool {
        let inventory = self.inventory.lock().unwrap();
        !Self::changing_project(&inventory, address) && self.allows_locked(&inventory, address)
    }

    pub(crate) fn allows_work(
        &self,
        work: &Work,
        project: Option<&ProjectAddress>,
        membership: Option<&OperationMembership>,
    ) -> bool {
        let Some(project) = project else {
            let Work::Operation {
                operation,
                address: RequestAddress::Host,
            } = work
            else {
                return false;
            };
            let admitted = match membership {
                // Reuse the exact group bound by this Interface connection.
                Some(OperationMembership::Interface(select)) => matches!(
                    select(operation),
                    Some((
                        Scope::Host | Scope::HostOrProject,
                        Kind::Create | Kind::Change
                    ))
                ),
                Some(OperationMembership::Agent(_)) => false,
                // The Agent ToolHost admits project creation itself after
                // checking the caller and target. No other unscoped label
                // (including project-scoped create_space) conveys authority.
                None => operation == crate::project_provisioning::Operation::CreateProject.name(),
            };
            if !admitted {
                return false;
            }
            let inventory = self.inventory.lock().unwrap();
            if inventory.changing.is_some() {
                return false;
            }
            if operation == svode_protocol::routing::names::LOCAL_RECHECK_OPERATION {
                return self.checked_registry().is_ok();
            }
            if matches!(
                operation.as_str(),
                svode_protocol::routing::names::LOCAL_SELECT_OPERATION
                    | svode_protocol::routing::names::LOCAL_CONFIG_REPAIR_RESOLVE
            ) {
                // This lease protects only dispatch. The exact address
                // and retained generation are mandatory at selection.
                return self.full_observation_locked(&inventory)
                    || (operation == svode_protocol::routing::names::LOCAL_SELECT_OPERATION
                        && inventory
                            .clean
                            .keys()
                            .any(|address| self.allows_locked(&inventory, address)));
            }
            return self.topology_current_locked(&inventory);
        };
        if let Work::Operation { address, .. } = work {
            if !matches!(address,
                RequestAddress::Project { project: addressed } |
                RequestAddress::Space { project: addressed, .. } if addressed == project)
            {
                return false;
            }
        }
        let inventory = self.inventory.lock().unwrap();
        if matches!(work, Work::Operation { operation, .. } if operation == "create_space")
            && !self.topology_current_locked(&inventory)
        {
            return false;
        }
        if Self::changing_project(&inventory, project) || !self.allows_locked(&inventory, project) {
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
        let Some(entry) = registrations
            .available
            .iter()
            .find(|entry| entry.root == root)
        else {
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
        inventory.publication != Publication::Closed
            && inventory.changing.is_none()
            && self
                .registrations()
                .is_ok_and(|current| &current == registrations)
            && registrations.available.iter().all(|entry| {
                let address = self.host.local_project_address(entry.id.clone());
                inventory
                    .clean
                    .get(&address)
                    .is_some_and(|clean| self.is_current(&address, registrations, clean))
            })
    }

    fn unknown(&self) {
        let mut inventory = self.inventory.lock().unwrap();
        inventory.publication = Publication::Closed;
    }
}
impl ProjectRuntime {
    /// One catalogue and claim owner shared by project access and work admission.
    pub fn prepared_startup_recovery(
        host: Arc<RuntimeHost>,
        owner: LocalOwner,
        guarantees: Guarantees,
    ) -> Result<(Self, Lifecycle), ProjectStartupError> {
        if owner.identity().placement != Placement::Standalone
            || owner.identity().instance_id != host.identity().instance_id
        {
            return Err(ProjectStartupError::Unverified);
        }
        let claims = Arc::default();
        let gate = Arc::new(StartupGate::new(host.clone(), owner, &claims));
        let lifecycle =
            Lifecycle::with_startup_gate(host.identity().instance_id, guarantees, gate.clone());
        let projects = Self::with_routine_policy(true, claims, Some(gate));
        Ok((projects, lifecycle))
    }

    /// Explicit Windows fixture bootstrap only: the exact registered
    /// Verify every imported source under the same retained project claims.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) async fn prepare_controlled_legacy_sources(
        &self,
        lifecycle: &Lifecycle,
        startup: &crate::local::LocalStartup,
        recheck_installation: &(dyn Fn() -> Result<(), ProjectStartupError> + Sync),
    ) -> Result<(), ProjectStartupError> {
        let source_error = |path: &Path, reason: &str| {
            ProjectStartupError::Store(RoutineStoreError::General(format!(
                "Cannot prepare v0.0.11 source {}: {reason}",
                path.display()
            )))
        };
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or(ProjectStartupError::Unverified)?;
        let _scan = gate.scan.lock().await;
        recheck_installation()?;
        let registrations = gate.registrations()?;
        let mut targets = Vec::new();
        let mut physical = HashSet::new();
        for registration in &registrations.available {
            recheck_installation()?;
            let address = gate.host.local_project_address(registration.id.clone());
            gate.retain_registered_claim_locked(&address, registration.clone())
                .await
                .map_err(|error| source_error(&registration.root, &error.to_string()))?;
            let lease = gate
                .recovery_claim(registration)
                .ok_or_else(|| source_error(&registration.root, "missing project claim"))?;
            let target = gate
                .target(&address, &registrations, &lease)
                .map_err(|error| source_error(&registration.root, &error.to_string()))?;
            if let Some(space) = target
                .spaces
                .iter()
                .find(|space| space.readiness == SpaceReadiness::Broken)
            {
                return Err(source_error(
                    &registration.root.join(&space.path),
                    "broken Space",
                ));
            }
            for source in &target.stores {
                if !physical.insert(LocalOwner::physical_directory_key(&source.dir)?) {
                    return Err(source_error(&source.dir, "duplicate physical Space"));
                }
            }
            targets.push((address, lease, target));
        }
        let recheck = || {
            recheck_installation()?;
            if gate.registrations()? != registrations {
                return Err(ProjectStartupError::Unverified);
            }
            for (address, lease, target) in &targets {
                if !gate
                    .recovery_claim(&target.registration)
                    .is_some_and(|current| current.matches_generation(&lease.observe_generation()))
                    || gate.target(address, &registrations, lease)? != *target
                {
                    return Err(source_error(
                        &target.registration.root,
                        "project claim or sources changed",
                    ));
                }
            }
            Ok(())
        };
        recheck()?;
        // The existing source guard is a borrow of this actual complete
        // registration and its original claims, not independent authority.
        let mut inspected = Vec::new();
        for (_, _, target) in &targets {
            for source in &target.stores {
                let guard = topology::TopologySourceGuard {
                    key: &source.key,
                    dir: &source.dir,
                    check: &recheck,
                };
                inspected.push((
                    source,
                    self.routines()
                        .inspect_controlled_legacy_existing(&guard)
                        .await
                        .map_err(|error| source_error(&source.dir, &error.to_string()))?,
                ));
            }
        }
        recheck()?;
        for (source, identity) in &inspected {
            let guard = topology::TopologySourceGuard {
                key: &source.key,
                dir: &source.dir,
                check: &recheck,
            };
            self.routines()
                .migrate_controlled_legacy_existing(&guard, *identity)
                .await
                .map_err(|error| source_error(&source.dir, &error.to_string()))?;
        }
        recheck()?;
        if let Some((source, _)) = inspected
            .iter()
            .find(|(source, identity)| !identity.matches_existing_store(&source.dir))
        {
            return Err(source_error(&source.dir, "database identity changed"));
        }
        gate.owner.verify_preparation(
            &gate.host,
            startup,
            registrations.available.iter().map(|r| r.physical.clone()),
        )?;
        Ok(())
    }

    /// Prepared native Agent accept observation using this real existing
    /// placement's protected owner and exact Lifecycle. The listener
    /// remains dormant to normal server startup; no second registry,
    /// tool, Work or route is created.
    pub async fn bind_prepared_agent_listener(
        &self,
        lifecycle: &Lifecycle,
    ) -> Result<crate::local::AgentListener, crate::local::LocalError> {
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(|| {
                crate::local::LocalError::UnknownOwner(PathBuf::from("Agent listener"))
            })?;
        crate::local::AgentListener::bind_prepared(gate.host.clone(), &gate.owner, lifecycle).await
    }

    /// Retain only the actual elected owner's physical lease for an exact
    /// current registered ProjectAddress. This route never opens the project,
    /// index, operational stores or watchers, and never admits Work. An
    /// unknown installation inventory remains fenced.
    pub async fn claim_startup_project(
        &self,
        address: &ProjectAddress,
    ) -> Result<(), ProjectStartupError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(ProjectStartupError::Unverified)?;
        let registration = gate.registration_for_recovery_claim(address)?;
        let _project = self.lifecycle_gate(&registration.root).lock_owned().await;
        gate.retain_registered_claim(address, registration).await
    }
}
#[cfg(all(test, unix))]
mod tests {
    use std::future::{Future, poll_fn};
    use std::task::Poll;

    use super::*;
    use crate::lifecycle::{
        BootStart, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
    };

    #[tokio::test]
    async fn actual_prepared_agent_listener_uses_its_lifecycle_and_weak_owner() {
        let fixture = tempfile::Builder::new()
            .prefix("peer-host-")
            .tempdir_in("/tmp")
            .unwrap();
        let host = Arc::new(RuntimeHost::open(&fixture.path().join("config")).unwrap());
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let guarantees = Guarantees {
            mode: RuntimeMode::OnDemand,
            supervisor: Supervisor::Foreground,
            last_logout: LoginSurvival::Unknown,
            boot_start: BootStart::NotStarted,
            condition: HostCondition::ForegroundProcess,
            action: OwnerAction::ConnectExplicitly,
        };
        let other = Lifecycle::new(host.identity().instance_id, guarantees);
        let (runtime, lifecycle) =
            ProjectRuntime::prepared_startup_recovery(host.clone(), owner, guarantees).unwrap();
        assert!(runtime.bind_prepared_agent_listener(&other).await.is_err());
        let mut listener = runtime
            .bind_prepared_agent_listener(&lifecycle)
            .await
            .unwrap();
        let _client = tokio::net::UnixStream::connect(host.config_dir().join(".rt/as"))
            .await
            .unwrap();
        let accepted = listener.accept().await.unwrap();
        assert!(runtime.accepts_contextual_agent(&accepted, &lifecycle));
        assert!(!runtime.accepts_contextual_agent(&accepted, &other));
        assert!(!ProjectRuntime::default().accepts_contextual_agent(&accepted, &lifecycle));
        assert!(lifecycle.status().work.is_empty());
        drop(runtime);
        drop(lifecycle);
        // The listener and accepted stream retain their original socket lease
        // but neither keeps the elected owner/Lifecycle alive.
        let replacement = LocalOwner::elect_for_test(&host).unwrap();
        let _later_client = tokio::net::UnixStream::connect(host.config_dir().join(".rt/as"))
            .await
            .unwrap();
        let later = listener.accept().await.unwrap();
        let (replacement_runtime, replacement_lifecycle) =
            ProjectRuntime::prepared_startup_recovery(host.clone(), replacement, guarantees)
                .unwrap();
        assert!(!replacement_runtime.accepts_contextual_agent(&later, &replacement_lifecycle));
        assert!(!replacement_runtime.accepts_contextual_agent(&accepted, &replacement_lifecycle));
    }

    #[tokio::test]
    async fn recovery_only_claim_rechecks_registration_after_wait_and_retains_exact_generation() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        std::fs::set_permissions(fixture.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let config = root.join("config");
        svode_core::runtime::device::create_config_dir(&config).unwrap();
        let original = root.join("original");
        let replacement = root.join("replacement");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&replacement).unwrap();
        registry::add(&config, "project", original.to_str().unwrap()).unwrap();
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let address = host.local_project_address("project".into());
        let (runtime, lifecycle) = ProjectRuntime::prepared_startup_recovery(
            host.clone(),
            owner.clone(),
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            },
        )
        .unwrap();

        assert!(
            ProjectRuntime::default()
                .claim_startup_project(&address)
                .await
                .is_err()
        );
        // A registration resolved before waiting on the existing project
        // lifecycle lock may not resolve to another source when that lock
        // becomes available.
        let guard = runtime.lifecycle_gate(&original).lock_owned().await;
        let mut attempt = Box::pin(runtime.claim_startup_project(&address));
        poll_fn(|cx| {
            assert!(attempt.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        registry::mutate(&config, |registry| {
            registry.spaces[0].path = replacement.to_str().unwrap().to_owned();
        })
        .unwrap();
        drop(guard);
        assert!(attempt.await.is_err());
        assert!(runtime.claims.lock().unwrap().is_empty());
        assert!(owner.project_owner(&original).unwrap().is_none());
        assert!(owner.project_owner(&replacement).unwrap().is_none());

        registry::mutate(&config, |registry| {
            registry.spaces[0].path = original.to_str().unwrap().to_owned();
        })
        .unwrap();
        runtime.claim_startup_project(&address).await.unwrap();
        let gate = runtime.startup.as_ref().unwrap();
        let registration = gate.registration_for_recovery_claim(&address).unwrap();
        let first = gate.recovery_claim(&registration).unwrap();
        let generation = first.observe_generation();
        drop(first);
        runtime.claim_startup_project(&address).await.unwrap();
        assert!(
            gate.recovery_claim(&registration)
                .unwrap()
                .matches_generation(&generation)
        );
        assert_eq!(runtime.claims.lock().unwrap().len(), 1);
        assert!(runtime.index.project_roots().await.is_empty());
        assert!(runtime.index_tasks.lock().unwrap().is_empty());
        assert!(runtime.served_roots.lock().unwrap().is_empty());
        assert!(lifecycle.status().work.is_empty());

        // The same canonical spelling is not authority over a replacement
        // directory at that path. Retain the original native claim instead.
        let parked = root.join("parked");
        std::fs::rename(&original, &parked).unwrap();
        std::fs::create_dir(&original).unwrap();
        assert!(runtime.claim_startup_project(&address).await.is_err());
        assert!(!runtime.owns_project(&original));
        assert!(
            runtime.claims.lock().unwrap()[&original]
                .lease
                .matches_generation(&generation)
        );
        assert_eq!(
            owner.project_owner(&parked).unwrap(),
            Some(owner.identity())
        );
        assert!(lifecycle.has_pending_work());
    }
}
