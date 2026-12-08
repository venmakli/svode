//! Native package/source observations for ordinary installed runtime selection.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use svode_core::process::native_sources::{CurrentNativeSource, observe_current_native_source};
use tokio::{io::AsyncReadExt, process::Command};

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeRoot {
    root: PathBuf,
    owner_uid: u32,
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
}

/// The exact native Desktop runtime image observed across the package
/// check. This is source evidence, not legacy retirement or serving proof.
pub(crate) struct VerifiedDesktopSource {
    installation: NativeInstallation,
    binaries: PathBuf,
    payload: PathBuf,
    image: String,
}

impl VerifiedDesktopSource {
    pub(crate) fn prepare(
        self,
        layout: &svode_install::Layout,
    ) -> Result<PathBuf, svode_install::InstallError> {
        self.installation.require_current().map_err(|error| {
            svode_install::InstallError::new("INSTALL_SOURCE_UNVERIFIED", error.to_string())
        })?;
        svode_install::prepare_immutable_desktop_ownership(
            layout,
            &svode_install::DesktopRuntime {
                binaries: &self.binaries,
                payload: &self.payload,
                version: svode_install::VERSION,
            },
            &self.image,
        )?;
        svode_install::select_installed_server(layout)
    }
}

/// Verify the actual installed Desktop source, not an arbitrary sidecar,
/// resource path, or invocation build. The installer rechecks these exact
/// image bytes under its existing transaction before preparing a generation.
pub(crate) async fn observe_current_installed_desktop()
-> Result<VerifiedDesktopSource, InstalledSourceError> {
    let installation = NativeInstallation::current()?;
    if installation.current.path().file_name() != Some(OsStr::new("svode-desktop")) {
        return Err(InstalledSourceError::UnverifiedSource);
    }
    let binaries = installation.root.root.join(platform::BINARIES);
    let payload = installation.root.root.join(platform::RUNTIME_PAYLOAD);
    let image = image_digest(&binaries, &payload).await?;
    platform::verify_declared_package(&installation.root, svode_install::VERSION).await?;
    if image_digest(&binaries, &payload).await? != image {
        return Err(InstalledSourceError::UnverifiedPackage);
    }
    installation.require_current()?;
    Ok(VerifiedDesktopSource {
        installation,
        binaries,
        payload,
        image,
    })
}

async fn image_digest(binaries: &Path, payload: &Path) -> Result<String, InstalledSourceError> {
    let binaries = binaries.to_owned();
    let payload = payload.to_owned();
    tokio::task::spawn_blocking(move || {
        svode_install::DesktopRuntime {
            binaries: &binaries,
            payload: &payload,
            version: svode_install::VERSION,
        }
        .immutable_image_sha256()
    })
    .await
    .map_err(|_| InstalledSourceError::UnverifiedPackage)?
    .map_err(|_| InstalledSourceError::UnverifiedPackage)
}

fn current_source() -> Result<CurrentNativeSource, InstalledSourceError> {
    observe_current_native_source().map_err(|_| InstalledSourceError::UnverifiedSource)
}

fn check_binary_location(
    binary_directory: &str,
    root: &Path,
    executable: &Path,
) -> Result<(), InstalledSourceError> {
    if !executable.strip_prefix(root).is_ok_and(|relative| {
        relative.parent() == Some(Path::new(binary_directory))
            && relative
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    svode_install::RUNTIME_BINARIES.contains(&name)
                        || matches!(name, "svode-desktop" | "svode-speech")
                })
    }) || std::fs::canonicalize(root).ok().as_deref() != Some(root)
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

    #[tokio::test]
    async fn actual_development_binary_cannot_authorize_desktop_image_preparation() {
        assert!(matches!(
            observe_current_installed_desktop().await,
            Err(InstalledSourceError::UnverifiedSource)
        ));
    }

    #[test]
    fn actual_development_binary_is_not_a_native_installed_source() {
        let current = current_source().unwrap();
        assert_eq!(
            platform::resolve(current.path()),
            Err(InstalledSourceError::UnverifiedSource)
        );
    }
}
