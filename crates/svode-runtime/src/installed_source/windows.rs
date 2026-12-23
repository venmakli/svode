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
    Ok(NativeRoot {
        root,
        package: std::sync::Arc::new(observed),
    })
}

pub(super) fn recheck(root: &NativeRoot, executable: &Path) -> Result<(), InstalledSourceError> {
    if executable.parent() != Some(&root.root)
        || std::fs::canonicalize(executable).ok().as_deref() != Some(executable)
    {
        return Err(InstalledSourceError::UnverifiedSource);
    }
    root.package
        .recheck_registered()
        .map_err(|_| InstalledSourceError::UnverifiedPackage)
}
