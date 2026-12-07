//! Prepared actual physical host/source observation for one generated PTY.
//! The original TerminalProcess owns the only terminal Work and claim.

use super::*;
use crate::identity::{AcceptedTerminalHostWorkWitness, RuntimeHost};
use crate::lifecycle::Lifecycle;
use crate::local::{AcceptedAgent, LocalOwner};
use crate::project_runtime::{ProjectRuntime, RetainedTerminalProject};

/// In-process composition of the standalone accepting host. No request
/// supplied ProjectLease, WorkLease, cwd, agent identity or source; those
/// come exclusively from the existing terminal owner and command facts.
/// References are ephemeral, not additional ownership or credentials.
#[derive(Clone, Copy)]
pub struct PreparedTerminalHost<'a> {
    host: &'a RuntimeHost,
    owner: &'a LocalOwner,
    projects: &'a ProjectRuntime,
    lifecycle: &'a Lifecycle,
}

impl<'a> PreparedTerminalHost<'a> {
    pub fn new(
        host: &'a RuntimeHost,
        owner: &'a LocalOwner,
        projects: &'a ProjectRuntime,
        lifecycle: &'a Lifecycle,
    ) -> Self {
        Self {
            host,
            owner,
            projects,
            lifecycle,
        }
    }

    fn held<'p>(
        &self,
        process: &'p TerminalProcess,
        prepared: &GeneratedResume,
    ) -> Option<(&'p RetainedTerminalProject, &'p WorkLease)> {
        let TerminalProjectHold::Standalone(hold) = process._project_claim.as_ref()? else {
            return None;
        };
        let generation = &prepared.generation;
        let project = &generation.project;
        if project.config != self.host.config_dir()
            || project.instance_id != self.host.identity().instance_id
            || project.address.machine_id != self.host.identity().machine.id
            || !hold.belongs_to(self.projects, &project.root)
            || process.session.cwd != generation.facts.cwd
        {
            return None;
        }
        Some((hold, process._work.as_ref()?))
    }

    /// Called before the same selected generated write. Keep the proof in
    /// that command generation, not in another admission or registry.
    pub(super) fn observe(
        &self,
        process: &TerminalProcess,
        prepared: &GeneratedResume,
    ) -> Result<AcceptedTerminalHostWorkWitness, AppError> {
        let (hold, work) = self.held(process, prepared).ok_or_else(refused)?;
        let observed = self
            .host
            .observe_accepted_terminal_work(
                self.lifecycle,
                self.owner,
                work,
                hold.lease(),
                Path::new(&process.session.cwd),
            )
            .map_err(|_| refused())?;
        if observed.project() != &prepared.generation.facts.project
            || observed.space_id() != prepared.generation.facts.space_id.as_deref()
            || !hold.belongs_to(self.projects, &prepared.generation.project.root)
        {
            return Err(refused());
        }
        Ok(observed)
    }

    pub(super) fn is_current(&self, process: &TerminalProcess, prepared: &GeneratedResume) -> bool {
        let Some(observed) = prepared.accepted_host_work.as_ref() else {
            return false;
        };
        let Some((hold, work)) = self.held(process, prepared) else {
            return false;
        };
        observed.project() == &prepared.generation.facts.project
            && observed.space_id() == prepared.generation.facts.space_id.as_deref()
            && self
                .host
                .validate_accepted_terminal_work(
                    self.lifecycle,
                    self.owner,
                    work,
                    hold.lease(),
                    Path::new(&process.session.cwd),
                    observed,
                )
                .is_ok()
            && hold.belongs_to(self.projects, &prepared.generation.project.root)
    }
}

impl TerminalManager {
    /// Opt-in prepared direct-command host binding before the existing one
    /// literal generated write. Keep the ordinary generated and embedded
    /// paths unchanged. Physical/source observation is local synchronous
    /// work on the blocking host path; the callback cannot re-enter owners.
    pub fn start_agent_command_observed_with_host(
        &self,
        session: TerminalSession,
        spawn: AgentTerminalSpawn,
        host: PreparedTerminalHost<'_>,
        observe: impl FnOnce(ManagedTerminalCommandWitness) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        self.start_agent_command_inner(session, spawn, Some(observe), Some(host))
    }

    /// Re-observe the exact original held Work, runtime/project claim,
    /// physical registered source and actual accepted native peer in the
    /// same command generation. Sampled evidence only, never a tool route,
    /// caller authority, provider launch-plan or execution-fence proof.
    pub fn is_current_accepted_terminal_peer(
        &self,
        witness: &ManagedTerminalCommandWitness,
        host: PreparedTerminalHost<'_>,
        accepted: &AcceptedAgent,
    ) -> bool {
        self.with_current_managed_command(witness, |process, _| {
            process
                .generated_resume
                .as_ref()
                .is_some_and(|prepared| host.is_current(process, prepared))
                && native::current_native_peer_matches(process, accepted)
                && process
                    .generated_resume
                    .as_ref()
                    .is_some_and(|prepared| host.is_current(process, prepared))
        })
        .unwrap_or(false)
    }
}
