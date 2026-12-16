//! Prepared host composition for resolving an active managed PTY token.
//! The original TerminalProcess owns the only terminal Work and claim.

use super::*;
use crate::identity::RuntimeHost;
use crate::lifecycle::Lifecycle;
use crate::local::LocalOwner;
use crate::project_runtime::ProjectRuntime;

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
}
