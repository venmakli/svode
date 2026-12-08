//! Prepared accepting owner of a historical restart. The native source
//! observer is the same core observer used by installed-source verification;
//! the installer retains the single descriptor-bound durable writer.

use std::path::PathBuf;

use svode_core::process::native_sources::{CurrentNativeSource, observe_current_native_source};
use svode_install::{InstallError, Layout, PreparedHistoricalInheritedOrigin, RuntimeLease};

use super::Result;
use super::handoff::RestartDescriptor;

/// This owner is deliberately not enrolled in the production ingress or
/// elected serving path. Its origin and loaded image are both required.
#[allow(
    dead_code,
    reason = "prepared historical accepting owner; election follows"
)]
pub(super) struct PreparedHistoricalRestart {
    origin: PreparedHistoricalInheritedOrigin,
    loaded: CurrentNativeSource,
}

#[allow(
    dead_code,
    reason = "prepared historical accepting owner; election follows"
)]
impl PreparedHistoricalRestart {
    /// Receive the exact inherited socket before executor/worker/descendant
    /// creation. macOS cannot atomically set CLOEXEC on received rights.
    pub(super) fn from_environment(layout: &Layout) -> Result<Option<Self>> {
        let Some(descriptor) = RestartDescriptor::read()? else {
            return Ok(None);
        };
        if descriptor.inspect()?.st_mode & libc::S_IFMT != libc::S_IFSOCK {
            return Err("Invalid historical restart channel".into());
        }
        // SAFETY: the private native ingress runs before other descriptor
        // owners exist. Only the anonymous origin proof below can supply
        // the original root hold; a socket or ID alone grants nothing.
        let (id, channel) = unsafe { descriptor.take()? };
        let origin = layout.take_historical_restart_origin(&id, channel)?;
        let candidate = origin.candidate_binary().canonicalize()?;
        let loaded = observe_current_native_source().map_err(|_| source_unverified())?;
        if loaded.path() != candidate {
            return Err(source_unverified().into());
        }
        let prepared = Self { origin, loaded };
        prepared.recheck()?;
        Ok(Some(prepared))
    }

    fn recheck(&self) -> std::result::Result<(), InstallError> {
        require_loaded(&self.loaded)?;
        self.origin.recheck()?;
        require_loaded(&self.loaded)
    }

    /// The actual startup owner calls this only after successful
    /// initialization. It receives the original native open description.
    pub(super) fn finish(self) -> Result<RuntimeLease> {
        self.recheck()?;
        let Self { origin, loaded } = self;
        Ok(origin.finish_prepared(|| require_loaded(&loaded))?)
    }

    /// Only an actual known candidate startup failure reaches this path.
    /// Never execute the returned previous binary here.
    pub(super) fn cancel(self, reason: &dyn std::error::Error) -> Result<PathBuf> {
        self.recheck()?;
        let Self { origin, loaded } = self;
        Ok(origin.cancel_prepared(&reason.to_string(), || require_loaded(&loaded))?)
    }
}

fn require_loaded(expected: &CurrentNativeSource) -> std::result::Result<(), InstallError> {
    if observe_current_native_source().ok().as_ref() == Some(expected) {
        Ok(())
    } else {
        Err(source_unverified())
    }
}

fn source_unverified() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_COMPLETION_UNVERIFIED",
        "The inherited historical candidate's loaded native source is unverified",
    )
}
