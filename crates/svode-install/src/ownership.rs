//! Who owns the active installation. The desktop app takes it at every
//! start; the standalone runtime is active only without a desktop app, and
//! a launcher falls back to it when the desktop app is gone.

use std::path::{Path, PathBuf};

use crate::error::InstallError;
use crate::layout::{self, Launchers, Layout, Runtime};
use crate::{BUNDLE_HAS_SSH_BRIDGE, LAUNCHER_BINARY, PAYLOAD, RuntimeKind, RuntimeRecord};

/// The runtime of a running desktop app.
#[derive(Debug, Clone)]
pub struct DesktopRuntime<'a> {
    /// Directory of the app binaries, inside the installed bundle.
    pub binaries: &'a Path,
    /// The plugin payload shipped in the bundle.
    pub payload: &'a Path,
    pub version: &'a str,
}

impl DesktopRuntime<'_> {
    /// The shared immutable image fingerprint for a trusted installation
    /// intent. This does not recognize an installed legacy source or grant
    /// any permission to stage, retire, or serve.
    pub fn immutable_image_sha256(&self) -> Result<String, InstallError> {
        crate::image::digest(self.binaries, self.payload)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ownership {
    /// The stable location already pointed to this desktop runtime.
    Unchanged,
    /// The stable location now points to this desktop runtime.
    Taken { previous: Option<RuntimeRecord> },
    /// The prepared generation is waiting for retirement or an idle start.
    Pending {
        active: RuntimeRecord,
        update: crate::WaitingDesktop,
    },
}

impl Ownership {
    /// Only a completed version change warrants a restart notice in Settings.
    pub fn replaced_version(&self, version: &str) -> Option<String> {
        match self {
            Self::Taken {
                previous: Some(previous),
            } if previous.version != version => Some(previous.version.clone()),
            _ => None,
        }
    }
}

/// Prepare a copied, content-verified generation using the same installation
/// transaction. Refuses an unmigrated legacy linked Desktop generation with
/// `INSTALL_LEGACY_DESKTOP`.
pub fn prepare_immutable_desktop_ownership(
    layout: &Layout,
    desktop: &DesktopRuntime<'_>,
    verified_image: &str,
) -> Result<Ownership, InstallError> {
    desktop_ownership(layout, desktop, verified_image, false, false).map(|(ownership, _)| ownership)
}

/// Explicit offline preparation for the first protected opening, after
/// the old supported launch paths have been retired. Reuse the immutable
/// installation owner, but do not queue a pending update, recover an old
/// candidate or replace an active different generation.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn prepare_immutable_desktop_first_open(
    layout: &Layout,
    desktop: &DesktopRuntime<'_>,
    verified_image: &str,
) -> Result<Ownership, InstallError> {
    desktop_ownership(layout, desktop, verified_image, true, false).map(|(ownership, _)| ownership)
}

/// Prepare the Desktop runtime and select the installed server for launch.
/// An unchanged generation can be selected in the same installer transaction.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn prepare_immutable_desktop_server(
    layout: &Layout,
    desktop: &DesktopRuntime<'_>,
    verified_image: &str,
    first_open: bool,
) -> Result<(PathBuf, Ownership), InstallError> {
    let (ownership, selected) =
        desktop_ownership(layout, desktop, verified_image, first_open, true)?;
    let server = match selected {
        Some(server) => server,
        None => select_installed_server(layout)?,
    };
    Ok((server, ownership))
}

/// Select the exact physical generation, not a mutable package companion
/// or a PATH candidate. The ordinary server owns any later idle update,
/// compatible join, serving lease and rollback.
pub fn select_installed_server(layout: &Layout) -> Result<PathBuf, InstallError> {
    select_peer(layout, Selection::Launch).map(|peer| peer.executable)
}

/// Evidence is consumed on recheck. Never reuse it for another channel.
pub struct InstalledPeerImage {
    executable: PathBuf,
    runtime: Runtime,
    image: Option<crate::image::Observation>,
}

impl InstalledPeerImage {
    /// Only read immutable bytes outside the selection lock. The observation
    /// is usable only after the original generation has been revalidated.
    pub fn for_observation(layout: &Layout) -> Result<Self, InstallError> {
        select_peer(layout, Selection::Join)
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// The native indicator ships in the immutable Desktop server image.
    /// Neither a linked app nor an account's standalone runtime opts in.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub fn indicator_executable(&self) -> Option<&Path> {
        (self.runtime.local_observation
            && self.runtime.record.kind == RuntimeKind::Desktop
            && self.image.is_some())
        .then(|| self.executable())
    }

    pub fn recheck(self, layout: &Layout) -> Result<(), InstallError> {
        self.recheck_for_observation(layout).map(|_| ())
    }

    /// Reuse the same verified immutable image for the lifetime of a single
    /// authenticated stream. No transaction or runtime lease is retained.
    pub fn recheck_for_observation(self, layout: &Layout) -> Result<Self, InstallError> {
        recheck_selection(
            layout,
            Selection::Join,
            self.runtime,
            self.executable,
            Ok(self.image),
        )
    }

    fn validate(&self, runtime: &Runtime, executable: &Path) -> Result<(), InstallError> {
        if self.executable != executable
            || self.runtime.record != runtime.record
            || self.runtime.local_observation != runtime.local_observation
            || self.runtime.image_sha256 != runtime.image_sha256
        {
            return Err(missing_active());
        }
        if let Some(image) = &self.image {
            if !runtime.has_canonical_server() {
                return Err(missing_active());
            }
            image.recheck()?;
        }
        Ok(())
    }
}

pub fn observe_installed_peer(layout: &Layout) -> Result<InstalledPeerImage, InstallError> {
    select_peer(layout, Selection::Join)
}

#[derive(Clone, Copy)]
enum Selection {
    Launch,
    Join,
}

fn select_peer(layout: &Layout, selection: Selection) -> Result<InstalledPeerImage, InstallError> {
    let (runtime, executable) = with_selection(layout, selection, |runtime, executable| {
        Ok((runtime, executable))
    })?;
    // A slow digest must not exclude the old server's restart reservation.
    // Even a failed read may be the result of retiring the original image.
    let image = runtime.observe_image();
    #[cfg(all(test, unix))]
    selection_tests::pause_reader();
    recheck_selection(layout, selection, runtime, executable, image)
}

fn recheck_selection(
    layout: &Layout,
    selection: Selection,
    runtime: Runtime,
    executable: PathBuf,
    image: Result<Option<crate::image::Observation>, InstallError>,
) -> Result<InstalledPeerImage, InstallError> {
    with_selection(layout, selection, |current, binary| {
        if current.dir != runtime.dir {
            return Err(crate::host_inspection::update_in_progress());
        }
        let peer = InstalledPeerImage {
            executable,
            runtime,
            image: image?,
        };
        peer.validate(&current, &binary)?;
        Ok(peer)
    })
}

fn with_selection<T>(
    layout: &Layout,
    selection: Selection,
    check: impl FnOnce(Runtime, PathBuf) -> Result<T, InstallError>,
) -> Result<T, InstallError> {
    let transaction = layout.try_shared_installation_lock()?;
    #[cfg(unix)]
    let _transaction = transaction;
    #[cfg(windows)]
    let _transaction = transaction.ok_or_else(missing_active)?;
    match selection {
        Selection::Launch => layout.guard_ordinary_pending()?,
        Selection::Join => layout.guard_peer_selection()?,
    }
    let runtime = prepared_previous(layout)?.ok_or_else(missing_active)?;
    layout::check_installed_files(&runtime)?;
    let executable = owned_server_binary(&runtime)?;
    check(runtime, executable)
}

fn owned_server_binary(runtime: &Runtime) -> Result<PathBuf, InstallError> {
    let binary = runtime.server_binary();
    if !layout::is_owned_executable(&binary) {
        return Err(missing_active());
    }
    binary
        .canonicalize()
        .map_err(|error| InstallError::io(&binary, error))
}

fn desktop_ownership(
    layout: &Layout,
    desktop: &DesktopRuntime<'_>,
    verified_image: &str,
    first_open: bool,
    select_server: bool,
) -> Result<(Ownership, Option<PathBuf>), InstallError> {
    layout.check_not_project()?;
    layout::check_source(desktop.binaries, desktop.payload)?;
    let _transaction = if select_server {
        layout
            .try_installation_lock()?
            .ok_or_else(crate::update::desktop_busy)?
    } else {
        layout.installation_lock()?
    };
    #[cfg(unix)]
    let _transaction = crate::update::PublicationLock(_transaction);
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if first_open {
        layout.guard_offline_first_open_selection(desktop.binaries, desktop.payload)?;
        if let Some(active) = prepared_previous(layout)?
            && !desktop_matches(&active, &desktop_record(desktop), Some(verified_image))
        {
            return Err(InstallError::new(
                "INSTALL_FIRST_OPEN_UNVERIFIED",
                "The previous installed launch selection has not been retired",
            ));
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let _ = first_open;
    layout.guard_ordinary_pending()?;
    prepared_previous(layout)?;
    if desktop.immutable_image_sha256()? != verified_image {
        return Err(InstallError::new(
            "INSTALL_IMAGE_CHANGED",
            "The Desktop source changed since native package verification",
        ));
    }
    layout.prepare_update()?;
    // An abandoned candidate may itself be damaged. Let the existing
    // restart recovery restore the prior image before verifying it.
    let previous = prepared_previous(layout)?;
    if let Some(active) = &previous {
        active.verify_image()?;
    }
    let record = desktop_record(desktop);
    if let Some(active) = &previous
        && let Some(update) = layout.reuse_waiting_desktop(active, &record, verified_image)?
    {
        return Ok((
            Ownership::Pending {
                active: active.record.clone(),
                update,
            },
            None,
        ));
    }
    if let Some(active) = &previous
        && desktop_matches(active, &record, Some(verified_image))
        && !layout.has_desktop_update()?
    {
        let launcher = active.binary(LAUNCHER_BINARY);
        layout.install_launchers(&launcher, Launchers::Missing)?;
        let selected = if select_server {
            layout.guard_ordinary_pending()?;
            // This same immutable generation was verified above under the
            // still-held installation lock.
            layout::check_installed_files(active)?;
            Some(owned_server_binary(active)?)
        } else {
            None
        };
        return Ok((Ownership::Unchanged, selected));
    }
    layout.require_newer(desktop.version, RuntimeKind::Desktop)?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if first_open {
        ensure_installation_root(layout)?;
        layout.guard_offline_first_open_selection(desktop.binaries, desktop.payload)?;
    }
    let runtime = create_desktop_runtime(layout, desktop, &record, Some(verified_image))?;
    if layout.stage_update(&runtime)? {
        Ok((
            Ownership::Taken {
                previous: previous.map(|runtime| runtime.record),
            },
            None,
        ))
    } else {
        let previous = previous.ok_or_else(missing_active)?;
        Ok((
            Ownership::Pending {
                update: crate::WaitingDesktop::new(&previous, &runtime, verified_image)?,
                active: previous.record,
            },
            None,
        ))
    }
}

// Neither installer may inherit a group-writable umask on a clean
// installation root. Never change permissions of a surviving directory.
fn ensure_installation_root(layout: &Layout) -> Result<(), InstallError> {
    let root = layout.root();
    match std::fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(root)
                    .map_err(|error| InstallError::io(root, error))?;
            }
            #[cfg(windows)]
            crate::windows_native::create_private_dir_new(root)?;
        }
        Ok(_) => {}
        Err(error) => return Err(InstallError::io(root, error)),
    }
    Ok(())
}

// Record of the ordinary Desktop generation.
pub(crate) fn desktop_record(desktop: &DesktopRuntime<'_>) -> RuntimeRecord {
    RuntimeRecord {
        kind: RuntimeKind::Desktop,
        version: desktop.version.to_string(),
        binaries: Some(desktop.binaries.to_path_buf()),
        ssh_bridge: BUNDLE_HAS_SSH_BRIDGE,
    }
}

pub(crate) fn desktop_matches(
    active: &Runtime,
    record: &RuntimeRecord,
    image: Option<&str>,
) -> bool {
    active.record == *record
        && active.has_payload()
        && active.has_canonical_server()
        && image.is_none_or(|expected| active.image_sha256.as_deref() == Some(expected))
}

pub(crate) fn create_desktop_runtime(
    layout: &Layout,
    desktop: &DesktopRuntime<'_>,
    record: &RuntimeRecord,
    image: Option<&str>,
) -> Result<Runtime, InstallError> {
    create_source_runtime(layout, desktop.binaries, desktop.payload, record, image)
}

// The existing installer owns linked Desktop and copied generations.
fn create_source_runtime(
    layout: &Layout,
    binaries: &Path,
    payload: &Path,
    record: &RuntimeRecord,
    image: Option<&str>,
) -> Result<Runtime, InstallError> {
    layout.create_runtime(record, image, |dir| {
        if let Some(expected) = image {
            crate::image::fill(dir, binaries, payload, expected)
        } else {
            layout::fill_runtime(dir, binaries, payload, record.kind == RuntimeKind::Desktop)
        }
    })
}

fn prepared_previous(layout: &Layout) -> Result<Option<Runtime>, InstallError> {
    if let Some(active) = layout.active() {
        if active.is_linked_desktop() {
            return Err(InstallError::new(
                "INSTALL_LEGACY_DESKTOP",
                "The active Desktop generation has no verified immutable image. A supported installed transition is required.",
            ));
        }
        Ok(Some(active))
    } else {
        match std::fs::symlink_metadata(layout.root().join(layout::CURRENT)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(missing_active()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandaloneInstall {
    /// The standalone runtime is installed and active.
    Active { previous: Option<RuntimeRecord> },
    /// The runtime will activate the prepared bundle when its work ends.
    Pending { active: RuntimeRecord },
    /// A desktop app is active: the installed standalone runtime was updated
    /// and stays inactive.
    UpdatedInactive { desktop: String },
    /// A desktop app is active and no standalone runtime was installed:
    /// only missing launchers were written, `svode` runs the desktop runtime.
    DesktopRuntime { desktop: String },
}

/// Installs or updates the standalone runtime unpacked at `source`
/// (`bin/` with every runtime binary and `plugins/svode/`) as `version`.
pub fn install_standalone(
    layout: &Layout,
    source: &Path,
    version: &str,
) -> Result<StandaloneInstall, InstallError> {
    install_archive(layout, source, version, false, None)
}

/// A delivered update was approved for a standalone installation.
pub fn install_delivered(
    layout: &Layout,
    source: &Path,
    version: &str,
) -> Result<StandaloneInstall, InstallError> {
    install_archive(layout, source, version, true, None)
}

/// Install only if the account and coherent installation still match the
/// report approved by the client before the transfer.
#[cfg(unix)]
pub fn install_delivered_with_consent(
    layout: &Layout,
    source: &Path,
    version: &str,
    expected: &str,
) -> Result<StandaloneInstall, InstallError> {
    install_archive(layout, source, version, true, Some(expected))
}

// Unpacked local archives are verified separately from delivered consent.
pub(crate) struct StandaloneArchive<'a> {
    pub(crate) binaries: PathBuf,
    pub(crate) payload: PathBuf,
    version: &'a str,
}

impl<'a> StandaloneArchive<'a> {
    pub(crate) fn open(source: &Path, version: &'a str) -> Result<Self, InstallError> {
        let archive = Self {
            binaries: source.join("bin"),
            payload: source.join(PAYLOAD),
            version,
        };
        layout::check_source(&archive.binaries, &archive.payload)?;
        Ok(archive)
    }

    pub(crate) fn record(&self) -> RuntimeRecord {
        RuntimeRecord {
            kind: RuntimeKind::Standalone,
            version: self.version.to_string(),
            binaries: None,
            ssh_bridge: BUNDLE_HAS_SSH_BRIDGE,
        }
    }

    fn create(&self, layout: &Layout) -> Result<Runtime, InstallError> {
        // The user selected this archive locally, or delivery already
        // verified its independent digest. This fingerprint binds the
        // installed bytes to that selection, not the publisher's identity.
        #[cfg(unix)]
        let image = {
            let image = crate::image::digest(&self.binaries, &self.payload)?;
            ensure_installation_root(layout)?;
            Some(image)
        };
        #[cfg(windows)]
        let image: Option<String> = None;
        create_source_runtime(
            layout,
            &self.binaries,
            &self.payload,
            &self.record(),
            image.as_deref(),
        )
    }
}

pub(crate) fn require_archive_owner(
    delivered: bool,
    desktop: Option<&Runtime>,
    desktop_update: impl FnOnce() -> Result<bool, InstallError>,
) -> Result<(), InstallError> {
    if (delivered && desktop.is_some()) || desktop_update()? {
        return Err(InstallError::new(
            "INSTALL_OWNER_CHANGED",
            "Svode Desktop owns this installation. Update the desktop app on this machine.",
        ));
    }
    Ok(())
}

fn install_archive(
    layout: &Layout,
    source: &Path,
    version: &str,
    delivered: bool,
    consent: Option<&str>,
) -> Result<StandaloneInstall, InstallError> {
    layout.check_not_project()?;
    let archive = StandaloneArchive::open(source, version)?;
    let _transaction = layout.installation_lock()?;
    #[cfg(unix)]
    if let Some(expected) = consent {
        use crate::host_inspection::{
            can_deliver, consent_digest, inspect_host_with, inspect_installation,
        };
        let actual = inspect_host_with(|| inspect_installation(layout))?;
        if !can_deliver(&actual) || consent_digest(&actual)? != expected {
            return Err(InstallError::new(
                "INSTALL_CONSENT_STALE",
                "The host installation or account changed. Inspect the host and approve the action again.",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = consent;
    layout.prepare_update()?;
    let desktop = active_desktop(layout);
    require_archive_owner(delivered, desktop.as_ref(), || layout.has_desktop_update())?;
    layout.require_newer(version, RuntimeKind::Standalone)?;
    #[cfg(unix)]
    let launcher = archive.binaries.join(LAUNCHER_BINARY);
    #[cfg(windows)]
    let launcher = archive.binaries.join(layout::exe_name(LAUNCHER_BINARY));

    if let Some(desktop) = desktop {
        layout.guard_standby_change()?;
        layout.install_launchers(&launcher, Launchers::Missing)?;
        let desktop = desktop.record.version;
        if layout.standalone().is_none() {
            return Ok(StandaloneInstall::DesktopRuntime { desktop });
        }
        layout.set_standalone(&archive.create(layout)?)?;
        layout.collect_garbage()?;
        return Ok(StandaloneInstall::UpdatedInactive { desktop });
    }

    let previous = layout.active().map(|runtime| runtime.record);
    let runtime = archive.create(layout)?;
    if layout.stage_update(&runtime)? {
        Ok(StandaloneInstall::Active { previous })
    } else {
        Ok(StandaloneInstall::Pending {
            active: previous.ok_or_else(missing_active)?,
        })
    }
}

fn missing_active() -> InstallError {
    InstallError::new(
        "INVALID_RUNTIME",
        "The serving installation has no active bundle",
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StandaloneRemoval {
    /// The standalone runtime was active: the stable location is removed.
    Active,
    /// A desktop app stays active; the standalone runtime was removed.
    Inactive { desktop: String },
    /// A desktop app is active and no standalone runtime was installed.
    NotInstalled { desktop: String },
    /// There was no installation to remove.
    Nothing,
}

/// Removes the standalone runtime. With an active desktop app its
/// launchers, payload and links stay; otherwise the whole stable location
/// goes, and `before_removal` runs first while its runtime still starts, so
/// the caller can disconnect the agent clients that refer to it. Projects
/// and client configs are never touched here.
pub fn uninstall_standalone(
    layout: &Layout,
    before_removal: impl FnOnce(&Layout),
) -> Result<StandaloneRemoval, InstallError> {
    layout.check_not_project()?;
    #[cfg(windows)]
    let mut transaction = layout.installation_lock()?;
    #[cfg(not(windows))]
    let transaction = layout.installation_lock()?;
    layout.guard_ordinary_pending()?;
    let idle = layout.try_idle_installation()?;
    if let Some(desktop) = active_desktop(layout) {
        let desktop = desktop.record.version;
        if layout.standalone().is_none() {
            return Ok(StandaloneRemoval::NotInstalled { desktop });
        }
        layout.guard_standby_change()?;
        layout.remove_pending()?;
        layout.remove_standalone_link()?;
        layout.collect_garbage()?;
        return Ok(StandaloneRemoval::Inactive { desktop });
    }
    let existed = layout.root().exists();
    if existed {
        let idle = idle.as_ref().ok_or_else(|| {
            InstallError::new(
                "INSTALL_RUNTIME_BUSY",
                "Stop the serving runtime before removing its installation",
            )
        })?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        layout.with_ordinary_removal_cleanup(&transaction, idle, before_removal)?;
        #[cfg(windows)]
        layout.with_ordinary_removal_cleanup(&mut transaction, idle, before_removal)?;
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            let _locks = (&transaction, idle);
            before_removal(layout);
        }
    }
    layout.remove_all()?;
    Ok(if existed {
        StandaloneRemoval::Active
    } else {
        StandaloneRemoval::Nothing
    })
}

/// Why a launcher cannot start its runtime, with the next step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    pub message: String,
    pub hint: &'static str,
    /// Additional typed installation reason; the existing unavailable
    /// diagnostic code and ordinary output remain compatible.
    pub reason: Option<&'static str>,
}

const REINSTALL: &str =
    "Reinstall Svode Desktop and start it once, or run the standalone Svode installer.";

impl Unavailable {
    pub fn start_failed(path: &Path, error: &std::io::Error) -> Self {
        Self {
            message: format!("could not start {}: {error}", path.display()),
            hint: REINSTALL,
            reason: None,
        }
    }

    pub fn from_error(error: &InstallError) -> Self {
        let pending = error.code == "INSTALL_LEGACY_COMPLETION_UNVERIFIED";
        Self {
            message: error.message.clone(),
            hint: if pending {
                "Stop and contact the maintainer to resolve the unsupported installation state before retrying."
            } else {
                REINSTALL
            },
            reason: pending.then_some(error.code),
        }
    }
}

/// The binary a launcher runs for `name`. When the active desktop app is
/// gone, the installed standalone runtime becomes active on the way.
pub fn resolve_launch(layout: &Layout, name: &str) -> Result<PathBuf, Unavailable> {
    layout
        .guard_ordinary_pending()
        .map_err(|error| Unavailable::from_error(&error))?;
    let can_launch = |runtime: &Runtime| -> Result<bool, Unavailable> {
        if runtime.image_sha256.is_some() && !layout::is_owned_executable(&runtime.binary(name)) {
            // Full image identity is verified at staging, publication and
            // serving admission. Keep short CLI/MCP starts out of that
            // expensive transaction, but never follow a substituted link.
            return Err(Unavailable::from_error(&InstallError::new(
                "INSTALL_IMAGE_CHANGED",
                "The prepared runtime executable is incomplete or changed",
            )));
        }
        if runtime.desktop_removed() {
            // A live lease outlasts the mutable package. Only after it has
            // settled may a launcher diagnose removal or change owners.
            return layout
                .try_idle_installation()
                .map(|idle| idle.is_none())
                .map_err(|error| Unavailable::from_error(&error));
        }
        Ok(runtime.runs(name))
    };
    let active = layout.active();
    if let Some(runtime) = &active
        && can_launch(runtime)?
    {
        return Ok(layout.active_binary(name));
    }
    if layout
        .standalone()
        .is_some_and(|runtime| runtime.runs(name))
    {
        let _transaction = layout
            .installation_lock()
            .map_err(|error| Unavailable::from_error(&error))?;
        layout
            .guard_ordinary_pending()
            .map_err(|error| Unavailable::from_error(&error))?;
        if let Some(runtime) = layout.active()
            && can_launch(&runtime)?
        {
            return Ok(layout.active_binary(name));
        }
        let _idle = layout
            .try_idle_installation()
            .map_err(|error| Unavailable::from_error(&error))?
            .ok_or_else(|| {
                Unavailable::from_error(&InstallError::new(
                    "INSTALL_RUNTIME_BUSY",
                    "The previous installation is still serving work",
                ))
            })?;
        layout
            .promote_standalone(name)
            .map_err(|error| Unavailable::from_error(&error))?;
        return Ok(layout.active_binary(name));
    }
    Err(match active {
        Some(Runtime {
            record:
                RuntimeRecord {
                    kind: RuntimeKind::Desktop,
                    binaries: Some(binaries),
                    ..
                },
            ..
        }) => Unavailable {
            message: format!(
                "Svode Desktop is no longer at {} and no standalone Svode runtime is installed",
                binaries.display()
            ),
            hint: REINSTALL,
            reason: None,
        },
        _ => Unavailable {
            message: "the Svode runtime is not installed".into(),
            hint: "Install Svode Desktop and start it once, or run the standalone Svode installer.",
            reason: None,
        },
    })
}

/// The active desktop runtime whose app is still installed.
pub(crate) fn active_desktop(layout: &Layout) -> Option<Runtime> {
    layout.active().filter(|runtime| {
        runtime.record.kind == RuntimeKind::Desktop
            && !runtime.desktop_removed()
            && runtime.runs("svode")
    })
}

#[cfg(all(test, unix))]
mod selection_tests;
