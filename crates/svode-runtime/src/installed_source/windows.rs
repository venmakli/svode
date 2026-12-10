//! Windows native installed Desktop source resolution, delegating to the
//! single `svode_install::windows_installed::DesktopPackageObservation` owner.

use super::*;
use svode_install::windows_installed::DesktopPackageObservation;

pub(super) const BINARIES: &str = "";
pub(super) const RUNTIME_PAYLOAD: &str = svode_install::PAYLOAD;

pub(super) fn resolve(executable: &Path) -> Result<NativeRoot, InstalledSourceError> {
    let error = InstalledSourceError::UnverifiedSource;
    let root = executable.parent().ok_or(error)?;
    let observed = DesktopPackageObservation::verify_registered_root(root).map_err(|_| error)?;
    let root = observed.root().to_owned();
    if executable.parent() != Some(root.as_path())
        || std::fs::canonicalize(executable).ok().as_deref() != Some(executable)
    {
        return Err(error);
    }
    Ok(NativeRoot { root })
}

pub(super) async fn verify_declared_package(
    root: &NativeRoot,
    version: &str,
) -> Result<(), InstalledSourceError> {
    if version != svode_install::VERSION {
        return Err(InstalledSourceError::UnverifiedPackage);
    }
    let root = root.root.clone();
    tokio::task::spawn_blocking(move || DesktopPackageObservation::verify_registered_root(&root))
        .await
        .map_err(|_| InstalledSourceError::UnverifiedPackage)?
        .map_err(|_| InstalledSourceError::UnverifiedPackage)?;
    Ok(())
}
