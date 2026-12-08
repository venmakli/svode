//! Prepared native evidence for a literal, direct initial resume command.
//! Neither the shell, writer registration nor session status proves a caller.

use super::*;
use svode_core::process::native_sources::{
    NativeExecutableSource, NativeProcessObservation, NativeWorkingDirectory,
    observe_same_account_process,
};

const CAPTURE_WAIT: Duration = Duration::from_secs(2);
const CAPTURE_INTERVAL: Duration = Duration::from_millis(15);

struct ShellGeneration {
    process: NativeProcessObservation,
    source: NativeExecutableSource,
}

impl ShellGeneration {
    fn begin(process: &TerminalProcess, shell_program: &Path) -> Option<Self> {
        let pid = child_pid(process)?;
        let shell = observe_same_account_process(pid)?;
        // The resolved shell is selected by the existing PTY owner, not
        // provided by a client or discovered from its history.
        let source = NativeExecutableSource::observe(&shell_program.canonicalize().ok()?)?;
        (shell.process_group() == pid
            && foreground(process) == Some(pid)
            && source.matches_loaded(&shell)
            && foreground(process) == Some(pid))
        .then_some(Self {
            process: shell,
            source,
        })
    }

    fn is_current(&self, process: &TerminalProcess) -> bool {
        child_pid(process) == Some(self.process.pid()) && self.source.matches_loaded(&self.process)
    }
}

fn child_pid(process: &TerminalProcess) -> Option<libc::pid_t> {
    libc::pid_t::try_from(process.child.process_id()?)
        .ok()
        .filter(|pid| *pid > 0)
}

fn foreground(process: &TerminalProcess) -> Option<libc::pid_t> {
    // portable-pty 0.9's Unix master returns tcgetpgrp on its own native fd.
    process
        .master
        .as_ref()?
        .process_group_leader()
        .filter(|pid| *pid > 0)
}

/// The capture becomes ineligible once competing input or attachment can
/// have happened. Nothing ever recreates a failed/expired capture.
pub(super) struct NativeInitialCommand {
    shell: ShellGeneration,
    expected: NativeExecutableSource,
    initial_cwd: NativeWorkingDirectory,
    phase: Phase,
}

enum Phase {
    WaitingForInitialForeground,
    InitialForeground(NativeProcessObservation),
    Captured(Arc<NativeProcessObservation>),
}

/// Exact weak identity of the positively observed capture on the original
/// native command. It owns neither a process handle nor its PTY/Work.
pub(super) struct NativeCaptureWitness(Weak<NativeProcessObservation>);

enum Sample {
    Pending,
    Captured,
    Refused,
}

enum PeerObservation {
    Matched,
    Refused,
    Retired,
}

impl NativeInitialCommand {
    pub(super) fn begin(
        process: &TerminalProcess,
        shell_program: &Path,
        selected_program: &Path,
        selected_cwd: &Path,
    ) -> Option<Self> {
        // This leaf only proves a direct canonical native executable.
        // Shell scripts/interpreters/future adapter wrappers must not match
        // through a basename, a fallback path or a guessed executable.
        let expected = NativeExecutableSource::observe(selected_program)?;
        let initial_cwd = NativeWorkingDirectory::observe(selected_cwd)?;
        let shell = ShellGeneration::begin(process, shell_program)?;
        Some(Self {
            shell,
            expected,
            initial_cwd,
            phase: Phase::WaitingForInitialForeground,
        })
    }

    pub(super) fn is_pending(&self) -> bool {
        !matches!(self.phase, Phase::Captured(_))
    }

    fn sample(&mut self, process: &TerminalProcess, args: &[String]) -> Sample {
        if !self.shell.is_current(process) {
            return Sample::Refused;
        }
        let Some(group) = foreground(process) else {
            return Sample::Refused;
        };
        if group == self.shell.process.pid() {
            // Before the first job arrives the original shell is foreground.
            // Once a new generation was seen, a return to the shell ends
            // this attempt. Never observe the next job instead.
            return if matches!(self.phase, Phase::WaitingForInitialForeground) {
                Sample::Pending
            } else {
                Sample::Refused
            };
        }
        if matches!(self.phase, Phase::WaitingForInitialForeground) {
            let Some(job) = observe_same_account_process(group) else {
                return Sample::Refused;
            };
            if job.process_group() != group || !job.is_direct_child_of(&self.shell.process) {
                return Sample::Refused;
            }
            // Observe the first job generation even if the fork has not
            // completed exec yet; only that exact generation may match.
            self.phase = Phase::InitialForeground(job);
        }
        let Phase::InitialForeground(job) = &self.phase else {
            return Sample::Refused;
        };
        if job.pid() != group
            || group != job.process_group()
            || !job.is_direct_child_of(&self.shell.process)
        {
            return Sample::Refused;
        }
        if !self.expected.matches_loaded(job) {
            return Sample::Pending;
        }
        // Once the selected direct native image is observed, different
        // or unavailable actual argv/initial physical cwd is not another
        // opportunity to bind a later exec of the same PID.
        if !self
            .expected
            .matches_initial_invocation(job, args, &self.initial_cwd)
        {
            return Sample::Refused;
        }
        if foreground(process) != Some(group)
            || !self.shell.is_current(process)
            || !job.is_direct_child_of(&self.shell.process)
        {
            return Sample::Refused;
        }
        self.phase = Phase::Captured(Arc::new(job.clone()));
        Sample::Captured
    }

    fn current_job(
        &self,
        process: &TerminalProcess,
        job: &NativeProcessObservation,
        args: &[String],
    ) -> bool {
        self.shell.is_current(process)
            && foreground(process) == Some(job.process_group())
            && job.is_direct_child_of(&self.shell.process)
            && self.expected.matches_current_argv(job, args)
            && foreground(process) == Some(job.process_group())
            && self.shell.is_current(process)
    }

    /// Only the original positively sampled, still-current direct command
    /// can publish. Never sample another process or remint this capture.
    pub(super) fn publication_witness(
        &self,
        process: &TerminalProcess,
        args: &[String],
    ) -> Option<NativeCaptureWitness> {
        let Phase::Captured(job) = &self.phase else {
            return None;
        };
        self.current_job(process, job, args)
            .then(|| NativeCaptureWitness(Arc::downgrade(job)))
    }

    pub(super) fn matches_publication(&self, witness: &NativeCaptureWitness) -> bool {
        matches!(&self.phase, Phase::Captured(job) if witness.0.ptr_eq(&Arc::downgrade(job)))
    }

    fn matches_peer(
        &self,
        process: &TerminalProcess,
        args: &[String],
        peer: &NativeProcessObservation,
    ) -> PeerObservation {
        let Phase::Captured(job) = &self.phase else {
            return PeerObservation::Refused;
        };
        if !self.current_job(process, job, args) {
            return PeerObservation::Retired;
        }
        let belongs = peer.has_current_ancestor(job);
        if !self.current_job(process, job, args) {
            return PeerObservation::Retired;
        }
        if belongs {
            PeerObservation::Matched
        } else {
            // An unrelated peer must not revoke the still-current job.
            PeerObservation::Refused
        }
    }
}

impl TerminalManager {
    /// Called only after the actual generated write completed. One bounded
    /// observation attempt while the original initial input boundary holds;
    /// no lock is held between samples and attach/input are never delayed
    /// while waiting for a command to appear. The prepared blocking path
    /// samples the first observed foreground generation, not unobserved
    /// shell startup/precmd transitions or provider wrapper/argv lineage.
    pub(super) fn capture_initial_native(
        &self,
        witness: &ManagedTerminalCommandWitness,
        host: Option<PreparedTerminalHost<'_>>,
        #[cfg(test)] before_publication: Option<&dyn Fn()>,
    ) {
        let deadline = Instant::now() + CAPTURE_WAIT;
        loop {
            let sample = self.with_current_managed_command(witness, |process, panel| {
                let mut capture = process.generated_resume.as_mut()?.native_capture.take()?;
                if !panel.attachments.never_attached() || Instant::now() >= deadline {
                    return None;
                }
                let args = &process.generated_resume.as_ref()?.generation.facts.args;
                match capture.sample(process, args) {
                    Sample::Refused => None,
                    sample => {
                        process.generated_resume.as_mut()?.native_capture = Some(capture);
                        if matches!(sample, Sample::Captured)
                            && let Some(host) = host
                        {
                            // Test synchronization at the real native
                            // sample-before-publication boundary only.
                            #[cfg(test)]
                            if let Some(gate) = before_publication {
                                gate();
                            }
                            host.publish_native_capture(process, witness);
                        }
                        Some(sample)
                    }
                }
            });
            if !matches!(sample.flatten(), Some(Sample::Pending)) {
                return;
            }
            thread::sleep(CAPTURE_INTERVAL);
        }
    }

    /// Prepared ancestry evidence, never a managed route or tool authority.
    /// The peer must be an actual accepted OS-private stream from the same
    /// runtime instance. Its PID cannot be supplied by a client message.
    /// Native process/image checks belong on the blocking host path; a
    /// positive sample is not sufficient for real adapter/Work admission.
    pub fn is_current_native_managed_peer(
        &self,
        witness: &ManagedTerminalCommandWitness,
        accepted: &crate::local::AcceptedAgent,
    ) -> bool {
        self.with_current_managed_command(witness, |process, _| {
            current_native_peer_matches(process, accepted)
        })
        .unwrap_or(false)
    }
}

/// Reuse the same exact captured native command and actual peer check for
/// the prepared physical host path; caller holds the existing terminal
/// generation/owner validation boundary.
pub(super) fn current_native_peer_matches(
    process: &mut TerminalProcess,
    accepted: &crate::local::AcceptedAgent,
) -> bool {
    let Some(prepared) = process.generated_resume.as_ref() else {
        return false;
    };
    let facts = &prepared.generation.facts;
    let Some(peer) = accepted.native_peer(facts.runtime_instance) else {
        return false;
    };
    let Some(native) = prepared.native_capture.as_ref() else {
        return false;
    };
    match native.matches_peer(process, &facts.args, peer) {
        PeerObservation::Matched => accepted.native_peer(facts.runtime_instance) == Some(peer),
        PeerObservation::Refused => false,
        PeerObservation::Retired => {
            // An observed native generation/image/argv loss irrevocably
            // retires this direct-command capture. Even the same PID and
            // later restored argv cannot remint its original evidence.
            process.generated_resume.as_mut().unwrap().native_capture = None;
            false
        }
    }
}
