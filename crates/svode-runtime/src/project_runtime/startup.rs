//! Prepared initial recovery protection. No live Work or persistent owner is
//! synthesized from historical markers, stores or a normal terminal outcome.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use svode_core::git::{access::RepositoryAccessState, cli::GitCli};
use svode_core::index::IndexKey;
use svode_core::page::{SpaceReadiness, registered_spaces, space_reference_status};
use svode_core::project::registry;
use svode_core::routines::RoutineStoreError;
use svode_core::routines::boot_witness::{LocalBootObservation, RoutinePhysicalBootBinding};
use svode_core::routines::model::{RoutineActionType, RoutineOwnerDescriptor, RoutineOwnerKind};
use svode_core::routines::operational::RoutineRunChangeResult;
use svode_core::routines::store_state::{
    DatabaseIncarnation, RoutineStoreState, StartupRoutineStoreHold,
};

use crate::channel::RequestAddress;
use crate::identity::{ProjectAddress, RuntimeHost};
use crate::lifecycle::{Guarantees, Lifecycle, Work};
use crate::local::{
    HeldRoutineDiscovery, LocalOwner, Placement, ProjectLease, RoutineDiscoveryCut,
    RoutineDiscoveryError, RoutineDiscoveryMarker,
};
use crate::registry::OperationMembership;
use crate::routine_execution::boot_witness::{
    RoutineBootRecoveryError, observe_local_boot_session, resolve_registered_routine_source,
};
use crate::{Kind, RuntimeError, Scope};

use super::{Claims, ProjectClaim, ProjectRuntime};

mod active_projection;
mod availability;
mod config_repair;
pub use active_projection::{LocalMcpActiveContextUpdate, PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT};
use availability::RegistrationCut;
pub use config_repair::ProtectedConfigRepair;
mod current_dispatch;
pub use current_dispatch::{
    AcceptedCurrentRoutineExecution, CurrentAutomaticDispatchError, CurrentAutomaticRoutineRequest,
    CurrentLocalAutomaticRefusal, CurrentManualAdmissionRefusal, CurrentManualDispatchError,
    CurrentRoutineAction, CurrentRoutineDispatch, CurrentRoutineDispatchRequest,
    CurrentRoutineFence, CurrentRoutinePreflightError, CurrentRoutinePromptRefusal,
    CurrentRoutinePromptResult, CurrentRoutineReady, CurrentRoutineTaskOutcome,
    CurrentSchedulerDispatches, PreparedCurrentAutomaticAcpDispatch,
    PreparedCurrentAutomaticDispatch, PreparedCurrentAutomaticIntent,
    PreparedCurrentAutomaticPropertyDispatch, PreparedCurrentManualDispatch,
    PreparedCurrentManualExecution, PreparedCurrentRoutineExecution,
};
pub(crate) use current_dispatch::{CurrentPropertySelection, CurrentRoutineExecutionCustody};
mod driver;
mod ephemeral;
mod managed_agent;
pub use managed_agent::ManagedAgentOrigin;
mod topology;
pub use driver::{
    StartupRecoveryMarker, StartupRecoveryProject, StartupRecoveryReport, StartupRecoveryState,
};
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
    binding: RoutinePhysicalBootBinding,
}

#[derive(Clone, PartialEq, Eq)]
struct SpaceRegistration {
    id: String,
    path: String,
    repo: Option<String>,
    readiness: SpaceReadiness,
}

fn observe_space_registrations(
    root: &Path,
) -> Result<Vec<SpaceRegistration>, RoutineDiscoveryError> {
    let unverified = || RoutineDiscoveryError::Unverified;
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

impl Target {
    fn affected_by(&self, marker: &RoutineDiscoveryMarker) -> bool {
        StartupGate::matches_prior(marker, &self.registration)
            || self.stores.iter().any(|source| {
                let binding = marker.physical_binding();
                binding.matches_project_key(&source.physical)
                    || binding.matches_space_key(&source.physical)
            })
    }
}

/// A non-index store hold retains the exact registered recovery-only
/// generation and complete target; it cannot keep a replaced gate alive.
struct StartupStoreHold {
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
        if gate
            .inventory
            .lock()
            .unwrap()
            .clean
            .contains_key(&self.address)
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
    databases: Vec<DatabaseIncarnation>,
}

#[derive(Default, PartialEq, Eq)]
enum Publication {
    #[default]
    Closed,
    SingleSource,
    CompleteDriver,
}

#[derive(Default)]
struct Inventory {
    // Retain the last topology even while closed. A retry may reobserve
    // availability, but can never publish external changes to the registry.
    registrations: Option<RegistrationCut>,
    publication: Publication,
    anchor: Option<Arc<RoutineDiscoveryCut>>,
    prior: Vec<RoutineDiscoveryMarker>,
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
    ) -> Result<Target, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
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
    ) -> Result<Registration, RoutineDiscoveryError> {
        if address.machine_id != self.host.identity().machine.id {
            return Err(RoutineDiscoveryError::Unverified);
        }
        self.observe_registrations()?
            .available
            .into_iter()
            .find(|entry| entry.id == address.project_id)
            .ok_or(RoutineDiscoveryError::Unverified)
    }

    // Called with the existing per-project lifecycle gate held. Check the
    // exact registration again after waiting for that gate and for native
    // ownership. No project service or routine store participates in this
    // acquisition.
    async fn retain_registered_claim(
        &self,
        address: &ProjectAddress,
        registration: Registration,
    ) -> Result<(), RoutineDiscoveryError> {
        let _scan = self.scan.lock().await;
        self.retain_registered_claim_locked(address, registration)
            .await
    }

    async fn retain_registered_claim_locked(
        &self,
        address: &ProjectAddress,
        registration: Registration,
    ) -> Result<(), RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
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
            gate: Arc::downgrade(self),
            address,
            registrations,
            target,
            lease,
        };
        hold.recheck()?;
        Ok(Box::new(hold))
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

    fn retains_clean_claim(&self, clean: &CleanProject) -> bool {
        self.recovery_claim(&clean.target.registration)
            .is_some_and(|lease| lease.matches_generation(&clean.claim))
    }

    fn matches_prior(marker: &RoutineDiscoveryMarker, registration: &Registration) -> bool {
        marker.project_id() == registration.id
            || marker
                .physical_binding()
                .matches_project_key(&registration.physical)
            || marker
                .physical_binding()
                .matches_space_key(&registration.physical)
    }

    fn is_prior(
        &self,
        marker: &RoutineDiscoveryMarker,
        registrations: &RegistrationCut,
        inventory: &Inventory,
    ) -> bool {
        let address = self
            .host
            .local_project_address(marker.project_id().to_owned());
        marker.runtime().instance_id != self.host.identity().instance_id
            || !inventory.clean.get(&address).is_some_and(|clean| {
                if registrations.detached(&clean.target.registration) {
                    // A marker already owned by this runtime stays bound
                    // to the retained claim and store while detached. The
                    // partial cut admits no work for that source.
                    return self.retains_clean_claim(clean)
                        && clean.target.stores.iter().zip(&clean.databases).any(
                            |(source, database)| {
                                &source.binding == marker.physical_binding()
                                    && *database == marker.database_incarnation()
                            },
                        );
                }
                marker
                    .physical_binding()
                    .matches_project_key(&clean.target.registration.physical)
                    && self.is_current(&address, registrations, clean)
            })
    }

    fn current_continuity(&self, inventory: &Inventory, registrations: &RegistrationCut) -> bool {
        self.current_continuity_at(inventory, registrations, None)
    }

    fn current_continuity_at(
        &self,
        inventory: &Inventory,
        registrations: &RegistrationCut,
        held: Option<&HeldRoutineDiscovery<'_>>,
    ) -> bool {
        let Some(anchor) = &inventory.anchor else {
            return false;
        };
        let unchanged_prior = |markers: &[RoutineDiscoveryMarker]| {
            markers
                .iter()
                .filter(|marker| self.is_prior(marker, registrations, inventory))
                .eq(inventory.prior.iter())
        };
        if let Some(cut) = held {
            return cut.matches_anchor(&self.owner, anchor) && unchanged_prior(cut.markers());
        }
        // The transaction may belong to an in-flight current marked Work.
        // Refuse this new admission/retirement rather than wait under the
        // Lifecycle lock or convert a busy/unknown anchor into an empty set.
        self.owner
            .try_reobserve_routine_discovery_cut(&self.host, anchor)
            .is_ok_and(|markers| unchanged_prior(&markers))
    }

    fn allows_locked(&self, inventory: &Inventory, address: &ProjectAddress) -> bool {
        self.allows_locked_at(inventory, address, None)
    }

    fn allows_locked_at(
        &self,
        inventory: &Inventory,
        address: &ProjectAddress,
        held: Option<&HeldRoutineDiscovery<'_>>,
    ) -> bool {
        let Some(registrations) = &inventory.registrations else {
            return false;
        };
        inventory.publication != Publication::Closed
            && self
                .observe_registrations()
                .is_ok_and(|current| &current == registrations)
            && self.current_continuity_at(inventory, registrations, held)
            && self.allows_in_cut(inventory, registrations, address)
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
        registrations.separated(self, &clean.target.registration, inventory)
            && !inventory
                .prior
                .iter()
                .any(|marker| clean.target.affected_by(marker))
            && self.is_current(address, registrations, clean)
    }

    pub(crate) fn allows_project(&self, address: &ProjectAddress) -> bool {
        let inventory = self.inventory.lock().unwrap();
        !Self::changing_project(&inventory, address) && self.allows_locked(&inventory, address)
    }

    pub(crate) fn allows_project_at_discovery_cut(
        &self,
        address: &ProjectAddress,
        held: &HeldRoutineDiscovery<'_>,
    ) -> bool {
        let inventory = self.inventory.lock().unwrap();
        !Self::changing_project(&inventory, address)
            && self.allows_locked_at(&inventory, address, Some(held))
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
            if operation == crate::project_open::LOCAL_RECHECK_OPERATION {
                return self.checked_registry().is_ok();
            }
            if matches!(
                operation.as_str(),
                crate::project_open::LOCAL_SELECT_OPERATION
                    | crate::project_open::LOCAL_CONFIG_REPAIR_RESOLVE
            ) {
                // This lease protects only dispatch. The exact address
                // and retained generation are mandatory at selection.
                return self.full_observation_locked(&inventory)
                    || (operation == crate::project_open::LOCAL_SELECT_OPERATION
                        && inventory
                            .registrations
                            .as_ref()
                            .is_some_and(RegistrationCut::partial)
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
            && inventory.prior.is_empty()
            && self
                .registrations()
                .is_ok_and(|current| &current == registrations)
            && self.current_continuity(&inventory, registrations)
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
        if self
            .inventory
            .lock()
            .unwrap()
            .registrations
            .as_ref()
            .is_some_and(|cut| cut.partial() || !cut.verified())
        {
            return Err(RoutineDiscoveryError::Unverified);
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
        {
            let inventory = self.inventory.lock().unwrap();
            if inventory.clean.contains_key(address)
                || inventory
                    .registrations
                    .as_ref()
                    .is_some_and(|cut| cut.partial() || !cut.verified())
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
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
            .available
            .iter()
            .find(|entry| entry.id == address.project_id)
            .ok_or_else(unverified)?;
        let lease = self.recovery_claim(registration).ok_or_else(unverified)?;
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
                    .recovery_claim(registration)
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
            self.recover_prior_marker(
                runtime,
                &lease,
                &marker,
                &anchor,
                observe_boot,
                remote,
                current_startup,
                None,
            )
            .await?;
        }
        // Recovery/clearance alone is not a clean startup credential.
        // Re-read every applicable current verified store and the complete
        // anchored inventory under this same startup owner and lease.
        if !current_startup() {
            return Err(unverified());
        }
        self.observe_initial(address, runtime.routines()).await
    }

    /// Both the single-action path and complete prepared driver invoke the
    /// exact same native marker owner and operational writer.
    async fn recover_prior_marker(
        &self,
        runtime: &ProjectRuntime,
        lease: &ProjectLease,
        marker: &RoutineDiscoveryMarker,
        anchor: &RoutineDiscoveryCut,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
        remote: Option<(&RepositoryAccessState, &GitCli)>,
        current_startup: impl Fn() -> bool + Sync,
        on_inventory_unknown: Option<&(dyn Fn() + Sync)>,
    ) -> Result<RoutineRunChangeResult, RoutineDiscoveryError> {
        match marker.action() {
            RoutineActionType::RunAgent => {
                self.owner
                    .recover_prior_marked_acp_after_boot(
                        &self.host,
                        lease,
                        runtime,
                        marker,
                        anchor,
                        observe_boot,
                        remote,
                        current_startup,
                        on_inventory_unknown,
                    )
                    .await
            }
            RoutineActionType::UpdateProperties => {
                self.owner
                    .recover_prior_marked_property_after_boot(
                        &self.host,
                        lease,
                        runtime,
                        marker,
                        anchor,
                        observe_boot,
                        remote,
                        current_startup,
                        on_inventory_unknown,
                    )
                    .await
            }
        }
    }

    async fn observe_initial(
        &self,
        address: &ProjectAddress,
        routines: &RoutineStoreState,
    ) -> Result<bool, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let registrations = self.registrations()?;
        let registration = registrations
            .available
            .iter()
            .find(|entry| entry.id == address.project_id)
            .cloned()
            .ok_or_else(unverified)?;
        let lease = self.recovery_claim(&registration).ok_or_else(unverified)?;
        let target = self.target(address, &registrations, &lease)?;
        let claim = lease.observe_generation();
        self.observe_exact_source(
            address,
            routines,
            &registrations,
            &lease,
            &target,
            claim,
            None,
            true,
            None,
        )
        .await
    }

    async fn observe_exact_source(
        &self,
        address: &ProjectAddress,
        routines: &RoutineStoreState,
        registrations: &RegistrationCut,
        lease: &ProjectLease,
        target: &Target,
        claim: crate::local::ProjectLeaseWitness,
        complete_cut: Option<(&RoutineDiscoveryCut, &(dyn Fn() + Sync))>,
        permit_clean: bool,
        repaired_source: Option<&(dyn Fn() -> bool + Sync)>,
    ) -> Result<bool, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let registration = &target.registration;
        let inventory_error = |error| {
            if let Some((_, notify)) = complete_cut {
                notify();
            }
            error
        };
        let before = Arc::new(
            self.owner
                .begin_routine_discovery_cut(&self.host)
                .map_err(inventory_error)?,
        );
        if let Some((cut, _)) = complete_cut {
            cut.same_incarnation(&before).map_err(inventory_error)?;
        }
        // Hold every current verified store under the existing per-key lock
        // through the complete source/marker recheck and gate publication.
        let mut stores = Vec::with_capacity(target.stores.len());
        let mut blocked = false;
        for source in &target.stores {
            let store = routines
                .hold_startup_discovery_store(&source.key, &source.dir)
                .await?;
            blocked |= store.has_recovery_blockers().await?;
            stores.push(store);
        }
        // Marker write and startup publication use the same actual namespace
        // transaction. No row is settled, no marker is removed.
        let mut entered = false;
        let result = self
            .owner
            .finish_routine_discovery_cut(&self.host, &before, |after| {
                entered = true;
                if self.observe_registrations().map_err(inventory_error)? != *registrations {
                    return Err(inventory_error(unverified()));
                }
                if self.target(address, registrations, lease)? != *target
                    || !self
                        .recovery_claim(registration)
                        .is_some_and(|current| current.matches_generation(&claim))
                {
                    return Err(unverified());
                }
                for store in &stores {
                    store.recheck_incarnation()?;
                }
                if complete_cut.is_some() {
                    self.verify_complete_sources(registrations)
                        .map_err(inventory_error)?;
                }
                let mut inventory = self.inventory.lock().unwrap();
                if let Some(anchor) = &inventory.anchor {
                    anchor.same_incarnation(&before).map_err(inventory_error)?;
                }
                let prior: Vec<_> = after
                    .into_iter()
                    .filter(|marker| self.is_prior(marker, registrations, &inventory))
                    .collect();
                if complete_cut.is_some() && prior != inventory.prior {
                    return Err(inventory_error(unverified()));
                }
                let clean = permit_clean
                    && !blocked
                    && !prior.iter().any(|marker| target.affected_by(marker));
                if repaired_source.is_some_and(|current| !clean || !current()) {
                    return Ok(false);
                }
                inventory.prior = prior;
                if repaired_source.is_some() {
                    // Preserve the published incarnation handle held by
                    // independently admitted projects and short sessions.
                    inventory.registrations = Some(registrations.clone());
                } else {
                    inventory.anchor = Some(before.clone());
                }
                // The complete driver withholds ordinary admission until
                // the final global readback, not a partial successful source.
                if complete_cut.is_none() {
                    inventory.registrations = Some(registrations.clone());
                    inventory.publication = Publication::SingleSource;
                }
                if clean {
                    inventory.clean.insert(
                        address.clone(),
                        Arc::new(CleanProject {
                            target: target.clone(),
                            claim,
                            databases: stores.iter().map(|store| store.incarnation()).collect(),
                        }),
                    );
                }
                Ok(clean)
            });
        if !entered {
            return result.map_err(inventory_error);
        }
        result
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
        let claims = Arc::default();
        let gate = Arc::new(StartupGate::new(host.clone(), owner, &claims));
        let lifecycle =
            Lifecycle::with_startup_gate(host.identity().instance_id, guarantees, gate.clone());
        let projects = Self::with_routine_policy(true, claims, Some(gate));
        Ok((projects, lifecycle))
    }

    /// Explicit Windows fixture bootstrap only: the exact registered
    /// sources and existing protected stores must be present before the
    /// same native startup owner may initialize a previously absent anchor.
    #[cfg(all(windows, any(test, feature = "test-support")))]
    pub async fn initialize_fresh_routine_discovery_for_test(
        &self,
        lifecycle: &Lifecycle,
        startup: &crate::local::LocalStartup,
    ) -> Result<(), RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(unverified)?;
        let _scan = gate.scan.lock().await;
        let registrations = gate.registrations()?;
        let mut targets = Vec::new();
        let mut physical = HashSet::new();
        for registration in &registrations.available {
            let address = gate.host.local_project_address(registration.id.clone());
            gate.retain_registered_claim_locked(&address, registration.clone())
                .await?;
            let lease = gate.recovery_claim(registration).ok_or_else(unverified)?;
            let target = gate.target(&address, &registrations, &lease)?;
            if target
                .spaces
                .iter()
                .any(|space| space.readiness == SpaceReadiness::Broken)
            {
                return Err(unverified());
            }
            for source in &target.stores {
                if !physical.insert(LocalOwner::physical_directory_key(&source.dir)?) {
                    return Err(unverified());
                }
            }
            targets.push((address, lease, target));
        }
        let mut stores = Vec::new();
        for (_, _, target) in &targets {
            for source in &target.stores {
                stores.push(
                    self.routines
                        .hold_startup_discovery_store(&source.key, &source.dir)
                        .await?,
                );
            }
        }
        let recheck_sources = || -> Result<(), RoutineDiscoveryError> {
            if gate.registrations()? != registrations {
                return Err(unverified());
            }
            for (address, lease, target) in &targets {
                if gate.target(address, &registrations, lease)? != *target
                    || !gate
                        .recovery_claim(&target.registration)
                        .is_some_and(|current| {
                            current.matches_generation(&lease.observe_generation())
                        })
                {
                    return Err(unverified());
                }
            }
            for store in &stores {
                store.recheck_incarnation()?;
            }
            Ok(())
        };
        recheck_sources()?;
        for store in &stores {
            if store.has_recovery_blockers().await? {
                return Err(unverified());
            }
        }
        let projects = targets
            .iter()
            .map(|(_, lease, target)| (target.registration.root.as_path(), lease))
            .collect::<Vec<_>>();
        gate.owner.initialize_fresh_owned_discovery_for_test(
            &gate.host,
            startup,
            &projects,
            recheck_sources,
        )?;
        Ok(())
    }

    /// Before the first controlled anchor only: retain the same recovery
    /// claims and exact registered Project/Space inventory used by the
    /// protected startup driver. Inspect all predecessor stores before
    /// changing any schema; never infer an absent old file is fresh.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) async fn prepare_controlled_legacy_sources(
        &self,
        lifecycle: &Lifecycle,
        startup: &crate::local::LocalStartup,
        recheck_installation: &(dyn Fn() -> Result<(), RoutineDiscoveryError> + Sync),
    ) -> Result<(), RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let _scan = gate.scan.lock().await;
        recheck_installation()?;
        let registrations = gate.registrations()?;
        let mut targets = Vec::new();
        let mut physical = HashSet::new();
        for registration in &registrations.available {
            recheck_installation()?;
            let address = gate.host.local_project_address(registration.id.clone());
            gate.retain_registered_claim_locked(&address, registration.clone())
                .await?;
            let lease = gate
                .recovery_claim(registration)
                .ok_or(RoutineDiscoveryError::Unverified)?;
            let target = gate.target(&address, &registrations, &lease)?;
            if target
                .spaces
                .iter()
                .any(|space| space.readiness == SpaceReadiness::Broken)
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            for source in &target.stores {
                if !physical.insert(LocalOwner::physical_directory_key(&source.dir)?) {
                    return Err(RoutineDiscoveryError::Unverified);
                }
            }
            targets.push((address, lease, target));
        }
        let recheck = || {
            recheck_installation()?;
            if gate.registrations()? != registrations {
                return Err(RoutineDiscoveryError::Unverified);
            }
            for (address, lease, target) in &targets {
                if !gate
                    .recovery_claim(&target.registration)
                    .is_some_and(|current| current.matches_generation(&lease.observe_generation()))
                    || gate.target(address, &registrations, lease)? != *target
                {
                    return Err(RoutineDiscoveryError::Unverified);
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
                        .await?,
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
                .await?;
        }
        recheck()?;
        if inspected
            .iter()
            .any(|(source, identity)| !identity.matches_existing_recovery_store(&source.dir))
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        gate.owner.initialize_first_owned_discovery(
            &gate.host,
            startup,
            registrations
                .available
                .iter()
                .map(|registration| registration.physical.clone()),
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

    /// Classify only positively proved automatic Agent origin against this
    /// exact startup composition and its frozen native candidate union.
    /// Absence of positive managed proof is a refusal, not external origin.
    /// A successful observation is weak evidence, not authority or dispatch.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub async fn classify_automatic_agent_origin<'a>(
        &self,
        accepted: &'a crate::local::AcceptedAgent,
        lifecycle: &Lifecycle,
        agents: &svode_agents::AgentRuntime,
        terminals: &crate::terminal::TerminalManager,
    ) -> Result<crate::local::AcceptedNativeCandidate<'a>, RuntimeError> {
        let unverified = || {
            RuntimeError::operation(
                "AGENT_CALLER_ORIGIN_UNVERIFIED",
                serde_json::json!({
                    "message": "The origin of this automatic Agent call could not be verified."
                }),
            )
        };
        let gate = self
            .startup
            .as_ref()
            .filter(|gate| lifecycle.has_startup_gate(gate))
            .ok_or_else(unverified)?;
        accepted
            .unique_current_native_candidate(
                &gate.host,
                lifecycle,
                &gate.owner,
                self,
                agents,
                terminals,
            )
            .await
            .ok_or_else(unverified)
    }

    /// Retain only the actual elected owner's physical lease for an exact
    /// current registered ProjectAddress. This route never opens the project,
    /// index, operational stores or watchers, and never admits Work. An
    /// unknown installation inventory remains fenced.
    pub async fn claim_startup_project(
        &self,
        address: &ProjectAddress,
    ) -> Result<(), RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let registration = gate.registration_for_recovery_claim(address)?;
        let _project = self.lifecycle_gate(&registration.root).lock_owned().await;
        gate.retain_registered_claim(address, registration).await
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

    /// Initial observation uses only the existing registered recovery-only
    /// physical claim and verified existing stores, without ordinary open.
    /// Single-source observation cannot promote a partial inventory,
    /// and a retry never creates a replacement store.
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
        let agents = svode_agents::AgentRuntime::default();
        let terminals = crate::terminal::TerminalManager::new(agents.writers());
        assert!(accepted.ordinary_publications().unwrap().is_empty());
        assert!(accepted.routine_publications().unwrap().is_empty());
        assert!(accepted.terminal_publications().unwrap().is_empty());
        let assert_unverified = |result| {
            let Err(error) = result else {
                panic!("unproved automatic origin must be refused");
            };
            assert_eq!(
                serde_json::to_value(error).unwrap(),
                serde_json::json!({
                    "class": "operation",
                    "code": "AGENT_CALLER_ORIGIN_UNVERIFIED",
                    "evidence": {
                        "message": "The origin of this automatic Agent call could not be verified."
                    }
                })
            );
        };
        assert_unverified(
            runtime
                .classify_automatic_agent_origin(&accepted, &lifecycle, &agents, &terminals)
                .await,
        );
        assert_unverified(
            runtime
                .classify_automatic_agent_origin(&accepted, &other, &agents, &terminals)
                .await,
        );
        assert_unverified(
            ProjectRuntime::default()
                .classify_automatic_agent_origin(&accepted, &lifecycle, &agents, &terminals)
                .await,
        );
        assert!(lifecycle.status().work.is_empty());
        drop(runtime);
        drop(lifecycle);
        // The dormant listener and accepted stream retain their original
        // socket lease but neither keeps the elected owner/Lifecycle there.
        let replacement = LocalOwner::elect_for_test(&host).unwrap();
        let _later_client = tokio::net::UnixStream::connect(host.config_dir().join(".rt/as"))
            .await
            .unwrap();
        let later = listener.accept().await.unwrap();
        assert!(later.ordinary_publications().is_none());
        assert!(later.routine_publications().is_none());
        assert!(later.terminal_publications().is_none());
        assert!(accepted.ordinary_publications().unwrap().is_empty());
        assert!(accepted.routine_publications().unwrap().is_empty());
        assert!(accepted.terminal_publications().unwrap().is_empty());
        let (replacement_runtime, replacement_lifecycle) =
            ProjectRuntime::prepared_startup_recovery(host.clone(), replacement, guarantees)
                .unwrap();
        assert_unverified(
            replacement_runtime
                .classify_automatic_agent_origin(
                    &later,
                    &replacement_lifecycle,
                    &agents,
                    &terminals,
                )
                .await,
        );
        assert_unverified(
            replacement_runtime
                .classify_automatic_agent_origin(
                    &accepted,
                    &replacement_lifecycle,
                    &agents,
                    &terminals,
                )
                .await,
        );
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
