//! Claim-only admission of a frozen local MCP target under the actual startup
//! owner. No registration, operational source, request session or Work is
//! created here; ordinary startup admission remains unchanged.

use super::*;
use crate::mcp::context::ActiveProjectContext;
use crate::project_sessions::{
    AdmittedLocalMcpRequest, PreparedLocalMcpRequest, ProtectedSessionError,
};
use svode_core::index::state::IndexRuntimeState;
use svode_core::runtime::session::SharedProjectSessionServices;
use svode_core::{page::resolve_space_target, system_path};

#[derive(Clone, PartialEq, Eq)]
struct ReadySource {
    id: Option<String>,
    path: PathBuf,
    physical: String,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SourceTree {
    registrations: Vec<SpaceRegistration>,
    sources: Vec<ReadySource>,
}

impl SourceTree {
    pub(super) fn observe(root: &Path) -> Result<Self, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let registrations = observe_space_registrations(root)?;
        let mut sources = Vec::new();
        let mut keys = HashSet::new();
        let ids = std::iter::once(None).chain(
            registrations
                .iter()
                .filter(|space| space.readiness == SpaceReadiness::Ready)
                .map(|space| Some(space.id.as_str())),
        );
        for id in ids {
            let target = resolve_space_target(root, id).map_err(|_| unverified())?;
            let physical = LocalOwner::physical_directory_key(&target.space_path)?;
            if target.project_path != root || !keys.insert(physical.clone()) {
                return Err(unverified());
            }
            sources.push(ReadySource {
                id: target.space_id,
                path: target.space_path,
                physical,
            });
        }
        Ok(Self {
            registrations,
            sources,
        })
    }

    fn root(&self) -> &ReadySource {
        &self.sources[0]
    }

    pub(super) fn contains(&self, key: &str) -> bool {
        self.sources.iter().any(|source| source.physical == key)
    }

    pub(super) fn has_root(&self, key: &str) -> bool {
        self.root().physical == key
    }

    pub(super) fn overlaps(&self, other: &Self) -> bool {
        other
            .sources
            .iter()
            .any(|source| self.contains(&source.physical))
    }

    pub(super) fn matches_marker(&self, marker: &RoutineDiscoveryMarker) -> bool {
        let binding = marker.physical_binding();
        self.sources.iter().any(|source| {
            binding.matches_project_key(&source.physical)
                || binding.matches_space_key(&source.physical)
        })
    }
}

#[derive(PartialEq, Eq)]
struct RegisteredTree {
    registration: Registration,
    tree: SourceTree,
}

struct ClaimSnapshot {
    anchor: Option<Arc<RoutineDiscoveryCut>>,
    registered: Vec<RegisteredTree>,
    candidate: SourceTree,
    owner: Option<usize>,
    clean_owner: Option<Weak<CleanProject>>,
}

impl ClaimSnapshot {
    fn registered_owner(&self) -> Option<&RegisteredTree> {
        self.owner.map(|index| &self.registered[index])
    }

    fn owner_root(&self) -> &ReadySource {
        self.registered_owner()
            .map_or_else(|| self.candidate.root(), |owner| owner.tree.root())
    }

    fn same(&self, other: &Self) -> bool {
        (match (&self.anchor, &other.anchor) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }) && self.registered == other.registered
            && self.candidate == other.candidate
            && self.owner == other.owner
    }

    fn same_cached_source(&self, current: &Self) -> bool {
        self.same(current)
            || (self
                .clean_owner
                .as_ref()
                .zip(current.clean_owner.as_ref())
                .is_some_and(|(previous, current)| previous.ptr_eq(current))
                && self.registered_owner() == current.registered_owner()
                && self.candidate == current.candidate
                && match (&self.anchor, &current.anchor) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a.same_incarnation(b).is_ok(),
                    _ => false,
                })
    }
}

/// The sole native generation is also retained in ProjectRuntime.claims.
/// The map holds a Weak reference to this lifetime; the last prepared
/// observation releases only this exact ephemeral entry, never a registered
/// or replaced claim. No other registry or lock is introduced.
#[derive(Clone)]
pub(in crate::project_runtime) struct EphemeralClaimEntry {
    source: SourceTree,
    hold: Weak<EphemeralClaimHold>,
}

impl EphemeralClaimEntry {
    pub(super) fn overlaps(&self, tree: &SourceTree) -> bool {
        self.source.overlaps(tree)
    }

    pub(super) fn contains_physical(&self, key: &str) -> bool {
        self.source.contains(key)
    }
}

struct EphemeralClaimHold {
    claims: Weak<Claims>,
    root: PathBuf,
    lease: ProjectLease,
}

impl Drop for EphemeralClaimHold {
    fn drop(&mut self) {
        let Some(claims) = self.claims.upgrade() else {
            return;
        };
        let mut claims = claims.lock().unwrap();
        let root = &self.root;
        if claims.get(root).is_some_and(|claim| {
            claim.startup_registration.is_none()
                && claim
                    .ephemeral
                    .as_ref()
                    .is_some_and(|hold| std::ptr::eq(hold.hold.as_ptr(), self))
                && claim
                    .lease
                    .matches_generation(&self.lease.observe_generation())
        }) {
            claims.remove(root);
        }
    }
}

/// An opaque prepared, installation-local observation. It is not a saved
/// ProjectAddress, ordinary open, operational store or Work credential.
pub struct PreparedLocalMcpClaim {
    gate: Weak<StartupGate>,
    target: ActiveProjectContext,
    snapshot: ClaimSnapshot,
    lease: ProjectLease,
    ephemeral: Option<Arc<EphemeralClaimHold>>,
}

impl PreparedLocalMcpClaim {
    /// The original addressed target, even when the actual physical lease
    /// belongs to a registered parent of its root.
    pub fn target(&self) -> &ActiveProjectContext {
        &self.target
    }

    /// Native physical claim owner, not a replacement MCP target.
    pub fn owner_project(&self) -> &Path {
        &self.snapshot.owner_root().path
    }

    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral.is_some()
    }

    pub(super) fn lease_generation(&self) -> crate::local::ProjectLeaseWitness {
        self.lease.observe_generation()
    }

    /// An unregistered root has no inventory row or startup store to
    /// publish. Prove that only the exact newly created directory joined
    /// the original source tree before releasing the short physical claim.
    pub(super) fn verify_created_space(
        &self,
        id: &str,
        dir: &Path,
        identity: &same_file::Handle,
    ) -> Result<(), RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let gate = self.gate.upgrade().ok_or_else(unverified)?;
        let mut after = gate.snapshot_local_mcp_candidate(self.target())?;
        gate.verify_local_mcp_lease(&after, &self.lease)?;
        if !self.is_ephemeral()
            || after.registered_owner().is_some()
            || same_file::Handle::from_path(dir)? != *identity
            || !after.candidate.sources.iter().any(|source| {
                source.id.as_deref() == Some(id)
                    && system_path::user_facing_path(&source.path)
                        == system_path::user_facing_path(dir)
            })
        {
            return Err(unverified());
        }
        after
            .candidate
            .sources
            .retain(|source| source.id.as_deref() != Some(id));
        after.candidate.registrations.retain(|space| space.id != id);
        if !self.snapshot.same(&after) {
            return Err(unverified());
        }
        Ok(())
    }

    /// Resolve the original active target to the one physical ready source
    /// of the already selected owner. An explicit child alias never opens
    /// a second root store; a child outside the owner's ready tree has no
    /// current operational key.
    pub(crate) fn current_active_source(
        &self,
    ) -> Result<(IndexKey, PathBuf), RoutineDiscoveryError> {
        let candidate = self
            .snapshot
            .candidate
            .sources
            .iter()
            .find(|source| {
                source.id == self.target.active_space_id
                    && system_path::user_facing_path(&source.path) == self.target.active_space_path
            })
            .ok_or(RoutineDiscoveryError::Unverified)?;
        self.current_candidate_source(candidate)
    }

    /// The original candidate's ready public keys, not its owner's broader
    /// ready tree. The caller must resolve each key through the same claim.
    pub(crate) fn requested_keys(&self) -> Vec<IndexKey> {
        let project = self.snapshot.candidate.root().path.clone();
        self.snapshot
            .candidate
            .sources
            .iter()
            .map(|source| match &source.id {
                Some(space_id) => IndexKey::Space {
                    project: project.clone(),
                    space_id: space_id.clone(),
                },
                None => IndexKey::Root(project.clone()),
            })
            .collect()
    }

    /// Map an explicit ready source of the original target to its exact
    /// physical owner. Never select a sibling of an alias target.
    pub(crate) fn current_requested_source(
        &self,
        key: &IndexKey,
    ) -> Result<(IndexKey, PathBuf), RoutineDiscoveryError> {
        if key.project() != self.snapshot.candidate.root().path
            && system_path::user_facing_path(key.project()) != self.target.project_path
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let id = IndexRuntimeState::space_id_for_key(key);
        let candidate = self
            .snapshot
            .candidate
            .sources
            .iter()
            .find(|source| source.id == id)
            .ok_or(RoutineDiscoveryError::Unverified)?;
        self.current_candidate_source(candidate)
    }

    fn current_candidate_source(
        &self,
        candidate: &ReadySource,
    ) -> Result<(IndexKey, PathBuf), RoutineDiscoveryError> {
        let tree = self
            .snapshot
            .registered_owner()
            .map_or(&self.snapshot.candidate, |owner| &owner.tree);
        let source = tree
            .sources
            .iter()
            .find(|source| source.physical == candidate.physical && source.path == candidate.path)
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let project = self.owner_project().to_path_buf();
        let key = match &source.id {
            Some(space_id) => IndexKey::Space {
                project,
                space_id: space_id.clone(),
            },
            None => IndexKey::Root(project),
        };
        Ok((key, source.path.clone()))
    }

    /// Derive a real saved address only from the original verified owner.
    /// A lost host is not an unregistered source.
    pub(crate) fn registered_address(
        &self,
    ) -> Result<Option<ProjectAddress>, RoutineDiscoveryError> {
        let gate = self
            .gate
            .upgrade()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        Ok(self.snapshot.registered_owner().map(|owner| {
            gate.host
                .local_project_address(owner.registration.id.clone())
        }))
    }

    /// Retirement observes the original physical source, including its
    /// relevant ready Spaces, rather than the redacted public Work target.
    pub(crate) fn protects_retirement(&self, path: &Path) -> bool {
        let physical = LocalOwner::physical_directory_key(path).ok();
        let mut sources = self.snapshot.candidate.sources.iter().chain(
            self.snapshot
                .registered_owner()
                .into_iter()
                .flat_map(|owner| &owner.tree.sources),
        );
        sources.any(|source| {
            source.path.starts_with(path) || physical.as_ref() == Some(&source.physical)
        })
    }

    /// Distinct addressed targets may share one exact physical owner and
    /// native claim (e.g. a registered root and its explicit child alias).
    /// Each original target must still pass its own current gate recheck.
    pub(crate) fn same_owner_generation(&self, other: &Self) -> bool {
        self.gate.ptr_eq(&other.gate)
            && self.snapshot.owner_root() == other.snapshot.owner_root()
            && self
                .lease
                .matches_generation(&other.lease.observe_generation())
            && match (&self.ephemeral, &other.ephemeral) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => {
                    self.snapshot.registered_owner() == other.snapshot.registered_owner()
                }
                _ => false,
            }
    }
}

impl StartupGate {
    fn snapshot_local_mcp_candidate(
        &self,
        target: &ActiveProjectContext,
    ) -> Result<ClaimSnapshot, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let candidate_path = Path::new(&target.project_path);
        let root = candidate_path.canonicalize()?;
        // The common resolver froze canonical, user-facing paths. Do not
        // accept a substituted spelling or rebuild a different selection.
        if system_path::user_facing_path(&root) != target.project_path {
            return Err(unverified());
        }
        let candidate = SourceTree::observe(&root)?;
        if !candidate.sources.iter().any(|source| {
            source.id == target.active_space_id
                && system_path::user_facing_path(&source.path) == target.active_space_path
        }) {
            return Err(unverified());
        }
        let registrations = self.observe_registrations()?;
        let mut registered = Vec::with_capacity(registrations.available.len());
        for registration in &registrations.available {
            let tree = registrations
                .trees
                .get(&registration.id)
                .ok_or_else(unverified)?
                .clone();
            registered.push(RegisteredTree {
                registration: registration.clone(),
                tree,
            });
        }
        let mut owner = None;
        for (index, entry) in registered.iter().enumerate() {
            if entry.tree.overlaps(&candidate) {
                // A registered Project/Space physically equal to the
                // candidate root can own it. An overlapping descendant or
                // several possible owners cannot prove a unique root hold.
                if !entry.tree.contains(&candidate.root().physical)
                    || owner.replace(index).is_some()
                {
                    return Err(unverified());
                }
            }
        }

        // A short request may use a retained independent project during
        // a partial observation, but cannot claim a new root in that state.
        let inventory = self.inventory.lock().unwrap();
        if inventory.publication != Publication::CompleteDriver
            || !registrations.readable(&inventory)
            || self.observe_registrations()? != registrations
            || ((registrations.partial()
                || inventory.registrations.as_ref() != Some(&registrations))
                && owner.is_none_or(|index| {
                    let entry = &registered[index].registration;
                    !self.allows_locked(
                        &inventory,
                        &self.host.local_project_address(entry.id.clone()),
                    )
                }))
            || (inventory.registrations.as_ref() == Some(&registrations)
                && !inventory.clean.iter().all(|(address, clean)| {
                    registrations.detached(&clean.target.registration)
                        || self.is_current(address, &registrations, clean)
                }))
            || !self.current_continuity(&inventory, &registrations)
            || inventory.prior.iter().any(|marker| {
                candidate.matches_marker(marker)
                    || owner.is_some_and(|index| {
                        let entry = &registered[index];
                        Self::matches_prior(marker, &entry.registration)
                            || entry.tree.matches_marker(marker)
                    })
            })
        {
            return Err(unverified());
        }
        let clean_owner = owner
            .and_then(|index| {
                let address = self
                    .host
                    .local_project_address(registered[index].registration.id.clone());
                inventory.clean.get(&address)
            })
            .map(Arc::downgrade);
        Ok(ClaimSnapshot {
            anchor: inventory.anchor.clone(),
            registered,
            candidate,
            owner,
            clean_owner,
        })
    }

    fn verify_local_mcp_lease(
        &self,
        snapshot: &ClaimSnapshot,
        lease: &ProjectLease,
    ) -> Result<(), RoutineDiscoveryError> {
        let root = snapshot.owner_root();
        // Existing native owner verification binds installation/election,
        // actual lock generation, owner root and every relevant source.
        let sources = snapshot.candidate.sources.iter().chain(
            snapshot
                .registered_owner()
                .into_iter()
                .flat_map(|entry| &entry.tree.sources),
        );
        for source in sources {
            let [_, _, project, space] =
                self.owner
                    .physical_project_keys(&self.host, lease, &root.path, &source.path)?;
            if project != root.physical || space != source.physical {
                return Err(RoutineDiscoveryError::Unverified);
            }
        }
        Ok(())
    }

    fn conflicts_with_other_claim(
        path: &Path,
        claim: &ProjectClaim,
        snapshot: &ClaimSnapshot,
    ) -> bool {
        path != snapshot.owner_root().path
            && (claim
                .startup_registration
                .as_ref()
                .is_some_and(|registration| snapshot.candidate.contains(&registration.physical))
                || claim
                    .ephemeral
                    .as_ref()
                    .is_some_and(|entry| entry.source.overlaps(&snapshot.candidate)))
    }

    // Reuse an existing exact map generation before attempting native
    // ownership. Another retained source sharing any addressed ready
    // directory is not eligible for an extra claim.
    fn existing_local_mcp_lease(
        &self,
        snapshot: &ClaimSnapshot,
    ) -> Result<Option<ProjectLease>, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let claims = self.claims.upgrade().ok_or_else(unverified)?;
        let root = &snapshot.owner_root().path;
        let current = claims.lock().unwrap();
        if current
            .iter()
            .any(|(path, claim)| Self::conflicts_with_other_claim(path, claim, snapshot))
        {
            return Err(unverified());
        }
        if let Some(owner) = snapshot.registered_owner() {
            return current
                .get(root)
                .filter(|claim| {
                    claim.startup_registration.as_ref() == Some(&owner.registration)
                        && claim.ephemeral.is_none()
                })
                .map(|claim| Some(claim.lease.clone()))
                .ok_or_else(unverified);
        }
        match current.get(root) {
            None => Ok(None),
            Some(claim)
                if claim.startup_registration.is_none()
                    && claim.ephemeral.as_ref().is_some_and(|entry| {
                        entry.source == snapshot.candidate && entry.hold.strong_count() != 0
                    }) =>
            {
                claim.lease.validate(root)?;
                Ok(Some(claim.lease.clone()))
            }
            Some(_) => Err(unverified()),
        }
    }

    fn retain_local_mcp_lease(
        &self,
        snapshot: &ClaimSnapshot,
        lease: &ProjectLease,
    ) -> Result<Option<Arc<EphemeralClaimHold>>, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let claims = self.claims.upgrade().ok_or_else(unverified)?;
        let root = &snapshot.owner_root().path;
        let mut current = claims.lock().unwrap();
        let generation = lease.observe_generation();
        if current.iter().any(|(path, claim)| {
            Self::conflicts_with_other_claim(path, claim, snapshot)
                || (path != root && claim.lease.matches_generation(&generation))
        }) {
            return Err(unverified());
        }
        if let Some(owner) = snapshot.registered_owner() {
            let claim = current.get(root).ok_or_else(unverified)?;
            if claim.startup_registration.as_ref() != Some(&owner.registration)
                || claim.ephemeral.is_some()
                || !claim.lease.matches_generation(&generation)
            {
                return Err(unverified());
            }
            return Ok(None);
        }

        if let Some(claim) = current.get(root) {
            if claim.startup_registration.is_some() || !claim.lease.matches_generation(&generation)
            {
                return Err(unverified());
            }
            let entry = claim.ephemeral.as_ref().ok_or_else(unverified)?;
            if entry.source != snapshot.candidate {
                return Err(unverified());
            }
            return entry.hold.upgrade().map(Some).ok_or_else(unverified);
        }
        let hold = Arc::new(EphemeralClaimHold {
            claims: Arc::downgrade(&claims),
            root: root.clone(),
            lease: lease.clone(),
        });
        current.insert(
            root.clone(),
            ProjectClaim {
                lease: lease.clone(),
                startup_registration: None,
                ephemeral: Some(EphemeralClaimEntry {
                    source: snapshot.candidate.clone(),
                    hold: Arc::downgrade(&hold),
                }),
            },
        );
        Ok(Some(hold))
    }
}

/// A volatile observation, never a hold. Retain the same weak native
/// generation and source snapshot for later re-observation.
pub(super) struct ObservedLocalActiveSource {
    pub(super) address: ProjectAddress,
    pub(super) target: ActiveProjectContext,
    snapshot: ClaimSnapshot,
    generation: crate::local::ProjectLeaseWitness,
}

impl ProjectRuntime {
    /// Read the exact registered and currently served source under the same
    /// native and lifecycle owner as local MCP claim admission. This never
    /// acquires a claim, opens a source or admits Work. The projection's
    /// synchronous publication/recheck runs before releasing these guards.
    pub(super) async fn with_observed_local_active_source<T>(
        &self,
        address: &ProjectAddress,
        space_id: Option<&str>,
        previous: Option<&ObservedLocalActiveSource>,
        observe: impl FnOnce(ObservedLocalActiveSource) -> T,
    ) -> Result<T, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let gate = self.startup.as_ref().ok_or_else(unverified)?;
        let resolved = gate
            .host
            .resolve_space(address, space_id)
            .map_err(|_| unverified())?;
        let target = ActiveProjectContext {
            project_path: system_path::user_facing_path(&resolved.project_path),
            active_space_id: resolved.space_id.clone(),
            active_space_path: system_path::user_facing_path(&resolved.space_path),
        };
        let before = gate.snapshot_local_mcp_candidate(&target)?;
        let owner = before.registered_owner().ok_or_else(unverified)?;
        let root = &owner.registration.root;
        if owner.registration.id != address.project_id || root != &resolved.project_path {
            return Err(unverified());
        }
        if previous.is_some_and(|source| {
            source.address != *address
                || source.target.active_space_id != target.active_space_id
                || !source.snapshot.same(&before)
        }) {
            return Err(unverified());
        }
        let _project = self.lifecycle_gate(root).lock_owned().await;
        let _scan = gate.scan.lock().await;

        let served = self.served_roots.lock().unwrap().contains(root);
        if !before.same(&gate.snapshot_local_mcp_candidate(&target)?)
            || !served
            || !self.index.is_project_open(root).await
            || !self.startup_allows_path(root)
        {
            return Err(unverified());
        }
        let key = self
            .index
            .key_for_project_space_id(root, target.active_space_id.as_deref())
            .await
            .map_err(|_| unverified())?;
        if self
            .index
            .dir_for_key(&key)
            .await
            .map_err(|_| unverified())?
            .canonicalize()?
            != resolved.space_path
        {
            return Err(unverified());
        }
        let lease = gate
            .existing_local_mcp_lease(&before)?
            .ok_or_else(unverified)?;
        if previous.is_some_and(|source| !lease.matches_generation(&source.generation))
            || !before.same(&gate.snapshot_local_mcp_candidate(&target)?)
        {
            return Err(unverified());
        }
        gate.verify_local_mcp_lease(&before, &lease)?;
        let generation = lease.observe_generation();
        // The projection cannot extend the physical claim's lifetime.
        drop(lease);
        Ok(observe(ObservedLocalActiveSource {
            address: address.clone(),
            target,
            snapshot: before,
            generation,
        }))
    }
}

impl ProjectRuntime {
    /// Prepared in-process claim only, from the shared frozen resolver
    /// candidate and this exact elected startup owner. No external identity,
    /// registration, Work, source-store or operational capability is accepted.
    pub async fn prepare_local_mcp_claim(
        &self,
        target: &ActiveProjectContext,
    ) -> Result<PreparedLocalMcpClaim, RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let gate = self.startup.as_ref().ok_or_else(unverified)?;
        let before = gate.snapshot_local_mcp_candidate(target)?;
        let _project = self
            .lifecycle_gate(&before.owner_root().path)
            .lock_owned()
            .await;
        let _scan = gate.scan.lock().await;
        if !before.same(&gate.snapshot_local_mcp_candidate(target)?) {
            return Err(unverified());
        }

        let lease = if let Some(lease) = gate.existing_local_mcp_lease(&before)? {
            lease
        } else {
            let owner = gate.owner.clone();
            let root = before.owner_root().path.clone();
            tokio::task::spawn_blocking(move || owner.claim_project(&root))
                .await
                .map_err(crate::local::LocalError::from)??
        };
        if !before.same(&gate.snapshot_local_mcp_candidate(target)?) {
            return Err(unverified());
        }
        gate.verify_local_mcp_lease(&before, &lease)?;
        let ephemeral = gate.retain_local_mcp_lease(&before, &lease)?;
        let admitted = PreparedLocalMcpClaim {
            gate: Arc::downgrade(gate),
            target: target.clone(),
            snapshot: before,
            lease,
            ephemeral,
        };
        self.recheck_local_mcp_claim(&admitted)?;
        Ok(admitted)
    }

    /// Recheck the exact weak startup/runtime owner and current native
    /// generation. This remains claim-only, not permission to use a pool,
    /// Store, Work or ordinary route.
    pub fn recheck_local_mcp_claim(
        &self,
        claim: &PreparedLocalMcpClaim,
    ) -> Result<(), RoutineDiscoveryError> {
        self.recheck_local_mcp_claim_with(claim, ClaimSnapshot::same)
    }

    /// A complete topology publication can retain the same clean registered
    /// source even when it replaces the installation-wide cut. Only the
    /// cache may follow that continuity. Requests still use their frozen cut.
    pub(crate) fn recheck_local_mcp_cache_claim(
        &self,
        claim: &PreparedLocalMcpClaim,
    ) -> Result<(), RoutineDiscoveryError> {
        self.recheck_local_mcp_claim_with(claim, ClaimSnapshot::same_cached_source)
    }

    fn recheck_local_mcp_claim_with(
        &self,
        claim: &PreparedLocalMcpClaim,
        matches_snapshot: fn(&ClaimSnapshot, &ClaimSnapshot) -> bool,
    ) -> Result<(), RoutineDiscoveryError> {
        let unverified = || RoutineDiscoveryError::Unverified;
        let gate = self.startup.as_ref().ok_or_else(unverified)?;
        if !claim.gate.ptr_eq(&Arc::downgrade(gate))
            || !matches_snapshot(
                &claim.snapshot,
                &gate.snapshot_local_mcp_candidate(&claim.target)?,
            )
        {
            return Err(unverified());
        }
        gate.verify_local_mcp_lease(&claim.snapshot, &claim.lease)?;
        let current = self.claims.lock().unwrap();
        let entry = current.get(claim.owner_project()).ok_or_else(unverified)?;
        if !entry
            .lease
            .matches_generation(&claim.lease.observe_generation())
            || match &claim.ephemeral {
                Some(hold) => {
                    entry.startup_registration.is_some()
                        || !entry
                            .ephemeral
                            .as_ref()
                            .is_some_and(|weak| weak.hold.ptr_eq(&Arc::downgrade(hold)))
                }
                None => {
                    entry.ephemeral.is_some()
                        || entry.startup_registration.as_ref()
                            != claim
                                .snapshot
                                .registered_owner()
                                .map(|owner| &owner.registration)
                }
            }
        {
            return Err(unverified());
        }
        Ok(())
    }
}

impl ProjectRuntime {
    pub(crate) fn is_exact_startup_gate(&self, gate: &Arc<StartupGate>) -> bool {
        self.startup
            .as_ref()
            .is_some_and(|actual| Arc::ptr_eq(actual, gate))
    }

    /// Consume the exact original prepared request in the actual accepting
    /// placement. No project, index, store or tool operation is performed.
    pub async fn admit_local_mcp_request(
        &self,
        lifecycle: &Lifecycle,
        request: PreparedLocalMcpRequest,
        services: SharedProjectSessionServices,
    ) -> Result<AdmittedLocalMcpRequest, ProtectedSessionError> {
        if request.closing() || !request.shares_services(self, &services) {
            return Err(ProtectedSessionError::Unavailable);
        }
        self.recheck_local_mcp_request(&request).await?;
        let _lifecycle = self
            .lifecycle_gate(request.owner_project())
            .lock_owned()
            .await;
        let served = self.prepared_mcp_served_owner(request.claim()).await?;
        self.sessions
            .admit_protected(self, lifecycle, request, services, served)
            .await
    }

    /// Exact retained Work/request observation, not a new operation permit.
    /// A confirmed ordinary Stop does not fabricate a completed task.
    pub async fn recheck_admitted_local_mcp_request(
        &self,
        lifecycle: &Lifecycle,
        request: &AdmittedLocalMcpRequest,
    ) -> Result<(), ProtectedSessionError> {
        if !request.matches_work(lifecycle) {
            return Err(ProtectedSessionError::Unavailable);
        }
        self.recheck_local_mcp_request(request.prepared()).await?;
        if !request.matches_work(lifecycle) {
            return Err(ProtectedSessionError::Unavailable);
        }
        Ok(())
    }

    /// Prepared selection of the same short owner or existing served index,
    /// from an already verified local physical claim. No project/cache/pool
    /// is opened and the result is not an operation permit.
    pub async fn prepare_local_mcp_request(
        &self,
        claim: PreparedLocalMcpClaim,
        services: SharedProjectSessionServices,
    ) -> Result<PreparedLocalMcpRequest, ProtectedSessionError> {
        self.recheck_local_mcp_claim(&claim)?;
        let _lifecycle = self
            .lifecycle_gate(claim.owner_project())
            .lock_owned()
            .await;
        self.recheck_local_mcp_claim(&claim)?;
        let served = self.prepared_mcp_served_owner(&claim).await?;
        self.sessions
            .prepare_protected(self, claim, services, served)
            .await
    }

    pub async fn recheck_local_mcp_request(
        &self,
        request: &PreparedLocalMcpRequest,
    ) -> Result<(), ProtectedSessionError> {
        // The lease already prevents a protected handover. Do not wait on
        // a lifecycle gate whose closer is waiting for this same request.
        let root = request.owner_project();
        let served = self.index.is_project_open(root).await;
        if served != self.served_roots.lock().unwrap().contains(root) {
            return Err(ProtectedSessionError::Unavailable);
        }
        if served && !self.startup_allows_path(root) {
            return Err(ProtectedSessionError::Unavailable);
        }
        self.sessions.recheck_protected(self, request, served).await
    }

    async fn prepared_mcp_served_owner(
        &self,
        claim: &PreparedLocalMcpClaim,
    ) -> Result<bool, ProtectedSessionError> {
        let root = claim.owner_project();
        let served = self.index.is_project_open(root).await;
        if served != self.served_roots.lock().unwrap().contains(root)
            || (served && (claim.is_ephemeral() || !self.startup_allows_path(root)))
        {
            return Err(ProtectedSessionError::Unavailable);
        }
        Ok(served)
    }
}

#[cfg(all(test, unix))]
mod tests;
