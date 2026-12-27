//! Native package/source observations for ordinary installed runtime selection.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::{process::Stdio, time::Duration};

use crate::local::FirstOpenMode;
use svode_core::process::native_sources::{
    CurrentNativeSource, NativeExecutableSource, NativeProcessObservation,
    NativeSourceProcessError, NoObservedLiveSource, observe_current_native_source,
    observe_same_account_process,
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use tokio::{io::AsyncReadExt, process::Command};

#[cfg(target_os = "linux")]
#[path = "installed_source/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "installed_source/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "installed_source/windows.rs"]
mod platform;

#[cfg(any(target_os = "macos", target_os = "linux"))]
const NATIVE_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(unix)]
const DESKTOP_EXECUTABLE: &str = "svode-desktop";
#[cfg(windows)]
const DESKTOP_EXECUTABLE: &str = "svode-desktop.exe";

#[cfg(unix)]
const SERVER_EXECUTABLE: &str = svode_install::SERVER_BINARY;
#[cfg(windows)]
const SERVER_EXECUTABLE: &str = "svode-server.exe";

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InstalledSourceError {
    #[error("The supported native Desktop installation source is unverified.")]
    UnverifiedSource,
    #[error("The exact native Desktop package record or integrity is unverified.")]
    UnverifiedPackage,
    #[cfg(unix)]
    #[error("The exact installed standalone server source could not be verified.")]
    UnverifiedStandalone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeRoot {
    #[cfg(windows)]
    package: std::sync::Arc<svode_install::windows_installed::DesktopPackageObservation>,
    root: PathBuf,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    owner_uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeInstallation {
    current: CurrentNativeSource,
    root: NativeRoot,
}

impl NativeRoot {
    fn recheck(&self, executable: &Path) -> Result<(), InstalledSourceError> {
        #[cfg(windows)]
        return platform::recheck(self, executable);
        #[cfg(unix)]
        if platform::resolve(executable)? == *self {
            Ok(())
        } else {
            Err(InstalledSourceError::UnverifiedSource)
        }
    }

    async fn package_image(
        &self,
        binaries: &Path,
        payload: &Path,
    ) -> Result<String, InstalledSourceError> {
        #[cfg(windows)]
        {
            if binaries != self.root || payload != self.root.join(platform::RUNTIME_PAYLOAD) {
                return Err(InstalledSourceError::UnverifiedSource);
            }
            self.package
                .recheck_registered()
                .map_err(|_| InstalledSourceError::UnverifiedPackage)?;
            Ok(self.package.image_sha256().to_owned())
        }
        #[cfg(unix)]
        {
            let image = image_digest(binaries, payload).await?;
            platform::verify_declared_package(self, svode_install::VERSION).await?;
            if image_digest(binaries, payload).await? != image {
                return Err(InstalledSourceError::UnverifiedPackage);
            }
            Ok(image)
        }
    }
}

impl NativeInstallation {
    fn current() -> Result<Self, InstalledSourceError> {
        let current = current_source()?;
        let root = platform::resolve(current.path())?;
        Ok(Self { current, root })
    }

    fn require_current(&self) -> Result<(), InstalledSourceError> {
        self.root.recheck(self.current.path())?;
        if current_source()? != self.current {
            return Err(InstalledSourceError::UnverifiedSource);
        }
        Ok(())
    }
}

/// The exact native Desktop runtime image observed across the package
/// check. This is source evidence, not legacy retirement or serving proof.
#[derive(Clone)]
pub(crate) struct VerifiedDesktopSource {
    installation: NativeInstallation,
    binaries: PathBuf,
    payload: PathBuf,
    image: String,
}

impl VerifiedDesktopSource {
    pub(crate) fn prepare(
        &self,
        layout: &svode_install::Layout,
        first_open: bool,
    ) -> Result<
        (
            PathBuf,
            Option<String>,
            Option<svode_install::WaitingDesktop>,
        ),
        svode_install::InstallError,
    > {
        self.installation.require_current().map_err(|error| {
            svode_install::InstallError::new("INSTALL_SOURCE_UNVERIFIED", error.to_string())
        })?;
        let runtime = svode_install::DesktopRuntime {
            binaries: &self.binaries,
            payload: &self.payload,
            version: svode_install::VERSION,
        };
        let (server, ownership) = svode_install::prepare_immutable_desktop_server(
            layout,
            &runtime,
            &self.image,
            first_open,
        )?;
        Ok((
            server,
            ownership.replaced_version(runtime.version),
            match ownership {
                svode_install::Ownership::Pending { update, .. } => Some(update),
                _ => None,
            },
        ))
    }
}

/// Verify the actual installed Desktop source, not an arbitrary sidecar,
/// resource path, or invocation build. The installer rechecks these exact
/// image bytes under its existing transaction before preparing a generation.
pub(crate) async fn observe_current_installed_desktop()
-> Result<VerifiedDesktopSource, InstalledSourceError> {
    observe_current_installed_component(DESKTOP_EXECUTABLE).await
}

/// A Debian package companion can request a launch, but only the selected
/// immutable generation may serve an installed account.
#[cfg(target_os = "linux")]
pub async fn select_packaged_linux_server(
    executable: &Path,
) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    use svode_core::runtime::device;

    let package_server = Path::new("/")
        .join(platform::BINARIES)
        .join(SERVER_EXECUTABLE);
    let image = executable.as_os_str().as_encoded_bytes();
    let packaged = package_server.as_os_str().as_encoded_bytes();
    if image != packaged && image.strip_suffix(b" (deleted)") != Some(packaged) {
        return Ok(None);
    }
    let config = device::config_dir().ok_or(InstalledSourceError::UnverifiedSource)?;
    if config.file_name() != Some(OsStr::new(device::PRODUCT_IDENTIFIER)) {
        return Ok(None);
    }
    let home = svode_install::effective_home()?;
    let layout = svode_install::Layout::user()?;
    if device::installed_config_dir(&home).as_ref() != Some(&config)
        || layout.root() != home.join(".svode")
    {
        return Err(InstalledSourceError::UnverifiedSource.into());
    }
    let source = observe_current_installed_component(SERVER_EXECUTABLE).await?;
    let selected = svode_install::select_installed_server(&layout)?;
    source.installation.require_current()?;
    Ok(Some(selected))
}

async fn observe_current_installed_component(
    executable: &str,
) -> Result<VerifiedDesktopSource, InstalledSourceError> {
    let installation = NativeInstallation::current()?;
    #[cfg(unix)]
    let name_matches = installation.current.path().file_name() == Some(OsStr::new(executable));
    #[cfg(windows)]
    let name_matches = installation
        .current
        .path()
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(executable));
    if !name_matches {
        return Err(InstalledSourceError::UnverifiedSource);
    }
    let binaries = if platform::BINARIES.is_empty() {
        installation.root.root.clone()
    } else {
        installation.root.root.join(platform::BINARIES)
    };
    let payload = installation.root.root.join(platform::RUNTIME_PAYLOAD);
    let image = installation.root.package_image(&binaries, &payload).await?;
    installation.require_current()?;
    Ok(VerifiedDesktopSource {
        installation,
        binaries,
        payload,
        image,
    })
}

/// Non-persisted admission proof of the actual installed server image.
/// This narrows the existing install/runtime lease to first admission;
/// it is never a legacy retirement receipt or a subsequent launch flag.
pub(crate) struct InstalledFirstOpen {
    layout: svode_install::Layout,
    lease: svode_install::RuntimeLease,
    current: CurrentNativeSource,
    origin: FirstOpenOrigin,
    binaries: PathBuf,
    image: String,
    config: PathBuf,
    scan: FirstOpenScan,
}

enum FirstOpenOrigin {
    Desktop {
        root: NativeRoot,
        payload: PathBuf,
    },
    #[cfg(unix)]
    Standalone,
}

/// Bound to the held installation lease for this invocation only. The
/// controlled transition never accepts an unreadable process image.
enum FirstOpenScan {
    Strict,
    Fresh(Option<(NativeProcessObservation, NativeExecutableSource)>),
}

impl FirstOpenScan {
    fn check(
        &self,
        observation: Result<NoObservedLiveSource, NativeSourceProcessError>,
    ) -> Result<(), NativeSourceProcessError> {
        match (self, observation) {
            (_, Ok(_)) => Ok(()),
            #[cfg(target_os = "linux")]
            (Self::Fresh(_), Err(NativeSourceProcessError::ExecutableAccessDenied)) => Ok(()),
            (_, Err(error)) => Err(error),
        }
    }
}

impl InstalledFirstOpen {
    pub(crate) async fn acquire(mode: FirstOpenMode) -> Result<Self, Box<dyn std::error::Error>> {
        use svode_core::runtime::device;
        svode_install::guard_effective_account_ingress()?;
        let home = svode_install::effective_home()?;
        let config = device::installed_config_dir(&home)
            .filter(|path| Some(path) == device::config_dir().as_ref())
            .ok_or(InstalledSourceError::UnverifiedSource)?;
        let layout = svode_install::Layout::user()?;
        if layout.root() != home.join(".svode") {
            return Err(InstalledSourceError::UnverifiedSource.into());
        }
        let current = current_source()?;
        #[cfg(unix)]
        if matches!(mode, FirstOpenMode::FreshStandalone) {
            let (lease, image) = layout.acquire_standalone_first_open_lease(current.path())?;
            let binaries = current
                .path()
                .parent()
                .ok_or(InstalledSourceError::UnverifiedStandalone)?
                .to_owned();
            return Self {
                layout,
                lease,
                current,
                origin: FirstOpenOrigin::Standalone,
                binaries,
                image,
                config,
                // This server is the bootstrap caller. There is no
                // installed Desktop parent to exempt from the scan.
                scan: FirstOpenScan::Fresh(None),
            }
            .check_initial_source();
        }
        let selected = svode_install::select_installed_server(&layout)?;
        #[cfg(unix)]
        let current_matches = current.path() == selected;
        #[cfg(windows)]
        let current_matches =
            std::fs::canonicalize(&selected).ok().as_deref() == Some(current.path());
        if !current_matches {
            return Err(InstalledSourceError::UnverifiedSource.into());
        }
        let binaries = layout
            .active()
            .and_then(|runtime| runtime.record.binaries)
            .ok_or(InstalledSourceError::UnverifiedSource)?;
        let origin = platform::resolve(&binaries.join(DESKTOP_EXECUTABLE))?;
        let expected_binaries = if platform::BINARIES.is_empty() {
            origin.root.clone()
        } else {
            origin.root.join(platform::BINARIES)
        };
        if binaries != expected_binaries {
            return Err(InstalledSourceError::UnverifiedSource.into());
        }
        let payload = origin.root.join(platform::RUNTIME_PAYLOAD);
        let image = origin.package_image(&binaries, &payload).await?;
        if current_source()? != current {
            return Err(InstalledSourceError::UnverifiedPackage.into());
        }
        let lease = layout.acquire_first_open_lease(current.path(), &binaries, &image)?;
        let scan = if matches!(mode, FirstOpenMode::Fresh) {
            // Only this actual direct caller can be the target client.
            // A stale loaded image at its old path is not an exemption.
            let source = NativeExecutableSource::observe(&binaries.join(DESKTOP_EXECUTABLE))
                .ok_or(InstalledSourceError::UnverifiedSource)?;
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let observed = {
                // SAFETY: actual native relationship, never a caller PID.
                let (pid, ppid) = unsafe { (libc::getpid(), libc::getppid()) };
                observe_same_account_process(pid).zip(observe_same_account_process(ppid))
            };
            #[cfg(windows)]
            let observed = {
                let pid = std::process::id();
                let ppid = svode_core::process::native_sources::observe_current_parent_pid();
                ppid.and_then(|ppid| {
                    observe_same_account_process(pid).zip(observe_same_account_process(ppid))
                })
            };
            let parent = observed
                .filter(|(child, parent)| {
                    child.is_direct_child_of(parent) && source.matches_loaded(parent)
                })
                .map(|(_, parent)| (parent, source));
            FirstOpenScan::Fresh(parent)
        } else {
            FirstOpenScan::Strict
        };
        Self {
            layout,
            lease,
            current,
            origin: FirstOpenOrigin::Desktop {
                root: origin,
                payload,
            },
            binaries,
            image,
            config,
            scan,
        }
        .check_initial_source()
    }

    fn check_initial_source(self) -> Result<Self, Box<dyn std::error::Error>> {
        // On Linux the fresh caller first verifies absence of both native
        // scopes, then scans under this same lease before creating anything.
        #[cfg(target_os = "linux")]
        if matches!(self.scan, FirstOpenScan::Fresh(_)) {
            return Ok(self);
        }
        self.require_no_known_live_source()?;
        Ok(self)
    }

    pub(crate) fn config(&self) -> &Path {
        &self.config
    }

    pub(crate) fn begin_fresh_publication(
        &self,
    ) -> Result<svode_install::InstallationTransaction, Box<dyn std::error::Error>> {
        let transaction = self.layout.try_first_open_transaction(&self.lease)?;
        self.recheck()?;
        Ok(transaction)
    }

    pub(crate) fn recheck(&self) -> Result<(), Box<dyn std::error::Error>> {
        let home = svode_install::effective_home()?;
        if current_source()? != self.current
            || self.layout.root() != home.join(".svode")
            || svode_core::runtime::device::installed_config_dir(&home).as_ref()
                != Some(&self.config)
            || svode_core::runtime::device::config_dir().as_ref() != Some(&self.config)
        {
            return Err(InstalledSourceError::UnverifiedSource.into());
        }
        match &self.origin {
            FirstOpenOrigin::Desktop { root, .. } => {
                root.recheck(&self.binaries.join(DESKTOP_EXECUTABLE))?;
                self.layout.verify_first_open_lease(
                    &self.lease,
                    self.current.path(),
                    &self.binaries,
                    &self.image,
                )?;
            }
            #[cfg(unix)]
            FirstOpenOrigin::Standalone => {
                if self
                    .layout
                    .verify_standalone_first_open_lease(&self.lease, self.current.path())?
                    != self.image
                {
                    return Err(InstalledSourceError::UnverifiedStandalone.into());
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn recheck_native_package(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.recheck()?;
        match &self.origin {
            FirstOpenOrigin::Desktop { root, payload } => {
                if root.package_image(&self.binaries, payload).await? != self.image {
                    return Err(InstalledSourceError::UnverifiedPackage.into());
                }
                self.recheck()
            }
            #[cfg(unix)]
            FirstOpenOrigin::Standalone => Ok(()),
        }
    }

    /// A negative sample of known installed paths supplements the user's
    /// separately checked offline retirement. It never proves historical
    /// drain or the absence of an arbitrary uninstalled legacy image.
    pub(crate) fn require_no_known_live_source(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.recheck()?;
        require_no_known_live_source(
            &self.layout,
            &self.binaries,
            self.current.path(),
            &self.scan,
        )?;
        self.recheck()
    }
}

fn require_no_known_live_source(
    layout: &svode_install::Layout,
    binaries: &Path,
    current: &Path,
    scan: &FirstOpenScan,
) -> Result<(), Box<dyn std::error::Error>> {
    use svode_core::process::native_sources::{
        observe_known_live_sources, observe_known_live_sources_with_target_parent,
    };
    #[cfg(unix)]
    let names: Vec<String> = svode_install::RUNTIME_BINARIES
        .into_iter()
        .chain([
            "svode-desktop",
            "svode-speech",
            svode_install::LEGACY_SERVER_BINARY,
        ])
        .map(str::to_owned)
        .collect();
    #[cfg(windows)]
    let names: Vec<String> = svode_install::RUNTIME_BINARIES
        .into_iter()
        .chain(["svode-desktop", "svode-speech"])
        .map(|name| format!("{name}.exe"))
        .collect();
    let mut bins = vec![binaries.to_owned(), layout.root().join("bin")];
    #[cfg(target_os = "macos")]
    {
        bins.push(PathBuf::from("/Applications/Svode.app/Contents/MacOS"));
        bins.push(svode_install::effective_home()?.join("Applications/Svode.app/Contents/MacOS"));
    }
    #[cfg(target_os = "linux")]
    bins.push(PathBuf::from("/usr/bin"));
    #[cfg(windows)]
    if let Some(local_app_data) = dirs::data_local_dir() {
        bins.push(local_app_data.join("Svode"));
    }
    // Known retained generations are in the bounded installation
    // scope, not user-supplied paths. Refuse any uncertain directory.
    let mut generations = 0;
    let entries = match std::fs::read_dir(layout.root().join("runtimes")) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    for entry in entries.into_iter().flatten() {
        let entry = entry?;
        generations += 1;
        let path = entry.path();
        #[cfg(unix)]
        let canonical_matches = path.canonicalize()? == path;
        #[cfg(windows)]
        let canonical_matches = {
            let canonical = path.canonicalize()?;
            canonical == path
                || svode_core::system_path::user_facing_path(&canonical)
                    == svode_core::system_path::user_facing_path(&path)
        };
        if generations > 128 || !entry.file_type()?.is_dir() || !canonical_matches {
            return Err(InstalledSourceError::UnverifiedSource.into());
        }
        bins.push(path.join("bin"));
    }
    let locations: Vec<_> = bins
        .iter()
        .flat_map(|bin| names.iter().map(move |name| bin.join(name)))
        .collect();
    let observation = if let FirstOpenScan::Fresh(Some((parent, source))) = scan {
        observe_known_live_sources_with_target_parent(current, &locations, parent, source)
    } else {
        observe_known_live_sources(current, &locations)
    };
    scan.check(observation)?;
    Ok(())
}

/// The maintainer can prepare the immutable candidate directly from the
/// installed package's actual server executable, without running Desktop.
/// This is separate from first anchor creation; it never retires a legacy
/// installation, changes config or starts a service.
pub(crate) async fn prepare_controlled_generation(
    config: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    use svode_core::runtime::device;
    let home = svode_install::effective_home()?;
    let layout = svode_install::Layout::user()?;
    if layout.root() != home.join(".svode")
        || device::installed_config_dir(&home).as_deref() != Some(config)
        || device::config_dir().as_deref() != Some(config)
    {
        return Err(InstalledSourceError::UnverifiedSource.into());
    }
    let source = observe_current_installed_component(SERVER_EXECUTABLE).await?;
    require_no_known_live_source(
        &layout,
        &source.binaries,
        source.installation.current.path(),
        &FirstOpenScan::Strict,
    )?;
    source.prepare(&layout, true)?;
    source.installation.require_current()?;
    require_no_known_live_source(
        &layout,
        &source.binaries,
        source.installation.current.path(),
        &FirstOpenScan::Strict,
    )?;
    svode_install::select_installed_server(&layout)?;
    Ok(())
}

#[cfg(unix)]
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

#[cfg(any(target_os = "macos", target_os = "linux"))]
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
#[cfg(any(target_os = "macos", target_os = "linux"))]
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

    #[cfg(target_os = "linux")]
    #[test]
    fn only_fresh_linux_first_open_tolerates_isolated_executable_denial() {
        use NativeSourceProcessError::*;
        let fresh = FirstOpenScan::Fresh(None);
        let strict = FirstOpenScan::Strict;
        assert_eq!(fresh.check(Err(ExecutableAccessDenied)), Ok(()));
        assert_eq!(
            strict.check(Err(ExecutableAccessDenied)),
            Err(ExecutableAccessDenied)
        );
        for error in [
            GenerationUnverified,
            CurrentImageUnverified,
            KnownLiveSource,
            UnverifiedScope,
            UnsupportedPlatform,
        ] {
            assert_eq!(fresh.check(Err(error)), Err(error));
            assert_eq!(strict.check(Err(error)), Err(error));
        }
    }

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
