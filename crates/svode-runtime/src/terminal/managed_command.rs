//! Prepared evidence from the actual generated resume-command admission.
//! Native initial command/peer evidence is separate from the shell write.

use super::*;
use std::sync::Weak;
use svode_agents::writer::WriterClaimWitness;

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "managed_command_native.rs"]
mod native;

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[path = "managed_command_host.rs"]
mod host_work;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use host_work::AcceptedTerminalPublication;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) use host_work::CurrentManagedPty;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use host_work::PreparedTerminalHost;

/// Facts of the generated command and the terminal that admitted it. The
/// physical project/Work and active command child must be proved separately.
#[derive(Clone, PartialEq, Eq)]
pub struct ManagedTerminalCommandFacts {
    pub project: ProjectAddress,
    pub runtime_instance: Uuid,
    pub space_id: Option<String>,
    pub cwd: String,
    pub agent_session_id: String,
    pub source: AgentId,
    pub source_session_id: String,
    pub writer_target: WriterTarget,
    pub program: String,
    pub args: Vec<String>,
}

/// A weak in-process observation of a single generated command admission.
/// It owns neither the PTY, the Work/project holds nor the writer claim.
#[derive(Clone)]
pub struct ManagedTerminalCommandWitness {
    pty_id: String,
    generation: Weak<CommandGeneration>,
}

impl ManagedTerminalCommandWitness {
    pub fn pty_id(&self) -> &str {
        &self.pty_id
    }

    /// Captured facts (also available inside the pre-delivery callback).
    /// This does not revalidate the process or give caller authority.
    pub fn facts(&self) -> Option<ManagedTerminalCommandFacts> {
        self.generation.upgrade().and_then(|generation| {
            (!generation.failed.load(Ordering::Acquire)).then(|| generation.facts.clone())
        })
    }
}

struct CommandGeneration {
    facts: ManagedTerminalCommandFacts,
    project: TerminalProject,
    requested_cwd: String,
    writer: WriterClaimWitness,
    failed: AtomicBool,
}

/// Only the actual process of spawn_agent_shell_session owns this state.
pub(super) struct GeneratedResume {
    generation: Arc<CommandGeneration>,
    observed: bool,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    native_shell_program: Option<PathBuf>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    native_capture: Option<native::NativeInitialCommand>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    accepted_host_work: Option<Arc<crate::identity::AcceptedTerminalHostWorkWitness>>,
}

impl GeneratedResume {
    pub(super) fn prepare(
        writers: &WriterRegistry,
        project: &TerminalProject,
        cwd: &Path,
        space_id: Option<&str>,
        spawn: &AgentTerminalSpawn,
        claim: &WriterClaim,
    ) -> Option<Self> {
        let target =
            WriterTarget::Session(native_writer_key(&spawn.source, &spawn.resume_session_id));
        let writer = claim.witness();
        // A catalogue source id need not be the canonical native resume id.
        // The latter comes from the actual selection, not from later rows.
        if spawn.resume_session_id.is_empty()
            || spawn.command.program.is_empty()
            || spawn.command.cwd.as_ref() != Some(&spawn.cwd)
            || spawn.mcp_project_path.as_deref()
                != Some(system_path::user_facing_path(&project.root).as_str())
            || !writers.is_current_witness(&writer, &target, Writer::Pty)
        {
            return None;
        }
        Some(Self {
            generation: Arc::new(CommandGeneration {
                facts: ManagedTerminalCommandFacts {
                    project: project.address.clone(),
                    runtime_instance: project.instance_id,
                    space_id: space_id.map(str::to_owned),
                    cwd: system_path::user_facing_path(cwd),
                    agent_session_id: spawn.agent_session_id.clone(),
                    source: spawn.source.clone(),
                    source_session_id: spawn.source_session_id.clone(),
                    writer_target: target,
                    program: spawn.command.program.clone(),
                    args: spawn.command.args.clone(),
                },
                project: project.clone(),
                requested_cwd: spawn.cwd.clone(),
                writer,
                failed: AtomicBool::new(false),
            }),
            observed: false,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            native_shell_program: None,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            native_capture: None,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            accepted_host_work: None,
        })
    }

    pub(super) fn is_pending(&self) -> bool {
        !self.observed
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn set_native_shell_program(&mut self, program: &str) {
        self.native_shell_program = Some(PathBuf::from(program));
    }

    /// Later ordinary input does not revoke the shell-write observation,
    /// nor the exact already captured child. It can only prevent a pending
    /// native observation from binding a later command.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn cancel_pending_native_capture(&mut self) {
        if self
            .native_capture
            .as_ref()
            .is_some_and(native::NativeInitialCommand::is_pending)
        {
            self.native_capture = None;
        }
    }
}

impl CommandGeneration {
    fn matches_spawn(&self, spawn: &AgentTerminalSpawn) -> bool {
        self.facts.agent_session_id == spawn.agent_session_id
            && self.facts.source == spawn.source
            && self.facts.source_session_id == spawn.source_session_id
            && self.facts.writer_target
                == WriterTarget::Session(native_writer_key(&spawn.source, &spawn.resume_session_id))
            && self.facts.program == spawn.command.program
            && self.facts.args == spawn.command.args
            && self.requested_cwd == spawn.cwd
            && spawn.command.cwd.as_ref() == Some(&self.requested_cwd)
            && spawn.mcp_project_path.as_deref()
                == Some(system_path::user_facing_path(&self.project.root).as_str())
    }

    fn matches_owner(&self, process: &mut TerminalProcess, panel: Option<&PanelEntry>) -> bool {
        process.session.cwd == self.facts.cwd
            && process.mcp_project_path.as_deref()
                == Some(system_path::user_facing_path(&self.project.root).as_str())
            && !process.private_sign_in
            && process.master.is_some()
            && process.input.open.load(Ordering::Acquire)
            && process.child.process_id().is_some()
            && matches!(process.child.try_wait(), Ok(None))
            && panel.is_some_and(|panel| {
                panel.owner.kind == TerminalViewKind::Resume
                    && panel.owner.origin.project() == Some(&self.project)
                    && panel.owner.space_id == self.facts.space_id
                    && panel.ended.is_none()
            })
    }

    fn matches_writer(&self, writers: &WriterRegistry, claim: Option<&WriterClaim>) -> bool {
        claim.is_some_and(|claim| {
            self.writer.same_claim_generation(&claim.witness())
                && writers.is_current_witness(&self.writer, &self.facts.writer_target, Writer::Pty)
        })
    }

    fn matches_surface(&self, surface: Option<&AgentTerminalSurface>) -> bool {
        surface.is_some_and(|surface| {
            surface.live
                && surface.finished_at.is_none()
                && surface.agent_session_id == self.facts.agent_session_id
                && surface.source == self.facts.source
                && surface.source_session_id == self.facts.source_session_id
                && surface.shell_cwd == self.facts.cwd
                && surface
                    .initial_agent_argv
                    .iter()
                    .map(String::as_str)
                    .eq(std::iter::once(self.facts.program.as_str())
                        .chain(self.facts.args.iter().map(String::as_str)))
                && surface.initial_agent_cwd.as_ref() == Some(&self.requested_cwd)
        })
    }
}

fn refused() -> AppError {
    AppError::RuntimeCapabilityUnavailable
}

impl TerminalManager {
    pub(crate) fn start_agent_command(
        &self,
        session: TerminalSession,
        spawn: AgentTerminalSpawn,
    ) -> Result<(), AppError> {
        self.start_agent_command_inner(
            session,
            spawn,
            None::<fn(ManagedTerminalCommandWitness) -> Result<(), AppError>>,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            None,
            #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
            None,
        )
    }

    /// Opt-in in-process observation of the same generated command start.
    /// The synchronous callback runs before the single queue send, under
    /// the existing process/claim owner locks. It must not re-enter the
    /// terminal manager or wait on I/O. Refusal never sends the command.
    /// Success is not proof of an active command child or caller authority.
    pub fn start_agent_command_observed(
        &self,
        session: TerminalSession,
        spawn: AgentTerminalSpawn,
        observe: impl FnOnce(ManagedTerminalCommandWitness) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        self.start_agent_command_inner(
            session,
            spawn,
            Some(observe),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            None,
            #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
            None,
        )
    }

    fn start_agent_command_inner(
        &self,
        session: TerminalSession,
        spawn: AgentTerminalSpawn,
        observe: Option<impl FnOnce(ManagedTerminalCommandWitness) -> Result<(), AppError>>,
        #[cfg(any(target_os = "macos", target_os = "linux"))] accepted_host: Option<
            PreparedTerminalHost<'_>,
        >,
        #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
        before_native_publication: Option<&dyn Fn()>,
    ) -> Result<(), AppError> {
        let id = session.pty_id.clone();
        let data = agent_initial_shell_input(&spawn.command.program, &spawn.command.args);
        let surface = agent_surface_from_spawn(
            id.clone(),
            session.cwd.clone(),
            spawn.clone(),
            now_rfc3339(),
        );
        let (done, written) = mpsc::sync_channel(1);

        let generation = {
            // Serialize selection with queue admission, relink and process
            // removal. Never wait for delivery under these locks.
            let lock_error = |_| AppError::General("Terminal state lock poisoned".to_owned());
            let mut sessions = self.sessions.lock().map_err(lock_error)?;
            let process = sessions
                .get_mut(&id)
                .ok_or_else(|| session_not_found(&id))?;
            let mut surfaces = self
                .agent_surfaces
                .lock()
                .map_err(|_| AppError::General("Terminal state lock poisoned".to_owned()))?;
            // Only the opt-in producer requires the exact original addressed
            // source and writer to stay locked through the same queue send.
            let panels = observe
                .as_ref()
                .map(|_| self.panels.lock())
                .transpose()
                .map_err(|_| refused())?;
            let claims = observe
                .as_ref()
                .map(|_| self.writer_claims.lock())
                .transpose()
                .map_err(|_| refused())?;
            let generation = if let Some(observe) = observe {
                let Some(mut prepared) = process.generated_resume.take() else {
                    return Err(refused());
                };
                if prepared.observed {
                    // No second start on this PTY. Retain the already
                    // admitted observation; this invocation has no authority.
                    process.generated_resume = Some(prepared);
                    return Err(refused());
                }
                let panel = panels.as_ref().and_then(|panels| panels.get(&id));
                let claim = claims.as_ref().and_then(|claims| claims.get(&id));
                if session.cwd != process.session.cwd
                    || session.shell != process.session.shell
                    || surfaces.contains_key(&id)
                    || !panel.is_some_and(|panel| panel.attachments.never_attached())
                    || !prepared.generation.matches_spawn(&spawn)
                    || !prepared.generation.matches_owner(process, panel)
                    || !prepared.generation.matches_writer(&self.writers, claim)
                {
                    return Err(refused());
                }
                // Only the opt-in actual physical host path can bind
                // the original terminal's own retained Work and claim.
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                if let Some(host) = accepted_host {
                    prepared.accepted_host_work = Some(Arc::new(host.observe(process, &prepared)?));
                }
                // The original PTY has never admitted other input or a view.
                // Snapshot the native shell and exact selected image before
                // the single generated queue write. Missing evidence leaves
                // the older shell-write witness intact but cannot bind a peer.
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                if let Some(shell) = prepared.native_shell_program.as_deref() {
                    prepared.native_capture = native::NativeInitialCommand::begin(
                        process,
                        shell,
                        Path::new(&prepared.generation.facts.program),
                        Path::new(&prepared.generation.facts.cwd),
                    );
                }
                prepared.observed = true;
                let generation = Arc::downgrade(&prepared.generation);
                observe(ManagedTerminalCommandWitness {
                    pty_id: id.clone(),
                    generation: generation.clone(),
                })?;
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                if let Some(host) = accepted_host
                    && !host.is_current(process, &prepared)
                {
                    return Err(refused());
                }
                process.generated_resume = Some(prepared);
                Some(generation)
            } else {
                // Preserve ordinary launch behavior. A delivered ordinary
                // start cannot be upgraded into a prepared producer afterward.
                process.generated_resume = None;
                None
            };

            surfaces.insert(id.clone(), surface);
            let completion = generation.clone();
            let result = process.input.send(
                &id,
                data,
                None,
                Box::new(move |result| {
                    if result.is_err()
                        && let Some(generation) = completion.and_then(|weak| weak.upgrade())
                    {
                        generation.failed.store(true, Ordering::Release);
                    }
                    let _ = done.send(result);
                }),
            );
            if let Err(error) = result {
                process.generated_resume = None;
                return Err(error);
            }
            generation
        };
        let result = written
            .recv()
            .unwrap_or_else(|_| Err(session_not_found(&id)));
        if result.is_err() {
            if let Some(generation) = generation.and_then(|weak| weak.upgrade()) {
                generation.failed.store(true, Ordering::Release);
            }
        } else {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if let Some(generation) = generation {
                self.capture_initial_native(
                    &ManagedTerminalCommandWitness {
                        pty_id: id,
                        generation,
                    },
                    accepted_host,
                    #[cfg(test)]
                    before_native_publication,
                );
            }
        }
        result
    }

    /// Revalidate only the actual generated command admission. Even a
    /// current observation says nothing about descendants or how long the
    /// native command remains active inside a surviving shell.
    pub fn is_current_managed_command(&self, witness: &ManagedTerminalCommandWitness) -> bool {
        self.with_current_managed_command(witness, |_, _| ())
            .is_some()
    }

    fn with_current_managed_command<T>(
        &self,
        witness: &ManagedTerminalCommandWitness,
        check: impl FnOnce(&mut TerminalProcess, &PanelEntry) -> T,
    ) -> Option<T> {
        let Ok(mut sessions) = self.sessions.lock() else {
            return None;
        };
        let Some(process) = sessions.get_mut(&witness.pty_id) else {
            return None;
        };
        let Some(prepared) = process.generated_resume.as_ref() else {
            return None;
        };
        if !prepared.observed
            || !witness
                .generation
                .ptr_eq(&Arc::downgrade(&prepared.generation))
        {
            return None;
        }
        let generation = prepared.generation.clone();
        let Ok(surfaces) = self.agent_surfaces.lock() else {
            return None;
        };
        let Ok(panels) = self.panels.lock() else {
            return None;
        };
        let Ok(claims) = self.writer_claims.lock() else {
            return None;
        };
        let current = !generation.failed.load(Ordering::Acquire)
            && generation.matches_owner(process, panels.get(&witness.pty_id))
            && generation.matches_surface(surfaces.get(&witness.pty_id))
            && generation.matches_writer(&self.writers, claims.get(&witness.pty_id));
        if !current {
            process.generated_resume = None;
            return None;
        }
        Some(check(process, panels.get(&witness.pty_id)?))
    }
}

#[cfg(all(test, unix))]
#[path = "managed_command_tests.rs"]
pub(super) mod tests;
