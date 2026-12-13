//! Negative observation of known installed-source occupants, not a process
//! tree owner. A pathname snapshot alone cannot establish historical drain
//! or the absence of detached descendants.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NativeSourceProcessError {
    #[error("A verified native installation process observation is unavailable on this platform")]
    UnsupportedPlatform,
    #[error("The supported installation executable scope is unverified")]
    UnverifiedScope,
    #[error("The current observing installation executable generation is unverified")]
    CurrentImageUnverified,
    #[error("Another process from a supported installation source is live")]
    KnownLiveSource,
    /// The account scan was complete and the only unresolved observations
    /// were repeatable procfs denials for stable, live same-account processes.
    /// This is still a refusal, never evidence of a retired source.
    #[cfg(target_os = "linux")]
    #[error("The kernel denied access to an executable during installation process observation")]
    ExecutableAccessDenied,
    #[error("An observed installation process generation cannot be verified")]
    GenerationUnverified,
}

/// An exact observation of the actual current process image. This does not
/// inspect other processes, grant authority, or attest installed package bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct CurrentNativeSource {
    path: PathBuf,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    generation: native::Generation,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    identity: native::FileIdentity,
}

impl CurrentNativeSource {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl std::fmt::Debug for CurrentNativeSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CurrentNativeSource")
            .finish_non_exhaustive()
    }
}

/// Derive the current executable from the native live-process observer, not
/// argv, environment or a caller path. Re-observe around installed-source
/// checks and compare the exact observations; they must agree.
pub fn observe_current_native_source() -> Result<CurrentNativeSource, NativeSourceProcessError> {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        native::observe_current_source()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Err(NativeSourceProcessError::UnsupportedPlatform)
    }
}

/// A scoped negative observation, never proof of whole-installation drain,
/// reboot eligibility, retirement continuity or admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoObservedLiveSource {
    _private: (),
}

/// Observe only the local OS account and exact supported executable locations
/// supplied by the trusted in-process installation owner after its source
/// check. These are canonical native source paths, including any recognized
/// retired locations; no caller/wire paths or PIDs, no descendant inference,
/// no process control. The current caller is excluded only after verifying
/// its own actual loaded image against the exact current physical source.
/// The final installation guard must re-observe around its own proof.
///
/// Even success is only a sampled negative observation of this scope; do not
/// turn it into an authorization or a durable cessation receipt.
pub fn observe_known_live_sources(
    current_source: &Path,
    supported_locations: &[PathBuf],
) -> Result<NoObservedLiveSource, NativeSourceProcessError> {
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    {
        native::observe(current_source, supported_locations, None)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (current_source, supported_locations);
        Err(NativeSourceProcessError::UnsupportedPlatform)
    }
}

/// First opening from the exact current native Desktop client can have
/// one legitimate live installed source: the direct parent which actually
/// launched this selected server. The accepting host supplies its retained
/// package-derived source and native parent observation. This repeats those
/// facts around the same negative scan; no pathname or arbitrary PID
/// exclusion is possible and no serving authority follows from success.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn observe_known_live_sources_with_target_parent(
    current_source: &Path,
    supported_locations: &[PathBuf],
    parent: &NativeProcessObservation,
    source: &NativeExecutableSource,
) -> Result<NoObservedLiveSource, NativeSourceProcessError> {
    native::observe(current_source, supported_locations, Some((parent, source)))
}

/// A sampled, same-account native process generation and relationship.
/// Non-persistable; PID equality or an embedded process name is not evidence.
/// The accepting host must derive PIDs from its own native handles.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Clone, PartialEq, Eq)]
pub struct NativeProcessObservation(native::ProcessObservation);

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl NativeProcessObservation {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn pid(&self) -> libc::pid_t {
        self.0.generation.pid
    }

    #[cfg(windows)]
    pub fn pid(&self) -> u32 {
        self.0.generation.pid
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn process_group(&self) -> libc::pid_t {
        self.0.group
    }

    /// An exact repeat of the native process, including its relationship.
    pub fn is_current(&self) -> bool {
        observe_same_account_process(self.pid()).as_ref() == Some(self)
    }

    /// Sample exit across a blocking check of an already observed peer.
    /// A failed identity check is not an exit. This says nothing about the
    /// peer's descendants, ownership leases, or permission to start work.
    pub fn exit_probe(&self) -> impl Fn() -> bool + '_ {
        native::exit_probe(&self.0)
    }

    pub fn is_direct_child_of(&self, parent: &Self) -> bool {
        native::direct_parent(&self.0, &parent.0)
            && parent.is_current()
            && self.is_current()
            && parent.is_current()
    }

    /// Re-observe a bounded chain of native parent relations, ending at the
    /// exact previously observed ancestor (or the same process). Unknown,
    /// reparented, dead, different-account and reused generations refuse.
    /// This is sampled evidence, not a process-scope drain or tool authority.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn has_current_ancestor(&self, ancestor: &Self) -> bool {
        native::recheck_ancestry(self, ancestor)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn observe_same_account_process(pid: libc::pid_t) -> Option<NativeProcessObservation> {
    native::observe_same_account_process(pid)
}

#[cfg(windows)]
pub fn observe_same_account_process(pid: u32) -> Option<NativeProcessObservation> {
    native::observe_same_account_process(pid)
}

#[cfg(windows)]
pub fn observe_current_parent_pid() -> Option<u32> {
    native::current_parent_pid()
}

/// Exact canonical, regular native executable source selected by the
/// trusted host before launch. Scripts/wrappers are not equivalent to the
/// actual loaded executable; no source is inferred from process names.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Clone, PartialEq, Eq)]
pub struct NativeExecutableSource {
    path: PathBuf,
    identity: native::FileIdentity,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl NativeExecutableSource {
    pub fn observe(path: &Path) -> Option<Self> {
        native::observe_executable_source(path)
    }

    /// The image actually loaded by an already observed owned child.
    /// Unlike direct invocation evidence, this does not select a launch
    /// source or attest the invocation (a wrapper may be the root).
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn observe_loaded(process: &NativeProcessObservation) -> Option<Self> {
        native::observe_loaded_executable(process)
    }

    /// Recheck the same live generation and its actual native image against
    /// the originally observed source, not just a pathname on disk.
    pub fn matches_loaded(&self, process: &NativeProcessObservation) -> bool {
        native::matches_loaded(self, process)
    }

    /// The exact native argv of the current selected image (including its
    /// canonical absolute program as argv[0]). Never returns observed args
    /// or environment to a caller. Changed, missing and oversized data
    /// refuse; this is only sampled process evidence.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn matches_current_argv(
        &self,
        process: &NativeProcessObservation,
        args: &[String],
    ) -> bool {
        native::matches_invocation(self, process, args, None)
    }

    /// At the initial capture require the same exact argv/image and the
    /// actual physical working directory selected before the command write.
    /// Later cwd changes are not used to infer a different accepted source.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn matches_initial_invocation(
        &self,
        process: &NativeProcessObservation,
        args: &[String],
        cwd: &NativeWorkingDirectory,
    ) -> bool {
        native::matches_invocation(self, process, args, Some(cwd))
    }
}

/// Non-persistable physical observation of a canonical selected directory
/// for the same initial native command, not a ProjectLease or a new hold.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Clone, PartialEq, Eq)]
pub struct NativeWorkingDirectory {
    path: PathBuf,
    identity: native::DirectoryIdentity,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl NativeWorkingDirectory {
    pub fn observe(path: &Path) -> Option<Self> {
        native::observe_working_directory(path)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "native_sources/unix.rs"]
mod native;
#[cfg(windows)]
#[path = "native_sources/windows.rs"]
mod native;
