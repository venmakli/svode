//! In-process observation of a host's actual accepted agent work and its
//! physical registered source. This is not a managed caller credential.

use std::path::Path;

use svode_core::page::{ResolvedSpaceTarget, registered_spaces};
use svode_core::routines::boot_witness::RoutineBootScope;
use svode_core::runtime::identity::{CallerIdentity, RuntimeIdentity};

use super::{ProjectAddress, RuntimeHost};
use crate::RuntimeError;
use crate::agent_sessions::operations_host::AcceptedExclusiveTurn;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
use crate::lifecycle::TerminalWorkWitness;
use crate::lifecycle::{
    AgentWorkWitness, Lifecycle, RoutineProducerGeneration, RoutineWorkProtection, Work, WorkLease,
};
use crate::local::{LocalOwner, ProjectLease, ProjectLeaseWitness};

/// Weak, non-serializable evidence only: it retains neither the accepted
/// lifecycle work nor the project's physical lock. No producer/session or
/// tool authority can be inferred from this host/source observation.
#[derive(Clone)]
pub struct AcceptedHostWorkWitness {
    work: AgentWorkWitness,
    claim: ProjectLeaseWitness,
    source: WorkSource,
}

impl AcceptedHostWorkWitness {
    pub fn work_id(&self) -> u64 {
        self.work.id
    }

    pub fn work(&self) -> &Work {
        &self.work.work
    }

    /// The actual prompt admission may check only the existing in-process
    /// generations while holding its own writer/projection locks. Physical
    /// source observation is performed separately, outside those locks.
    pub(crate) fn is_current_work(&self, lifecycle: &Lifecycle, claim: &ProjectLease) -> bool {
        lifecycle.matches_agent_work(&self.work) && claim.matches_generation(&self.claim)
    }

    pub(crate) fn is_current_provisional_work(
        &self,
        lifecycle: &Lifecycle,
        claim: &ProjectLease,
    ) -> bool {
        lifecycle.matches_provisional_agent_work(&self.work)
            && claim.matches_generation(&self.claim)
    }

    pub(crate) fn is_current_unpublished_canonical_work(
        &self,
        lifecycle: &Lifecycle,
        claim: &ProjectLease,
    ) -> bool {
        lifecycle.matches_unpublished_canonical_agent_work(&self.work)
            && claim.matches_generation(&self.claim)
    }

    /// Lifecycle publication derives its entry from the actual accepted
    /// host witness, not an independently supplied Work identity.
    pub(crate) fn agent_work_witness(&self) -> &AgentWorkWitness {
        &self.work
    }

    /// Protected Routine work keeps its original accepted (unpromoted)
    /// identity. Observe only its exact actionable generation.
    pub(crate) fn observe_routine_producer(
        &self,
        protection: &RoutineWorkProtection,
        claim: &ProjectLease,
        scope: &RoutineBootScope,
        scope_id: uuid::Uuid,
    ) -> Option<RoutineProducerGeneration> {
        if !claim.matches_generation(&self.claim) {
            return None;
        }
        protection.observe_producer(&self.work, claim, scope, scope_id)
    }

    /// The exact selected first-prompt owner supplies the canonical key
    /// and consumes its draft selection in the lifecycle commit boundary.
    pub(crate) fn promote_provisional(
        self,
        lifecycle: &Lifecycle,
        claim: &ProjectLease,
        session: &svode_agents::identity::SessionKey,
        consume: impl FnOnce() -> bool,
        accepted: impl FnOnce(AcceptedHostWorkWitness) -> Option<AcceptedExclusiveTurn>,
    ) -> Result<bool, RuntimeError> {
        if !claim.matches_generation(&self.claim) {
            return Err(RuntimeError::AddressDenied);
        }
        let Self {
            work,
            claim,
            source,
        } = self;
        lifecycle.promote_provisional_agent_work(work, session, consume, |work| {
            accepted(Self {
                work,
                claim,
                source,
            })
        })
    }

    /// The actual producer's working directory must have the same physical
    /// generation observed at Work admission, not just a matching spelling.
    pub(crate) fn matches_workdir(&self, cwd: &Path) -> bool {
        LocalOwner::physical_directory_key(cwd).is_ok_and(|current| current == self.source.cwd)
    }

    /// Immutable comparison of the host/source that actually accepted this
    /// exclusive turn, not its current path spelling. An old idle writer
    /// keeps only these values (no Work/claim), so the same verified
    /// physical source may reopen after the former Work hold has ended.
    pub(crate) fn exclusive_source(&self) -> svode_agents::ExclusiveSourceStamp {
        let mut parts = vec![
            self.work.instance_id.to_string(),
            self.work.project.machine_id.to_string(),
            self.work.project.project_id.clone(),
            self.source.account.participant_id.to_string(),
            self.source.account.device_id.to_string(),
            self.source
                .space_id
                .as_ref()
                .map_or_else(|| "root".to_owned(), |id| format!("space:{id}")),
        ];
        parts.extend(self.source.physical.clone());
        parts.push(self.source.cwd.clone());
        svode_agents::ExclusiveSourceStamp::from_comparison_parts(parts)
    }

    pub fn project(&self) -> &ProjectAddress {
        &self.work.project
    }

    /// The registered physical Space containing the admitted Work's cwd,
    /// or the physical project root. Work does not currently record an
    /// addressed Space; this is not evidence of a caller's chosen route
    /// or permission. The actual producer/admission must bind that separately.
    pub fn space_id(&self) -> Option<&str> {
        self.source.space_id.as_deref()
    }
}

/// Same physical-source observation for the original terminal Operation
/// Work, never promoted to agent Work or a managed caller credential.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) struct AcceptedTerminalHostWorkWitness {
    work: TerminalWorkWitness,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    claim: ProjectLeaseWitness,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    source: WorkSource,
    #[cfg(windows)]
    space_id: Option<String>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl AcceptedTerminalHostWorkWitness {
    pub(crate) fn terminal_work(&self) -> &TerminalWorkWitness {
        &self.work
    }

    pub(crate) fn project(&self) -> &ProjectAddress {
        &self.work.project
    }

    pub(crate) fn space_id(&self) -> Option<&str> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            self.source.space_id.as_deref()
        }
        #[cfg(windows)]
        {
            self.space_id.as_deref()
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WorkSource {
    account: CallerIdentity,
    physical: [String; 4],
    space_id: Option<String>,
    cwd: String,
}

impl RuntimeHost {
    /// Observe the actual work admitted by this accepting lifecycle and
    /// the already-owned exact physical project generation. The work record
    /// supplies its project and cwd; there are no caller target arguments.
    pub fn observe_accepted_agent_work(
        &self,
        lifecycle: &Lifecycle,
        owner: &LocalOwner,
        work: &WorkLease,
        claim: &ProjectLease,
    ) -> Result<AcceptedHostWorkWitness, RuntimeError> {
        let work = lifecycle
            .observe_agent_work(work)
            .ok_or(RuntimeError::AddressDenied)?;
        let source = self.observe_work_source(owner, claim, &work)?;
        if !lifecycle.matches_agent_work(&work) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(AcceptedHostWorkWitness {
            work,
            claim: claim.observe_generation(),
            source,
        })
    }

    /// Re-read the actual current work and source, using an existing owned
    /// claim supplied by its host. A dropped or renewed generation does not
    /// become valid again because the same path or work ID reappears.
    /// This is a point-in-time observation, not a new admission fence.
    pub fn validate_accepted_agent_work(
        &self,
        lifecycle: &Lifecycle,
        owner: &LocalOwner,
        claim: &ProjectLease,
        witness: &AcceptedHostWorkWitness,
    ) -> Result<(), RuntimeError> {
        if !witness.is_current_work(lifecycle, claim) {
            return Err(RuntimeError::AddressDenied);
        }
        self.validate_accepted_agent_work_source(owner, claim, witness)?;
        if !lifecycle.matches_agent_work(&witness.work) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    /// Physical/source recheck shared with the protected Routine producer.
    /// A caller must independently check the actual existing Work
    /// generation; this function is not Work or caller authority.
    pub(crate) fn validate_accepted_agent_work_source(
        &self,
        owner: &LocalOwner,
        claim: &ProjectLease,
        witness: &AcceptedHostWorkWitness,
    ) -> Result<(), RuntimeError> {
        if !claim.matches_generation(&witness.claim)
            || self.observe_work_source(owner, claim, &witness.work)? != witness.source
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    /// Derive only from the actual terminal-owner lease and already retained
    /// standalone claim. The terminal's own prepared command supplies cwd;
    /// it is not a request argument or a recovered session catalogue row.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn observe_accepted_terminal_work(
        &self,
        lifecycle: &Lifecycle,
        owner: &LocalOwner,
        work: &WorkLease,
        claim: &ProjectLease,
        cwd: &Path,
    ) -> Result<AcceptedTerminalHostWorkWitness, RuntimeError> {
        let observed = lifecycle
            .observe_terminal_work(work)
            .ok_or(RuntimeError::AddressDenied)?;
        let source = self.observe_registered_work_source(
            owner,
            claim,
            observed.instance_id,
            &observed.project,
            cwd,
        )?;
        if !lifecycle.matches_terminal_work(work, &observed) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(AcceptedTerminalHostWorkWitness {
            work: observed,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            claim: claim.observe_generation(),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            source,
            #[cfg(windows)]
            space_id: source.space_id,
        })
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn validate_accepted_terminal_work(
        &self,
        lifecycle: &Lifecycle,
        owner: &LocalOwner,
        work: &WorkLease,
        claim: &ProjectLease,
        cwd: &Path,
        witness: &AcceptedTerminalHostWorkWitness,
    ) -> Result<(), RuntimeError> {
        if !lifecycle.matches_terminal_work(work, &witness.work)
            || !claim.matches_generation(&witness.claim)
            || self.observe_registered_work_source(
                owner,
                claim,
                witness.work.instance_id,
                &witness.work.project,
                cwd,
            )? != witness.source
            || !lifecycle.matches_terminal_work(work, &witness.work)
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }

    fn observe_work_source(
        &self,
        owner: &LocalOwner,
        claim: &ProjectLease,
        work: &AgentWorkWitness,
    ) -> Result<WorkSource, RuntimeError> {
        let Work::AgentTurn { cwd, .. } = &work.work else {
            return Err(RuntimeError::AddressDenied);
        };
        self.observe_registered_work_source(owner, claim, work.instance_id, &work.project, cwd)
    }

    /// One registered physical-source/installation/account observer shared
    /// by the already accepted agent and terminal Work producers.
    fn observe_registered_work_source(
        &self,
        owner: &LocalOwner,
        claim: &ProjectLease,
        instance_id: uuid::Uuid,
        project: &ProjectAddress,
        cwd: &Path,
    ) -> Result<WorkSource, RuntimeError> {
        let denied = |_| RuntimeError::AddressDenied;
        if instance_id != self.identity().instance_id
            || project.machine_id != self.identity().machine.id
        {
            return Err(RuntimeError::AddressDenied);
        }
        // Observe existing identity bound to the actual machine/account,
        // without initializing, rebinding or changing the installation.
        let read_account = || {
            let (machine, account) = RuntimeIdentity::read_local(self.config_dir())
                .map_err(|_| RuntimeError::AddressDenied)?;
            if machine.id != self.identity().machine.id || account != self.identity().owner() {
                return Err(RuntimeError::AddressDenied);
            }
            Ok(account)
        };
        let account = read_account()?;
        let root = self
            .resolve_space(project, None)
            .map_err(|_| RuntimeError::AddressDenied)?;
        let directory = cwd.canonicalize().map_err(denied)?;
        if !directory.is_dir() || !directory.starts_with(&root.project_path) {
            return Err(RuntimeError::AddressDenied);
        }
        let source = self.resolve_work_space(project, root, &directory)?;
        let physical = owner
            .physical_project_keys(self, claim, &source.project_path, &source.space_path)
            .map_err(|_| RuntimeError::AddressDenied)?;
        let directory_key = LocalOwner::physical_directory_key(&directory)
            .map_err(|_| RuntimeError::AddressDenied)?;
        // Do not use an inconsistent observation made while the accepted
        // cwd or account changed. Future use must observe it again.
        if cwd.canonicalize().map_err(denied)? != directory
            || LocalOwner::physical_directory_key(&directory)
                .map_err(|_| RuntimeError::AddressDenied)?
                != directory_key
            || read_account()? != account
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(WorkSource {
            account,
            physical,
            space_id: source.space_id,
            cwd: directory_key,
        })
    }

    fn resolve_work_space(
        &self,
        project: &ProjectAddress,
        root: ResolvedSpaceTarget,
        directory: &Path,
    ) -> Result<ResolvedSpaceTarget, RuntimeError> {
        let references =
            registered_spaces(&root.project_path).map_err(|_| RuntimeError::AddressDenied)?;
        // Match the accepted cwd to a registered child, including its
        // physical aliases. A non-ready or ambiguous child cannot become
        // root evidence. The normal resolver owns readiness and boundaries.
        let mut containing = references.iter().filter(|reference| {
            let path = root.project_path.join(&reference.path);
            directory.starts_with(&path)
                || path
                    .canonicalize()
                    .is_ok_and(|path| directory.starts_with(&path))
        });
        let Some(reference) = containing.next() else {
            return Ok(root);
        };
        if containing.next().is_some()
            || references
                .iter()
                .filter(|other| other.id == reference.id)
                .count()
                != 1
        {
            return Err(RuntimeError::AddressDenied);
        }
        let source = self
            .resolve_space(project, Some(&reference.id))
            .map_err(|_| RuntimeError::AddressDenied)?;
        if source.project_path != root.project_path || !directory.starts_with(&source.space_path) {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::RequestAddress;
    use crate::lifecycle::{
        BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
    };
    use std::{fs, path::PathBuf};
    use svode_agents::identity::SessionKey;
    use svode_core::project::registry;

    fn lifecycle(host: &RuntimeHost) -> Lifecycle {
        Lifecycle::new(
            host.identity().instance_id,
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Foreground,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::ForegroundProcess,
                action: OwnerAction::ConnectExplicitly,
            },
        )
    }

    fn config(path: &Path, json: &str) {
        fs::create_dir_all(path.join(".svode")).unwrap();
        fs::write(path.join(".svode/config.json"), json).unwrap();
    }

    struct Fixture {
        _root: tempfile::TempDir,
        config: PathBuf,
        project: PathBuf,
        cwd: PathBuf,
        host: RuntimeHost,
        owner: LocalOwner,
        lifecycle: Lifecycle,
        address: ProjectAddress,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let config_path = root.path().join("config");
            let project = root.path().join("project");
            config(
                &project,
                r#"{"name":"Project","spaces":[{"id":"child","path":"Space"}]}"#,
            );
            let space = project.join("Space");
            config(&space, r#"{"name":"Space"}"#);
            let cwd = space.join("work");
            fs::create_dir(&cwd).unwrap();
            let host = RuntimeHost::open(&config_path).unwrap();
            registry::add(&config_path, "same-project", project.to_str().unwrap()).unwrap();
            let address = host.local_project_address("same-project".into());
            let owner = LocalOwner::elect_for_test(&host).unwrap();
            let lifecycle = lifecycle(&host);
            Self {
                _root: root,
                config: config_path,
                project,
                cwd,
                host,
                owner,
                lifecycle,
                address,
            }
        }

        fn claim(&self) -> ProjectLease {
            self.owner.claim_project(&self.project).unwrap()
        }

        fn work(&self, session: Option<SessionKey>) -> Work {
            Work::AgentTurn {
                agent: "fixture".into(),
                session,
                cwd: self.cwd.clone(),
            }
        }

        fn admit(&self, work: Work) -> WorkLease {
            self.lifecycle
                .admit_in_project(work, Some(self.address.clone()))
                .unwrap()
        }

        fn observe(
            &self,
            work: &WorkLease,
            claim: &ProjectLease,
        ) -> Result<AcceptedHostWorkWitness, RuntimeError> {
            self.host
                .observe_accepted_agent_work(&self.lifecycle, &self.owner, work, claim)
        }

        fn validate(
            &self,
            claim: &ProjectLease,
            proof: &AcceptedHostWorkWitness,
        ) -> Result<(), RuntimeError> {
            self.host
                .validate_accepted_agent_work(&self.lifecycle, &self.owner, claim, proof)
        }

        fn registry_path(&self, path: &Path) {
            let mut records = registry::read(&self.config).unwrap();
            records
                .spaces
                .iter_mut()
                .find(|entry| entry.id == self.address.project_id)
                .unwrap()
                .path = path.to_string_lossy().into_owned();
            registry::write(&self.config, &records).unwrap();
        }
    }

    #[test]
    fn actual_host_work_witness_is_weak_and_exact_for_work_and_physical_claim_generations() {
        let fixture = Fixture::new();
        let claim = fixture.claim();
        let agent_work = fixture.work(None); // accepted provisional work
        let work = fixture.admit(agent_work.clone());
        let admitted = fixture.lifecycle.status();
        let proof = fixture.observe(&work, &claim).unwrap();
        assert_eq!(proof.work(), &agent_work);
        assert_eq!(proof.work_id(), admitted.work[0].id);
        assert_eq!(proof.project(), &fixture.address);
        assert_eq!(proof.space_id(), Some("child"));
        fixture.validate(&claim, &proof).unwrap();
        assert_eq!(fixture.lifecycle.status(), admitted);

        // An unrelated work revision does not retarget the accepted work.
        let second = fixture.admit(agent_work.clone());
        fixture.validate(&claim, &proof).unwrap();
        drop(second);
        fixture.validate(&claim, &proof).unwrap();

        // A new lifecycle with the same instance label, first work ID
        // and input fields is still not the original owner's generation.
        let foreign_lifecycle = lifecycle(&fixture.host);
        let foreign_work = foreign_lifecycle
            .admit_in_project(agent_work.clone(), Some(fixture.address.clone()))
            .unwrap();
        assert_eq!(foreign_lifecycle.status().work[0].id, proof.work_id());
        assert!(
            fixture
                .host
                .observe_accepted_agent_work(
                    &fixture.lifecycle,
                    &fixture.owner,
                    &foreign_work,
                    &claim,
                )
                .is_err()
        );
        assert!(
            fixture
                .host
                .validate_accepted_agent_work(&foreign_lifecycle, &fixture.owner, &claim, &proof,)
                .is_err()
        );

        // Another borrow of the *same* physical claim is a valid alias.
        let alias_claim = fixture
            .owner
            .claim_project(&fixture.project.join("."))
            .unwrap();
        fixture.validate(&alias_claim, &proof).unwrap();
        drop((claim, alias_claim));
        assert_eq!(
            fixture.owner.project_owner(&fixture.project).unwrap(),
            None,
            "witness keeps no physical lock"
        );
        let renewed_claim = fixture.claim();
        assert!(fixture.validate(&renewed_claim, &proof).is_err());
        let renewed_proof = fixture.observe(&work, &renewed_claim).unwrap();
        fixture.validate(&renewed_claim, &renewed_proof).unwrap();

        // Releasing the actual work does not keep a hidden lifecycle hold.
        drop(work);
        assert!(fixture.lifecycle.status().work.is_empty());
        assert!(!fixture.lifecycle.has_pending_work());
        assert!(fixture.validate(&renewed_claim, &renewed_proof).is_err());
        let next = fixture.admit(agent_work);
        let next_proof = fixture.observe(&next, &renewed_claim).unwrap();
        assert_ne!(next_proof.work_id(), proof.work_id());
        assert!(fixture.validate(&renewed_claim, &proof).is_err());
        assert!(
            fixture
                .lifecycle
                .stop_for_update(Some(&fixture.lifecycle.status().confirmation))
        );
        assert!(
            fixture.validate(&renewed_claim, &next_proof).is_err(),
            "stopping admits no new proof"
        );
        drop(next);
        assert!(!fixture.lifecycle.has_pending_work());
    }

    #[test]
    fn actual_host_work_resolves_current_registered_space_and_rejects_changed_source() {
        let fixture = Fixture::new();
        let claim = fixture.claim();
        let work =
            fixture.admit(fixture.work(Some(SessionKey::from_acp("fixture", "session", true))));
        let proof = fixture.observe(&work, &claim).unwrap();
        assert_eq!(proof.space_id(), Some("child"));

        #[cfg(unix)]
        {
            let alias = fixture._root.path().join("alias");
            std::os::unix::fs::symlink(&fixture.project, &alias).unwrap();
            fixture.registry_path(&alias);
            fixture.validate(&claim, &proof).unwrap();
        }
        // The same logical project address redirected to another physical
        // copy is not proof of the admitted source.
        let other = fixture._root.path().join("other");
        config(&other, r#"{"name":"Other"}"#);
        fixture.registry_path(&other);
        assert!(fixture.validate(&claim, &proof).is_err());
        fixture.registry_path(&fixture.project);
        fixture.validate(&claim, &proof).unwrap();

        // A Space identifier retarget or same-name working-directory
        // replacement is not the originally observed Work source.
        config(
            &fixture.project,
            r#"{"name":"Project","spaces":[{"id":"different","path":"Space"}]}"#,
        );
        assert!(fixture.validate(&claim, &proof).is_err());
        config(
            &fixture.project,
            r#"{"name":"Project","spaces":[{"id":"child","path":"Space"},{"id":"duplicate","path":"Space"}]}"#,
        );
        assert!(fixture.observe(&work, &claim).is_err());
        config(
            &fixture.project,
            r#"{"name":"Project","spaces":[{"id":"child","path":"Space"}]}"#,
        );
        // A configured but non-ready child must not downgrade to root.
        let modules = fixture.project.join(".gitmodules");
        fs::write(
            &modules,
            "[submodule \"Space\"]\n    path = Space\n    url = fixture\n",
        )
        .unwrap();
        assert!(fixture.observe(&work, &claim).is_err());
        fs::remove_file(modules).unwrap();
        let parked = fixture.cwd.with_file_name("parked-work");
        fs::rename(&fixture.cwd, &parked).unwrap();
        assert!(fixture.validate(&claim, &proof).is_err());
        fs::create_dir(&fixture.cwd).unwrap();
        assert!(fixture.validate(&claim, &proof).is_err());
        fs::remove_dir(&fixture.cwd).unwrap();
        fs::rename(&parked, &fixture.cwd).unwrap();
        fixture.validate(&claim, &proof).unwrap();

        // Missing account evidence remains missing: observation never
        // initializes, repairs, or changes the installation identity.
        let identity = fixture.config.join("runtime-identity.json");
        let backup = fixture.config.join("parked-identity");
        let prior = fs::read(&identity).unwrap();
        fs::rename(&identity, &backup).unwrap();
        assert!(fixture.validate(&claim, &proof).is_err());
        assert!(fixture.observe(&work, &claim).is_err());
        assert!(!identity.exists());
        fs::rename(&backup, &identity).unwrap();
        fixture.validate(&claim, &proof).unwrap();
        assert_eq!(fs::read(identity).unwrap(), prior);
    }

    #[test]
    fn actual_host_work_refuses_foreign_owner_projects_and_non_agent_admissions() {
        let first = Fixture::new();
        let second = Fixture::new();
        let first_claim = first.claim();
        let second_claim = second.claim();
        let key = SessionKey::from_acp("fixture", "same-session", true);
        let first_work = first.admit(first.work(Some(key.clone())));
        let second_work = second.admit(second.work(Some(key)));
        let first_proof = first.observe(&first_work, &first_claim).unwrap();
        let second_proof = second.observe(&second_work, &second_claim).unwrap();
        assert_eq!(first_proof.work_id(), second_proof.work_id());
        assert_eq!(
            first_proof.project().project_id,
            second_proof.project().project_id
        );
        assert!(second.validate(&second_claim, &first_proof).is_err());
        assert!(first.validate(&first_claim, &second_proof).is_err());
        assert!(first.observe(&second_work, &first_claim).is_err());
        assert!(first.observe(&first_work, &second_claim).is_err());
        assert!(
            first
                .host
                .validate_accepted_agent_work(
                    &first.lifecycle,
                    &second.owner,
                    &first_claim,
                    &first_proof,
                )
                .is_err()
        );

        let unbound = first.lifecycle.admit(first.work(None)).unwrap();
        assert!(first.observe(&unbound, &first_claim).is_err());
        let request = RequestAddress::Project {
            project: first.address.clone(),
        };
        let operation = first
            .lifecycle
            .admit(Work::Operation {
                operation: "read".into(),
                address: request.clone(),
            })
            .unwrap();
        let readback = first
            .lifecycle
            .admit_project_observation("read".into(), request)
            .unwrap();
        let maintenance = first
            .lifecycle
            .admit_project_maintenance(first.address.clone(), "maintenance")
            .unwrap();
        for work in [&operation, &readback, &maintenance] {
            assert!(first.observe(work, &first_claim).is_err());
        }
        let outside = first.admit(Work::AgentTurn {
            agent: "fixture".into(),
            session: None,
            cwd: second.cwd.clone(),
        });
        assert!(first.observe(&outside, &first_claim).is_err());
        #[cfg(unix)]
        {
            let escape = first.project.join("escape");
            std::os::unix::fs::symlink(&second.cwd, &escape).unwrap();
            let escaped = first.admit(Work::AgentTurn {
                agent: "fixture".into(),
                session: None,
                cwd: escape,
            });
            assert!(first.observe(&escaped, &first_claim).is_err());
        }
        let wrong_session = first.admit(first.work(Some(SessionKey::from_acp(
            "foreign-agent",
            "same-session",
            true,
        ))));
        assert!(first.observe(&wrong_session, &first_claim).is_err());
        // Actual accepted root working directory is a valid root source.
        let root = first.admit(Work::AgentTurn {
            agent: "fixture".into(),
            session: None,
            cwd: first.project.clone(),
        });
        assert_eq!(first.observe(&root, &first_claim).unwrap().space_id(), None);
    }
}
