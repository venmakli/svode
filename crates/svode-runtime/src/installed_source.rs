//! Prepared native source evidence for the first legacy transition. This
//! module does not select/launch a runtime, fetch a catalog, edit package
//! state, retire old paths, or authorize another writer.

use std::{
    ffi::OsStr,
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
    let catalog = receipt.catalog();
    let native = DesktopReleaseTarget::native().ok_or(InstalledSourceError::UnverifiedSource)?;
    if catalog.target() != native || catalog.version() != svode_install::VERSION {
        return Err(InstalledSourceError::UnverifiedPackage);
    }
    let current = current_source()?;
    let root = platform::resolve(current.path())?;
    platform::verify_package(&root, catalog).await?;
    let tree = compare(receipt.clone(), root.clone()).await?;
    platform::verify_package(&root, catalog).await?;
    // Re-read the tree/physical source around native package verification.
    // A same-content replacement is not the same installation source.
    if compare(receipt, root.clone()).await? != tree
        || platform::resolve(current.path())? != root
        || current_source()? != current
    {
        return Err(InstalledSourceError::UnverifiedSource);
    }
    Ok(InstalledCandidateObservation { tree, current })
}

fn current_source() -> Result<CurrentNativeSource, InstalledSourceError> {
    observe_current_native_source().map_err(|_| InstalledSourceError::UnverifiedSource)
}

async fn compare(
    receipt: Arc<OfficialDesktopReleaseCatalogReceipt>,
    root: NativeRoot,
) -> Result<CandidateTreeObservation, InstalledSourceError> {
    // Complete native artifacts are large; hash them off the async executor.
    tokio::task::spawn_blocking(move || {
        compare_candidate_tree(receipt.catalog(), &root.root, root.ownership)
    })
    .await
    .map_err(|_| InstalledSourceError::UnverifiedTree)?
    .map_err(|_| InstalledSourceError::UnverifiedTree)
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
