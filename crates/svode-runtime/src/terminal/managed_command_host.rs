//! Prepared actual physical host/source observation for one generated PTY.
//! The original TerminalProcess owns the only terminal Work and claim.

use super::*;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::identity::AcceptedTerminalHostWorkWitness;
use crate::identity::RuntimeHost;
use crate::lifecycle::Lifecycle;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::lifecycle::TerminalWorkWitness;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::local::AcceptedAgent;
use crate::local::LocalOwner;
use crate::project_runtime::ProjectRuntime;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::project_runtime::RetainedTerminalProject;

/// Publication of the actual initial direct native command on its original
/// terminal Operation Work. The Arc owns only immutable weak observation
/// metadata, not a process, PTY, WorkLease or physical project claim.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Clone)]
pub struct AcceptedTerminalPublication(Arc<TerminalPublication>);

#[cfg(any(target_os = "macos", target_os = "linux"))]
struct TerminalPublication {
    command: ManagedTerminalCommandWitness,
    host_work: Arc<AcceptedTerminalHostWorkWitness>,
    native: native::NativeCaptureWitness,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl AcceptedTerminalPublication {
    pub fn command(&self) -> &ManagedTerminalCommandWitness {
        &self.0.command
    }

    pub fn work_id(&self) -> u64 {
        self.work().id()
    }

    pub(crate) fn work(&self) -> &TerminalWorkWitness {
        self.0.host_work.terminal_work()
    }

    pub(crate) fn same_publication(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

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
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl<'a> PreparedTerminalHost<'a> {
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

    /// This is reached only from the actual native sample boundary. The
    /// old pre-write observation and merely queued/pending command cannot
    /// create a publication. Physical/native checks precede the narrow
    /// existing Lifecycle WorkEntry commit; no native I/O under its lock.
    pub(super) fn publish_native_capture(
        &self,
        process: &TerminalProcess,
        command: &ManagedTerminalCommandWitness,
    ) {
        let Some(prepared) = process.generated_resume.as_ref() else {
            return;
        };
        if !self.is_current(process, prepared) {
            return;
        }
        let Some(host_work) = prepared.accepted_host_work.as_ref() else {
            return;
        };
        let Some(native) = prepared.native_capture.as_ref().and_then(|capture| {
            capture.publication_witness(process, &prepared.generation.facts.args)
        }) else {
            return;
        };
        self.lifecycle
            .publish_terminal_capture(AcceptedTerminalPublication(Arc::new(TerminalPublication {
                command: command.clone(),
                host_work: host_work.clone(),
                native,
            })));
    }

    fn matches_publication(
        &self,
        process: &TerminalProcess,
        publication: &AcceptedTerminalPublication,
    ) -> bool {
        let Some(prepared) = process.generated_resume.as_ref() else {
            return false;
        };
        prepared
            .accepted_host_work
            .as_ref()
            .is_some_and(|work| Arc::ptr_eq(work, &publication.0.host_work))
            && prepared
                .native_capture
                .as_ref()
                .is_some_and(|capture| capture.matches_publication(&publication.0.native))
            && self.is_current(process, prepared)
            && self.lifecycle.matches_terminal_publication(publication)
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

/// Exact current managed PTY source and Work, not a second hold or
/// durable credential. The same terminal process owns the token.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CurrentManagedPty {
    pub(crate) pty_id: String,
    pub(crate) project: ProjectAddress,
    pub(crate) space_id: Option<String>,
    pub(crate) cwd: String,
    pub(crate) work_id: u64,
}

impl TerminalManager {
    pub(crate) fn current_managed_pty(
        &self,
        token: &str,
        host: PreparedTerminalHost<'_>,
    ) -> Option<CurrentManagedPty> {
        if token.is_empty() {
            return None;
        }
        let mut sessions = self.sessions.lock().ok()?;
        let mut matching = sessions
            .iter_mut()
            .filter(|(_, process)| process.managed_token.as_deref() == Some(token));
        let (id, process) = matching.next()?;
        if matching.next().is_some()
            || !process.input.open.load(Ordering::Acquire)
            || process.child.process_id().is_none()
            || !matches!(process.child.try_wait(), Ok(None))
        {
            return None;
        }
        let panels = self.panels.lock().ok()?;
        let panel = panels.get(id)?;
        if !matches!(
            panel.owner.kind,
            TerminalViewKind::Resume | TerminalViewKind::PendingSession
        ) || panel.ended.is_some()
        {
            return None;
        }
        let project = panel.owner.origin.project()?;
        let TerminalProjectHold::Standalone(hold) = process._project_claim.as_ref()? else {
            return None;
        };
        let work = process._work.as_ref()?;
        if !hold.belongs_to(host.projects, &project.root) {
            return None;
        }
        let observed = host
            .host
            .observe_accepted_terminal_work(
                host.lifecycle,
                host.owner,
                work,
                hold.lease(),
                Path::new(&process.session.cwd),
            )
            .ok()?;
        if observed.project() != &project.address
            || observed.space_id() != panel.owner.space_id.as_deref()
        {
            return None;
        }
        Some(CurrentManagedPty {
            pty_id: id.clone(),
            project: observed.project().clone(),
            space_id: observed.space_id().map(str::to_owned),
            cwd: process.session.cwd.clone(),
            work_id: observed.terminal_work().id(),
        })
    }

    /// Opt-in prepared direct-command host binding before the existing one
    /// literal generated write. Keep the ordinary generated and embedded
    /// paths unchanged. Physical/source observation is local synchronous
    /// work on the blocking host path; the callback cannot re-enter owners.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn start_agent_command_observed_with_host(
        &self,
        session: TerminalSession,
        spawn: AgentTerminalSpawn,
        host: PreparedTerminalHost<'_>,
        observe: impl FnOnce(ManagedTerminalCommandWitness) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        self.start_agent_command_inner(
            session,
            spawn,
            Some(observe),
            Some(host),
            #[cfg(test)]
            None,
        )
    }

    /// Revalidate one original PTY publication from the actual accepted
    /// request's immutable snapshot. This is individual candidate evidence,
    /// not unique classification among all producers or permission to use a
    /// tool. The old host/command/native caller proof remains the owner.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn matches_accepted_terminal_publication(
        &self,
        publication: &AcceptedTerminalPublication,
        host: PreparedTerminalHost<'_>,
        accepted: &AcceptedAgent,
    ) -> bool {
        if !accepted.contains_terminal_publication(publication, host.lifecycle, host.owner) {
            return false;
        }
        let instance = host.host.identity().instance_id;
        let Some(peer) = accepted.native_peer(instance) else {
            return false;
        };
        self.with_current_managed_command(publication.command(), |process, _| {
            host.matches_publication(process, publication)
                && native::current_native_peer_matches(process, accepted)
                && host.matches_publication(process, publication)
                && accepted.native_peer(instance) == Some(peer)
        })
        .unwrap_or(false)
    }

    /// Re-observe the exact original held Work, runtime/project claim,
    /// physical registered source and actual accepted native peer in the
    /// same command generation. Sampled evidence only, never a tool route,
    /// caller authority, provider launch-plan or execution-fence proof.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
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
