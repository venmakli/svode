//! Prepared native source evidence and first-legacy receipt preparation.
//! The complete source comparator is read-only; the receipt guard uses the
//! installer transaction. Neither selects or launches a runtime, edits the
//! native package, or authorizes another writer.

use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use svode_core::process::native_sources::{CurrentNativeSource, observe_current_native_source};
use svode_install::{
    candidate_tree::{CandidateTreeObservation, CandidateTreeOwnership, compare_candidate_tree},
    release_catalog::{DesktopReleaseTarget, VerifiedDesktopReleaseCatalog},
};
use tokio::{io::AsyncReadExt, process::Command};

use crate::release_catalog::OfficialDesktopReleaseCatalogReceipt;

#[cfg(target_os = "linux")]
#[path = "installed_source/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "installed_source/macos.rs"]
mod platform;

mod legacy_guard;
pub use legacy_guard::{advance_native_legacy_receipt, prepare_native_legacy_receipt};

const NATIVE_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InstalledSourceError {
    #[error("The supported native Desktop installation source is unverified.")]
    UnverifiedSource,
    #[error("The exact native Desktop package record or integrity is unverified.")]
    UnverifiedPackage,
    #[error("The exact installed Desktop catalog contents are unverified.")]
    UnverifiedTree,
}

/// Combined sampled native source and complete catalog evidence. Private
/// construction; neither historical drain nor permission to retire/repair,
/// persist a first-transition receipt, admit or publish follows from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledCandidateObservation {
    tree: CandidateTreeObservation,
    current: CurrentNativeSource,
}

impl InstalledCandidateObservation {
    pub fn tree(&self) -> &CandidateTreeObservation {
        &self.tree
    }

    pub fn current_source(&self) -> &Path {
        self.current.path()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeRoot {
    root: PathBuf,
    ownership: CandidateTreeOwnership,
}

/// Only the independently acquired official release receipt may enter this
/// prepared path. Current native source resolution is not supplied by the
/// caller, a request, an environment variable or a development path. Actual
/// direct entrypoint/journal composition and known-live refusal remain in the
/// owning transition guard; this does not fetch a catalog or write anything.
pub async fn observe_current_installed_candidate(
    receipt: Arc<OfficialDesktopReleaseCatalogReceipt>,
) -> Result<InstalledCandidateObservation, InstalledSourceError> {
    let executor = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        NativeInstallation::current()?.observe_catalog(&executor, receipt.catalog())
    })
    .await
    .map_err(|_| InstalledSourceError::UnverifiedTree)?
}

#[derive(Debug, PartialEq, Eq)]
struct NativeInstallation {
    current: CurrentNativeSource,
    root: NativeRoot,
}

impl NativeInstallation {
    fn current() -> Result<Self, InstalledSourceError> {
        let current = current_source()?;
        let root = platform::resolve(current.path())?;
        Ok(Self { current, root })
    }

    fn require_current(&self) -> Result<(), InstalledSourceError> {
        if current_source()? != self.current || platform::resolve(self.current.path())? != self.root
        {
            return Err(InstalledSourceError::UnverifiedSource);
        }
        Ok(())
    }

    // Called on the blocking installation owner. Fresh official and exact
    // locally reopened stored catalog origins share this one comparator.
    // No async executor thread hashes the tree or waits for the Layout lock.
    fn observe_catalog(
        &self,
        executor: &tokio::runtime::Handle,
        catalog: &VerifiedDesktopReleaseCatalog,
    ) -> Result<InstalledCandidateObservation, InstalledSourceError> {
        let native =
            DesktopReleaseTarget::native().ok_or(InstalledSourceError::UnverifiedSource)?;
        if catalog.target() != native || catalog.version() != svode_install::VERSION {
            return Err(InstalledSourceError::UnverifiedPackage);
        }
        self.require_current()?;
        executor.block_on(platform::verify_package(&self.root, catalog))?;
        let compare = || {
            compare_candidate_tree(catalog, &self.root.root, self.root.ownership)
                .map_err(|_| InstalledSourceError::UnverifiedTree)
        };
        let tree = compare()?;
        executor.block_on(platform::verify_package(&self.root, catalog))?;
        if compare()? != tree {
            return Err(InstalledSourceError::UnverifiedSource);
        }
        self.require_current()?;
        Ok(InstalledCandidateObservation {
            tree,
            current: self.current.clone(),
        })
    }
}

fn current_source() -> Result<CurrentNativeSource, InstalledSourceError> {
    observe_current_native_source().map_err(|_| InstalledSourceError::UnverifiedSource)
}

/// Both native installation resolution and account-local Layout use the
/// actual effective account home, not HOME or a QA/config override. The
/// current executable may run from the system Applications directory or the
/// documented ordinary account-local Applications installation.
fn effective_home() -> Result<PathBuf, InstalledSourceError> {
    let error = InstalledSourceError::UnverifiedSource;
    // SAFETY: geteuid takes no pointer arguments.
    let uid = unsafe { libc::geteuid() };
    let mut info = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0u8; 64 * 1024];
    // SAFETY: writable info/result and bounded buffer for account lookup.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            info.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result != info.as_mut_ptr() {
        return Err(error);
    }
    // SAFETY: getpwuid_r success with the exact returned record pointer.
    let info = unsafe { info.assume_init() };
    if info.pw_uid != uid || info.pw_dir.is_null() {
        return Err(error);
    }
    let offset = (info.pw_dir as usize)
        .checked_sub(buffer.as_ptr() as usize)
        .ok_or(error)?;
    let bytes = buffer.get(offset..).ok_or(error)?;
    let end = bytes.iter().position(|byte| *byte == 0).ok_or(error)?;
    let home = PathBuf::from(OsStr::from_bytes(&bytes[..end]));
    if !home.is_absolute() || home == Path::new("/") {
        return Err(error);
    }
    Ok(home)
}

fn check_binary_location(
    target: DesktopReleaseTarget,
    root: &Path,
    executable: &Path,
) -> Result<(), InstalledSourceError> {
    if !executable
        .strip_prefix(root)
        .is_ok_and(|relative| target.is_installed_binary(relative))
        || std::fs::canonicalize(root).ok().as_deref() != Some(root)
        || std::fs::canonicalize(executable).ok().as_deref() != Some(executable)
    {
        return Err(InstalledSourceError::UnverifiedSource);
    }
    Ok(())
}

/// Read only a fixed system tool, with closed arguments in the platform
/// owner. Bound output and elapsed time; deny environment overrides such as
/// package-manager root/config and loader settings. No raw process output,
/// unrelated status records or source details in diagnostics.
async fn native_output(
    executable: &str,
    args: &[&OsStr],
    limit: usize,
) -> Result<Vec<u8>, InstalledSourceError> {
    use std::os::unix::fs::MetadataExt;
    let path = Path::new(executable);
    let error = InstalledSourceError::UnverifiedPackage;
    let metadata = std::fs::symlink_metadata(path).map_err(|_| error)?;
    if std::fs::canonicalize(path).ok().as_deref() != Some(path)
        || !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o7022 != 0
    {
        return Err(error);
    }
    let mut child = Command::new(path)
        .args(args)
        .env_clear()
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| error)?;
    tokio::time::timeout(NATIVE_COMMAND_TIMEOUT, async {
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .ok_or(error)?
            .take(limit as u64 + 1)
            .read_to_end(&mut output)
            .await
            .map_err(|_| error)?;
        if output.len() > limit || !child.wait().await.map_err(|_| error)?.success() {
            return Err(error);
        }
        Ok(output)
    })
    .await
    .map_err(|_| error)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_development_binary_is_not_a_native_installed_source() {
        let current = current_source().unwrap();
        assert_eq!(
            platform::resolve(current.path()),
            Err(InstalledSourceError::UnverifiedSource)
        );
    }
}
