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
    #[error("An observed installation process generation cannot be verified")]
    GenerationUnverified,
}

/// An exact observation of the actual current process image. This does not
/// inspect other processes, grant authority, or attest installed package bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct CurrentNativeSource {
    path: PathBuf,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    generation: native::Generation,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        native::observe_current_source()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        native::observe(current_source, supported_locations)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (current_source, supported_locations);
        Err(NativeSourceProcessError::UnsupportedPlatform)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "native_sources/unix.rs"]
mod native;
