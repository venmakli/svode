//! Durable installation updates shared by the launcher and the serving host.

#[cfg(unix)]
use std::ffi::{CStr, CString};
use std::fs::{self, File};
#[cfg(unix)]
use std::fs::{Metadata, TryLockError};
use std::io::ErrorKind;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use semver::Version;
use serde::{Deserialize, Serialize};

#[cfg(unix)]
use crate::descriptor::PhysicalDirectory;
#[cfg(unix)]
use crate::host_inspection::MAX_PENDING_JOURNAL_BYTES;
use crate::host_inspection::{
    HostInstallation, InspectionSource, Pending, Phase, RuntimeEvidence, inspect_installation,
    reserve_update, update_in_progress,
};
use crate::layout::{self, Launchers, Layout, Runtime};
use crate::{InstallError, LAUNCHER_BINARY, PendingUpdate, RuntimeKind, RuntimeRecord};

pub(crate) const PENDING: &str = "pending-install.json";
#[cfg(unix)]
mod installation_guard;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod ordinary_removal;
#[cfg(windows)]
mod windows_update;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use installation_guard::guard_effective_account_ingress;
#[cfg(windows)]
pub use windows_update::guard_effective_account_ingress;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallStatus {
    pub active: Option<RuntimeRecord>,
    pub active_id: Option<String>,
    pub pending: Option<PendingUpdate>,
}

/// A passive observer never asks the launcher to recover an abandoned update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservationSelection {
    Absent,
    Switching,
    Active {
        generation: String,
        supports_observation: bool,
        waiting: bool,
    },
}

/// Prevents a launcher from switching the serving installation under a process.
pub struct RuntimeLease(
    #[cfg(unix)] File,
    #[cfg(windows)] windows_update::IdleLock,
    std::sync::OnceLock<(PathBuf, String, crate::image::Observation)>,
);

/// The installation transaction, held across fresh
/// publication, a restart handoff, or shared by short topology writers.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub struct InstallationTransaction {
    #[cfg(unix)]
    _lock: File,
    #[cfg(windows)]
    _lock: windows_update::InstallationLock,
}

/// Exclude first publication through the whole short operation, including
/// the legacy decision made before the first runtime directory exists.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn hold_short_topology() -> Result<InstallationTransaction, InstallError> {
    let home = crate::effective_home()?;
    let layout = Layout::at(home.join(".svode"));
    #[cfg(unix)]
    let lock = layout.try_shared_installation_lock()?;
    #[cfg(windows)]
    let lock = layout.short_topology_lock()?;
    guard_effective_account_ingress()?;
    if crate::effective_home()? != home || layout.read_pending()?.is_some() {
        return Err(update_in_progress());
    }
    Ok(InstallationTransaction { _lock: lock })
}

impl RuntimeLease {
    fn release(self, root: &Path) -> Result<(), InstallError> {
        #[cfg(unix)]
        {
            // Closing our descriptor alone can leave the shared lock held by
            // a child that inherited it between fork and exec.
            self.0
                .unlock()
                .map_err(|error| InstallError::io(root, error))
        }
        #[cfg(windows)]
        {
            let _ = root;
            self.0.release()
        }
    }
}

/// The exact Waiting selection witnessed by Desktop preparation. This is
/// not authority to retire an owner or to interrupt work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingDesktop {
    previous: String,
    candidate: String,
    image: String,
}

impl WaitingDesktop {
    pub(crate) fn new(
        previous: &Runtime,
        candidate: &Runtime,
        image: &str,
    ) -> Result<Self, InstallError> {
        Ok(Self {
            previous: runtime_id(previous)?.to_owned(),
            candidate: runtime_id(candidate)?.to_owned(),
            image: image.to_owned(),
        })
    }
}

pub enum ServingBundle {
    External,
    Installed(RuntimeLease),
    Replaced(PathBuf),
}

/// A selection made immediately after publication must not contend with a
/// descriptor inherited between fork and exec. Never wrap a handoff lock.
#[cfg(unix)]
pub(crate) struct PublicationLock(pub(crate) File);

#[cfg(unix)]
impl Drop for PublicationLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Layout {
    /// Serialize ownership and pointer changes even while the installation is
    /// absent or being removed. Locking the containing directory leaves no
    /// separate lock file after uninstall.
    #[cfg(unix)]
    pub(crate) fn installation_lock(&self) -> Result<File, InstallError> {
        let directory = self.root().parent().unwrap_or(self.root());
        let file = open(directory)?;
        file.lock()
            .map_err(|error| InstallError::io(directory, error))?;
        Ok(file)
    }

    #[cfg(unix)]
    pub(crate) fn try_installation_lock(&self) -> Result<Option<File>, InstallError> {
        let directory = self.root().parent().unwrap_or(self.root());
        let file = open(directory)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(InstallError::io(directory, error)),
        }
    }

    #[cfg(unix)]
    pub(crate) fn try_idle_installation(&self) -> Result<Option<File>, InstallError> {
        let file = match File::open(self.root()) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(InstallError::io(self.root(), error)),
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(InstallError::io(self.root(), error)),
        }
    }

    /// Called under the existing installation transaction. No pending or
    /// standalone fallback may participate in a controlled first-generation
    /// preparation; the actual native old-source proof remains separate.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(crate) fn guard_offline_first_open_selection(
        &self,
        binaries: &Path,
        payload: &Path,
    ) -> Result<(), InstallError> {
        let refusal = || {
            InstallError::new(
                "INSTALL_FIRST_OPEN_UNVERIFIED",
                "The known installed selection is not retired for first opening",
            )
        };
        if self.read_pending()?.is_some() {
            return Err(refusal());
        }
        match fs::symlink_metadata(self.root().join(layout::STANDALONE)) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => return Err(refusal()),
        }
        match fs::symlink_metadata(self.root()) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Ok(metadata) if metadata.is_dir() => {
                let idle = self.try_idle_installation()?.ok_or_else(refusal)?;
                self.verify_first_open_root(&idle)?;
                self.collect_generations(true, Some((binaries, payload)))?;
                self.verify_first_open_generations()
            }
            _ => Err(refusal()),
        }
    }

    /// First protected admission is not the ordinary idle-update path:
    /// no restart recovery, replacement, legacy link-only or pending
    /// generation may authorize publication of the server election file.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub fn acquire_first_open_lease(
        &self,
        executable: &Path,
        binaries: &Path,
        image: &str,
    ) -> Result<RuntimeLease, InstallError> {
        let _transaction = self.installation_lock()?;
        let lease = self.first_open_lease()?;
        self.verify_first_open_lease(&lease, executable, binaries, image)?;
        Ok(lease)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn first_open_lease(&self) -> Result<RuntimeLease, InstallError> {
        let lease = self
            .try_idle_installation()?
            .map(|file| RuntimeLease(file, Default::default()))
            .ok_or_else(update_in_progress)?;
        // Both admission paths hold the installation transaction here. Later
        // lease verification may run without it and must remain read-only.
        self.verify_first_open_root(&lease.0)?;
        self.check_not_project()?;
        self.collect_generations(true, None)?;
        Ok(lease)
    }

    /// The idle lease alone still permits an installer to stage a pending
    /// update. Exclude that writer from exclusive creation through readback.
    /// Never wait here: serving_bundle takes the transaction before it
    /// waits for a shared runtime lease. Recheck the selected source with
    /// this transaction held before creating the first native directory.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub fn try_first_open_transaction(
        &self,
        lease: &RuntimeLease,
    ) -> Result<InstallationTransaction, InstallError> {
        let transaction = self
            .try_installation_lock()?
            .ok_or_else(update_in_progress)?;
        self.verify_first_open_root(&lease.0)?;
        if self.read_pending()?.is_some() {
            return Err(update_in_progress());
        }
        Ok(InstallationTransaction { _lock: transaction })
    }

    /// Only the first opening of a fresh standalone installation can use
    /// its own copied image instead of an installed Desktop package.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn acquire_standalone_first_open_lease(
        &self,
        executable: &Path,
    ) -> Result<(RuntimeLease, String), InstallError> {
        let _transaction = self.installation_lock()?;
        let lease = self.first_open_lease()?;
        let image = self.verify_standalone_first_open_lease(&lease, executable)?;
        Ok((lease, image))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn verify_standalone_first_open_lease(
        &self,
        lease: &RuntimeLease,
        executable: &Path,
    ) -> Result<String, InstallError> {
        use crate::directory_scan::visit_directory_names;
        let refusal = || {
            InstallError::new(
                "INSTALL_FIRST_OPEN_UNVERIFIED",
                "The selected standalone installation is unverified for first opening",
            )
        };
        self.verify_first_open_root(&lease.0)?;
        let root_before = installation_guard::owned_directory(self.root(), &lease.0)?;
        // A newly published root contains exactly the two selectors,
        // generations and stable launchers. Never clean up unknown leaves
        // as a side effect of deciding whether this is a fresh install.
        visit_directory_names(&lease.0, 4, |_| Ok(())).map_err(|_| refusal())?;
        let bin =
            installation_guard::open_optional_directory(&lease.0, c"bin")?.ok_or_else(refusal)?;
        let bin_path = self.root().join("bin");
        let bin_before = installation_guard::owned_directory(&bin_path, &bin)?;
        visit_directory_names(&bin, crate::LAUNCHERS.len(), |_| Ok(())).map_err(|_| refusal())?;
        // The ordinary inspection owner checks both relative selectors,
        // rejects a project root, and verifies the owner and bridge files.
        let HostInstallation::Installed {
            active,
            pending: None,
        } = inspect_installation(self)?
        else {
            return Err(refusal());
        };
        self.verify_first_open_generations()?;
        let runtime = self.active().ok_or_else(refusal)?;
        if active.kind != RuntimeKind::Standalone
            || active.version != crate::VERSION
            || !active.ssh_bridge
            || runtime.record != active
            || runtime.binary(crate::SERVER_BINARY) != executable
            || fs::canonicalize(runtime.binary(crate::LEGACY_SERVER_BINARY))
                .ok()
                .as_deref()
                != Some(executable)
            || !layout::is_owned_executable(executable)
            || !runtime.is_published_standalone()
        {
            return Err(refusal());
        }
        // A pre-image standalone remains readable for ordinary upgrades.
        // Never learn a first-open fingerprint from its current bytes.
        layout::check_installed(&runtime)?;
        let launcher = crate::image::launcher_digest(&runtime.binary(LAUNCHER_BINARY))?;
        for name in crate::LAUNCHERS {
            if crate::image::launcher_digest(&self.launcher(name))? != launcher {
                return Err(refusal());
            }
        }
        let image = runtime.image_sha256.ok_or_else(refusal)?;
        // The idle lease prevents a switch, but a concurrent update can
        // still add a pending generation while we read the image.
        self.verify_first_open_generations()?;
        if self.read_pending()?.is_some()
            || installation_guard::owned_directory(&bin_path, &bin)? != bin_before
            || installation_guard::owned_directory(self.root(), &lease.0)? != root_before
        {
            return Err(refusal());
        }
        self.verify_first_open_root(&lease.0)?;
        Ok(image)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub fn verify_first_open_lease(
        &self,
        lease: &RuntimeLease,
        executable: &Path,
        binaries: &Path,
        image: &str,
    ) -> Result<(), InstallError> {
        let refusal = || {
            InstallError::new(
                "INSTALL_FIRST_OPEN_UNVERIFIED",
                "The exact selected immutable installation is not available for first protected admission",
            )
        };
        self.verify_first_open_root(&lease.0)?;
        self.verify_first_open_generations()?;
        if self.read_pending()?.is_some()
            || !fs::symlink_metadata(self.root().join(layout::STANDALONE))
                .is_err_and(|error| error.kind() == ErrorKind::NotFound)
        {
            return Err(refusal());
        }
        let active = self.active().ok_or_else(refusal)?;
        if active.record.kind != RuntimeKind::Desktop
            || active.record.version != crate::VERSION
            || active.record.binaries.as_deref() != Some(binaries)
            || active.image_sha256.as_deref() != Some(image)
            || fs::canonicalize(&active.server_binary()).ok().as_deref() != Some(executable)
            || !layout::is_owned_executable(executable)
        {
            return Err(refusal());
        }
        layout::check_installed_files(&active)?;
        // Bind the digest to this exact exclusive first-open lease. Recheck
        // all observed members, selectors and ownership on every use.
        if let Some((dir, digest, observed)) = lease.1.get() {
            if dir != &active.dir || digest != image || !active.has_canonical_server() {
                return Err(refusal());
            }
            observed.recheck()?;
        } else {
            let observed = active.observe_image()?.ok_or_else(refusal)?;
            lease
                .1
                .set((active.dir, image.to_owned(), observed))
                .map_err(|_| refusal())?;
        }
        #[cfg(unix)]
        crate::descriptor::require_same_open(self.root(), &lease.0)?;
        #[cfg(windows)]
        self.verify_first_open_root(&lease.0)?;
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn verify_first_open_root(&self, file: &File) -> Result<(), InstallError> {
        let metadata = crate::descriptor::require_same_open(self.root(), file)?;
        if !metadata.is_dir()
            || !crate::descriptor::observable_mode(&metadata)
            || metadata.mode() & 0o7022 != 0
            || self.root().canonicalize().ok().as_deref() != Some(self.root())
        {
            return Err(crate::descriptor::changed());
        }
        crate::descriptor::require_plain_mode_filesystem(self.root(), file)?;
        crate::descriptor::no_acl(self.root(), file)?;
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn verify_first_open_generations(&self) -> Result<(), InstallError> {
        let refusal = || {
            InstallError::new(
                "INSTALL_FIRST_OPEN_UNVERIFIED",
                "Prior or partial runtime generation remains in the installation",
            )
        };
        let same_canonical = |candidate: &Path| {
            #[cfg(unix)]
            {
                candidate.canonicalize().ok().as_deref() == Some(candidate)
            }
            #[cfg(windows)]
            {
                crate::windows_native::same_canonical_path(candidate)
            }
        };
        let path = self.root().join(layout::RUNTIMES);
        let active = self.active();
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound && active.is_none() => return Ok(()),
            Ok(info) if info.is_dir() && same_canonical(&path) => {}
            _ => return Err(refusal()),
        }
        let mut entries = fs::read_dir(&path).map_err(|_| refusal())?;
        match active {
            None if entries.next().is_none() => Ok(()),
            Some(active) => {
                let entry = entries.next().ok_or_else(refusal)?.map_err(|_| refusal())?;
                if entries.next().is_some()
                    || entry.path() != active.dir
                    || !entry.file_type().map_err(|_| refusal())?.is_dir()
                    || !same_canonical(&entry.path())
                {
                    return Err(refusal());
                }
                Ok(())
            }
            None => Err(refusal()),
        }
    }

    /// Called by the elected runtime before it admits any work.
    pub fn serving_bundle(
        &self,
        executable: &Path,
        restarting: Option<&str>,
    ) -> Result<ServingBundle, InstallError> {
        let _transaction = self.installation_lock()?;
        if let Some(pending) = self
            .read_pending()?
            .filter(|pending| pending.phase == Phase::Booting)
            && restarting != Some(pending.candidate.as_str())
        {
            let _idle = self
                .try_idle_installation()?
                .ok_or_else(update_in_progress)?;
            self.restore_previous(&pending)?;
            self.record_failure(pending, &interrupted_restart())?;
        }
        let Some(active) = self.active() else {
            return Ok(ServingBundle::External);
        };
        active.verify_image()?;
        let active_binary = active.server_binary();
        let packaged = fs::canonicalize(self.root())
            .is_ok_and(|root| executable.starts_with(root.join("runtimes")));
        if fs::canonicalize(&active_binary).ok().as_deref() != Some(executable) {
            if packaged && active.runs_server() {
                return Ok(ServingBundle::Replaced(active_binary));
            }
            return Ok(ServingBundle::External);
        }
        #[cfg(unix)]
        {
            let file = open(self.root())?;
            file.lock_shared()
                .map_err(|error| InstallError::io(self.root(), error))?;
            Ok(ServingBundle::Installed(RuntimeLease(
                file,
                Default::default(),
            )))
        }
        #[cfg(windows)]
        {
            Ok(ServingBundle::Installed(
                self.acquire_shared_runtime_lease()?,
            ))
        }
    }

    pub fn install_status(&self) -> Result<InstallStatus, InstallError> {
        let _transaction = self.installation_lock()?;
        self.locked_status()
    }

    /// The client waits on its own deadline while publication owns the lock.
    pub fn try_install_status(&self) -> Result<InstallStatus, InstallError> {
        // The replacement needs a shared prehost check before it can finish
        // Booting. Pollers must not take an exclusive lock away from it.
        let transaction = self.try_shared_installation_lock()?;
        #[cfg(unix)]
        let transaction = Some(transaction);
        if let Some(_transaction) = transaction {
            let pending = self.read_pending()?;
            if pending.as_ref().is_none_or(|p| p.phase != Phase::Booting)
                || self.restart_lease_held()?
            {
                return self.status_snapshot(pending);
            }
        }
        // Never upgrade in place. Re-read the journal and re-prove idleness
        // under exclusive ownership before attempting recovery.
        let _transaction = self
            .try_installation_lock()?
            .ok_or_else(update_in_progress)?;
        self.locked_status()
    }

    #[cfg(unix)]
    fn restart_lease_held(&self) -> Result<bool, InstallError> {
        Ok(self.try_idle_installation()?.is_none())
    }

    fn locked_status(&self) -> Result<InstallStatus, InstallError> {
        self.recover_abandoned_restart()?;
        self.status_snapshot(self.read_pending()?)
    }

    fn status_snapshot(&self, pending: Option<Pending>) -> Result<InstallStatus, InstallError> {
        let active = self.active();
        let active_id = active
            .as_ref()
            .map(runtime_id)
            .transpose()?
            .map(str::to_owned);
        let pending = pending
            .map(|pending| {
                self.pending_runtime(&pending.candidate)
                    .map(|candidate| pending_status(pending, candidate))
            })
            .transpose()?;
        Ok(InstallStatus {
            active: active.map(|runtime| runtime.record),
            active_id,
            pending,
        })
    }

    #[cfg(unix)]
    pub(crate) fn try_shared_installation_lock(&self) -> Result<File, InstallError> {
        use std::os::unix::fs::OpenOptionsExt;
        let directory = self.root().parent().unwrap_or(self.root());
        let transaction = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(directory)
            .map_err(|error| InstallError::io(directory, error))?;
        transaction.try_lock_shared().map_err(|error| match error {
            TryLockError::WouldBlock => update_in_progress(),
            TryLockError::Error(error) => InstallError::io(directory, error),
        })?;
        Ok(transaction)
    }

    /// Take a coherent snapshot without running either bundle or recovering an update.
    pub fn inspect_installation(&self) -> Result<HostInstallation, InstallError> {
        let _transaction = self.try_shared_installation_lock()?;
        inspect_installation(self)
    }

    /// Report a transition only from its journal under the shared lock.
    /// A busy writer, invalid selection or broken image remains unknown.
    pub fn observation_selection(&self) -> Result<ObservationSelection, InstallError> {
        let _transaction = self.try_shared_installation_lock()?;
        if self.is_empty()? {
            return Ok(ObservationSelection::Absent);
        }
        #[cfg(windows)]
        let _transaction = _transaction.ok_or_else(update_changed)?;
        self.check_not_project()?;
        if let Some(pending) = self.read_pending()?
            && matches!(pending.phase, Phase::Retiring | Phase::Booting)
        {
            let current = self.link("current")?;
            if !crate::host_inspection::is_runtime_id(&pending.candidate)
                || !crate::host_inspection::is_runtime_id(&current)
                || !(pending.previous.as_ref() == Some(&current)
                    || (pending.phase == Phase::Booting && pending.candidate == current))
            {
                return Err(invalid_pending());
            }
            self.pending_runtime(&pending.candidate)?;
            return Ok(ObservationSelection::Switching);
        }
        let HostInstallation::Installed { active, pending } = inspect_installation(self)? else {
            return Err(update_changed());
        };
        let selected = self.active().ok_or_else(update_changed)?;
        if selected.record != active {
            return Err(update_changed());
        }
        Ok(ObservationSelection::Active {
            generation: runtime_id(&selected)?.to_owned(),
            supports_observation: selected.local_observation,
            waiting: pending.is_some_and(|update| update.error.is_none()),
        })
    }

    /// An explicit start or update can recover a pending operation after the
    /// former runtime is gone. A live instance always owns its own retirement.
    pub fn apply_idle_update(&self) -> Result<bool, InstallError> {
        let _transaction = self.installation_lock()?;
        #[cfg(unix)]
        let _transaction = PublicationLock(_transaction);
        let Some(pending) = self
            .read_pending()?
            .filter(|pending| pending.phase != Phase::Failed)
        else {
            return Ok(false);
        };
        let Some(_idle) = self.try_idle_installation()? else {
            return Ok(false);
        };
        if pending.phase == Phase::Booting {
            self.restore_previous(&pending)?;
            self.record_failure(pending, &interrupted_restart())?;
            return Ok(false);
        }
        self.publish_idle(pending)?;
        Ok(true)
    }

    /// Reconcile a previously prepared selection, including an update
    /// already published by another start or a real restart in progress.
    pub fn desktop_update_waiting(&self, expected: &WaitingDesktop) -> Result<bool, InstallError> {
        let state = self
            .try_install_status()
            .map_err(InstallError::without_observed_handoff)?;
        let Some(pending) = state.pending else {
            return Ok(false);
        };
        if pending.restarting {
            return Err(update_in_progress());
        }
        if pending.id != expected.candidate || state.active_id.as_ref() != Some(&expected.previous)
        {
            return Err(update_changed());
        }
        if let Some(error) = pending.error {
            return Err(InstallError::new("INSTALL_UPDATE_FAILED", error));
        }
        Ok(true)
    }

    /// The caller holds the startup lock and has checked the endpoint and
    /// election. A competing writer may still have changed the selection.
    pub fn apply_waiting_desktop(&self, expected: &WaitingDesktop) -> Result<(), InstallError> {
        let _transaction = self.try_installation_lock()?.ok_or_else(desktop_busy)?;
        let Some(pending) = self
            .read_pending()?
            .filter(|p| p.phase == Phase::Waiting && p.candidate == expected.candidate)
        else {
            // Force a new snapshot before admitting another owner or failing
            // a superseded request. Never publish the replacement by ID alone.
            return Err(update_in_progress());
        };
        if pending.previous.as_ref() != Some(&expected.previous)
            || self.link("current")? != expected.previous
        {
            return Err(update_changed());
        }
        let _idle = self.try_idle_installation()?.ok_or_else(|| InstallError::new(
            "INSTALL_BUSY",
            "The installation is still in use without a reachable server. Retry when it is free.",
        ))?;
        let candidate = self.pending_runtime(&pending.candidate)?;
        if candidate.record.kind != RuntimeKind::Desktop
            || candidate.image_sha256.as_ref() != Some(&expected.image)
        {
            return Err(update_changed());
        }
        self.publish_idle(pending)
    }

    fn publish_idle(&self, pending: Pending) -> Result<(), InstallError> {
        if let Err(error) = self.publish(&pending) {
            self.record_failure(pending, &error)?;
            return Err(error);
        }
        self.remove_pending()?;
        let _ = self.collect_garbage();
        Ok(())
    }

    /// Stage a complete candidate and switch it immediately only if no
    /// process holds the active installation.
    pub(crate) fn stage_update(&self, candidate: &Runtime) -> Result<bool, InstallError> {
        let idle = self.try_idle_installation()?;
        let pending = waiting_pending(
            candidate,
            self.active().as_ref(),
            self.standalone().as_ref(),
        )?;
        self.write_pending(&pending)?;
        if let Some(_idle) = idle {
            self.publish_idle(pending)?;
            Ok(true)
        } else {
            let _ = self.collect_garbage();
            Ok(false)
        }
    }

    /// Writers call this under the transaction lock, before copying the new
    /// bundle or comparing versions against the current installation.
    pub(crate) fn prepare_update(&self) -> Result<(), InstallError> {
        if let Some(pending) = self.read_pending()?
            && matches!(pending.phase, Phase::Retiring | Phase::Booting)
        {
            let _idle = self
                .try_idle_installation()?
                .ok_or_else(update_in_progress)?;
            self.recover_restart(pending)?;
        }
        Ok(())
    }

    /// An explicit retry of an already prepared identical package must
    /// retain the pending generation and any existing update consent.
    pub(crate) fn reuse_waiting_desktop(
        &self,
        previous: &Runtime,
        record: &RuntimeRecord,
        image: &str,
    ) -> Result<Option<WaitingDesktop>, InstallError> {
        let Some(pending) = self
            .read_pending()?
            .filter(|pending| pending.phase == Phase::Waiting)
        else {
            return Ok(None);
        };
        let candidate = self.pending_runtime(&pending.candidate)?;
        if !crate::ownership::desktop_matches(&candidate, record, Some(image)) {
            return Ok(None);
        }
        self.require_previous(&pending)?;
        validate_runtime(&candidate)?;
        WaitingDesktop::new(previous, &candidate, image).map(Some)
    }

    pub(crate) fn has_desktop_update(&self) -> Result<bool, InstallError> {
        self.read_pending()?
            .as_ref()
            .and_then(applicable_pending)
            .map(|pending| self.pending_runtime(&pending.candidate))
            .transpose()
            .map(|pending| {
                pending.is_some_and(|candidate| candidate.record.kind == RuntimeKind::Desktop)
            })
    }

    /// Used by another writer of the installation while it holds the
    /// transaction lock and has verified that no runtime is serving it.
    fn recover_abandoned_restart(&self) -> Result<(), InstallError> {
        if let Some(pending) = self.read_pending()?
            && pending.phase == Phase::Booting
            && let Some(_idle) = self.try_idle_installation()?
        {
            self.recover_restart(pending)?;
        }
        Ok(())
    }

    fn recover_restart(&self, pending: Pending) -> Result<(), InstallError> {
        if pending.phase == Phase::Booting {
            self.restore_previous(&pending)?;
            self.record_failure(pending, &interrupted_restart())?;
        }
        Ok(())
    }

    /// Queue consent to interrupt only the inventory of this pending version.
    /// The serving lifecycle revalidates the inventory when it closes admission.
    pub fn confirm_update(&self, id: &str, confirmation: String) -> Result<(), InstallError> {
        let _transaction = self.installation_lock()?;
        let mut pending = self.waiting_update(id)?;
        pending.confirm(confirmation);
        self.write_pending(&pending)
    }

    /// Pin the candidate while closing the serving runtime's admission fence.
    pub fn reserve_restart(
        &self,
        decide: impl FnOnce(Option<&str>) -> bool,
        has_work: impl FnOnce() -> bool,
    ) -> Result<Option<String>, InstallError> {
        if !self.root().join(PENDING).exists() {
            // Even the no-pending fast path must validate selectors and records.
            self.guard_ordinary_pending()?;
            return Ok(None);
        }
        let Some(_transaction) = self.try_installation_lock()? else {
            return Ok(None);
        };
        let Some(pending) = self.read_pending()? else {
            return Ok(None);
        };
        reserve_update(
            pending,
            |pending| self.validate_restart_candidate(pending),
            |pending| self.write_pending(pending),
            decide,
            has_work,
        )
    }

    // Validate the actual candidate before reservation; no version probe or runtime start.
    fn validate_restart_candidate(&self, pending: &Pending) -> Result<(), InstallError> {
        self.require_previous(pending)?;
        self.pending_runtime(&pending.candidate)
            .and_then(|candidate| validate_runtime(&candidate))
    }

    /// Serializes ordinary idle exit with a writer staging the next bundle.
    /// On success the caller closes admission and releases its bundle lease
    /// within the transaction, so no prepared update loses its serving owner.
    pub fn stop_when_unstaged(&self, stop: impl FnOnce() -> bool) -> Result<bool, InstallError> {
        let Some(_transaction) = self.try_installation_lock()? else {
            return Ok(false);
        };
        if self
            .read_pending()?
            .is_some_and(|pending| pending.phase != Phase::Failed)
        {
            return Ok(false);
        }
        Ok(stop())
    }

    /// The runtime closed admission and released its projects. The installed
    /// binary stays usable until the final atomic switch of the current link.
    #[cfg(unix)]
    pub fn publish_restart(
        &self,
        id: &str,
        lease: RuntimeLease,
    ) -> Result<(File, File, PathBuf), InstallError> {
        let transaction = self.installation_lock()?;
        let mut pending = self.named_update(id, Phase::Retiring)?;
        self.require_previous(&pending)?;
        lease.release(self.root())?;
        let lease = self.require_restart_idle_installation()?;
        let executable = self.pending_runtime(id)?.server_binary();
        pending.phase = Phase::Booting;
        self.write_pending(&pending)?;
        if let Err(error) = self.publish(&pending) {
            self.record_failure(pending, &error)?;
            return Err(error);
        }
        lease
            .lock_shared()
            .map_err(|error| InstallError::io(self.root(), error))?;
        Ok((transaction, lease, executable))
    }

    /// The runtime closed admission and released its projects. Publish the
    /// staged generation and retain a shared serving lease during child boot.
    #[cfg(windows)]
    pub fn publish_restart(
        &self,
        id: &str,
        lease: RuntimeLease,
    ) -> Result<(InstallationTransaction, RuntimeLease, PathBuf), InstallError> {
        let transaction = self.installation_lock()?;
        let mut pending = self.named_update(id, Phase::Retiring)?;
        self.require_previous(&pending)?;
        lease.release(self.root())?;
        let mut idle = self.require_restart_idle_installation()?;
        let executable = self.pending_runtime(id)?.server_binary();
        pending.phase = Phase::Booting;
        self.write_pending(&pending)?;
        if let Err(error) = self.publish(&pending) {
            self.record_failure(pending, &error)?;
            return Err(error);
        }
        idle.downgrade_to_shared()?;
        Ok((
            InstallationTransaction { _lock: transaction },
            RuntimeLease(idle, Default::default()),
            executable,
        ))
    }

    #[cfg(unix)]
    fn require_restart_idle_installation(&self) -> Result<File, InstallError> {
        self.try_idle_installation()?.ok_or_else(|| {
            InstallError::new(
                "INSTALL_RUNTIME_BUSY",
                "Another runtime is serving the installation",
            )
        })
    }

    #[cfg(windows)]
    fn require_restart_idle_installation(&self) -> Result<windows_update::IdleLock, InstallError> {
        self.try_idle_installation()?.ok_or_else(|| {
            InstallError::new(
                "INSTALL_RUNTIME_BUSY",
                "Another runtime is serving the installation",
            )
        })
    }

    /// Finish only the candidate that has successfully opened its projects.
    pub fn finish_restart(&self, id: &str) -> Result<Option<String>, InstallError> {
        let _transaction = self.installation_lock()?;
        let pending = self.named_update(id, Phase::Booting)?;
        if self
            .active()
            .as_ref()
            .and_then(|active| runtime_id(active).ok())
            != Some(id)
        {
            return Err(update_changed());
        }
        self.pending_runtime(id)?.verify_image()?;
        let previous = pending
            .previous
            .as_deref()
            .map(|id| self.pending_runtime(id))
            .transpose()?;
        self.remove_pending()?;
        let _ = self.collect_garbage();
        Ok(previous.map(|runtime| runtime.record.version))
    }

    /// Restore the previous installation after launch or runtime initialization
    /// fails. Do not undo newer installation decisions.
    pub fn cancel_restart(&self, id: &str, reason: &str) -> Result<Option<PathBuf>, InstallError> {
        let _transaction = self.installation_lock()?;
        let mut pending = self
            .read_pending()?
            .filter(|pending| {
                pending.candidate == id
                    && matches!(
                        pending.phase,
                        Phase::Retiring | Phase::Booting | Phase::Failed
                    )
            })
            .ok_or_else(update_changed)?;
        let previous = pending
            .previous
            .as_deref()
            .map(|id| self.pending_runtime(id))
            .transpose()?;
        if self
            .active()
            .as_ref()
            .and_then(|active| runtime_id(active).ok())
            == Some(id)
        {
            self.restore_previous(&pending)?;
        } else {
            self.require_previous(&pending)?;
        }
        if let Some(previous) = &previous {
            previous.verify_image()?;
        }
        pending.fail_reason(reason.to_owned());
        self.write_pending(&pending)?;
        Ok(previous.map(|runtime| runtime.server_binary()))
    }

    fn publish(&self, pending: &Pending) -> Result<(), InstallError> {
        self.require_previous(pending)?;
        let candidate = self.pending_runtime(&pending.candidate)?;
        validate_publication_candidate(&candidate)?;
        let result = self
            .open_launcher_root()
            .map_err(StablePublishError::Launchers)
            .and_then(|root| self.publish_stable_candidate(&root, &candidate));
        match result {
            Ok(()) => Ok(()),
            Err(StablePublishError::Launchers(error)) => {
                if candidate.image_sha256.is_some() {
                    self.restore_image_launchers(pending)?;
                }
                Err(error)
            }
            Err(StablePublishError::Standby(error)) => Err(error),
            Err(StablePublishError::Current(error)) => {
                self.restore_standalone(pending)?;
                if candidate.image_sha256.is_some() {
                    self.restore_image_launchers(pending)?;
                }
                Err(error)
            }
        }
    }

    // One publisher ordering for the ordinary update and rollback owner.
    fn publish_stable_candidate(
        &self,
        root: &File,
        candidate: &Runtime,
    ) -> Result<(), StablePublishError> {
        self.write_launchers_at(root, &candidate.binary(LAUNCHER_BINARY), Launchers::Owner)
            .map_err(StablePublishError::Launchers)?;
        if candidate.record.kind == RuntimeKind::Standalone {
            self.switch_at(root, layout::STANDALONE, candidate)
                .map_err(StablePublishError::Standby)?;
        }
        self.switch_at(root, layout::CURRENT, candidate)
            .map_err(StablePublishError::Current)
    }

    fn restore_previous(&self, pending: &Pending) -> Result<(), InstallError> {
        let source = self.previous_launcher_source(pending)?;
        let root = if source.is_some() {
            self.open_launcher_root()?
        } else {
            match layout::open_root_directory(self.root()) {
                Ok(root) => root,
                Err(_)
                    if !self.root().exists()
                        && pending.previous.is_none()
                        && pending.standalone.is_none() =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        };
        self.restore_previous_at(&root, pending, source.as_ref())
    }

    // Restore the prior launchers and selectors in a single ordering.
    fn restore_previous_at(
        &self,
        root: &File,
        pending: &Pending,
        source: Option<&Runtime>,
    ) -> Result<(), InstallError> {
        if let Some(previous) = source {
            self.write_launchers_at(root, &previous.binary(LAUNCHER_BINARY), Launchers::Owner)?;
        }
        self.restore_standalone_at(root, pending)?;
        let prior = pending
            .previous
            .as_deref()
            .map(|id| self.pending_runtime(id))
            .transpose()?;
        self.restore_selector_at(root, layout::CURRENT, prior.as_ref())
    }

    fn previous_launcher_source(&self, pending: &Pending) -> Result<Option<Runtime>, InstallError> {
        if let Some(previous) = &pending.previous {
            let previous = self.pending_runtime(previous)?;
            // A linked generation cannot prove its former launcher bytes.
            // Preserve the existing linked Desktop rollback behavior.
            let replacing_with_image = self
                .pending_runtime(&pending.candidate)
                .is_ok_and(|candidate| candidate.image_sha256.is_some());
            if previous.image_sha256.is_some()
                || (previous.record.kind == RuntimeKind::Standalone && replacing_with_image)
            {
                validate_runtime(&previous)?;
                return Ok(Some(previous));
            }
        }
        Ok(None)
    }

    fn restore_image_launchers(&self, pending: &Pending) -> Result<(), InstallError> {
        if let Some(previous) = self.previous_launcher_source(pending)? {
            self.install_launchers(&previous.binary(LAUNCHER_BINARY), Launchers::Owner)?;
        }
        Ok(())
    }

    fn restore_standalone(&self, pending: &Pending) -> Result<(), InstallError> {
        let root = match layout::open_root_directory(self.root()) {
            Ok(root) => root,
            Err(_) if !self.root().exists() && pending.standalone.is_none() => {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        self.restore_standalone_at(&root, pending)
    }

    fn restore_standalone_at(&self, root: &File, pending: &Pending) -> Result<(), InstallError> {
        let standby = pending
            .standalone
            .as_deref()
            .map(|id| self.pending_runtime(id))
            .transpose()?;
        self.restore_selector_at(root, layout::STANDALONE, standby.as_ref())
    }

    fn require_previous(&self, pending: &Pending) -> Result<(), InstallError> {
        let active = self.active();
        if active.as_ref().and_then(|active| runtime_id(active).ok()) != pending.previous.as_deref()
        {
            return Err(update_changed());
        }
        if let Some(active) = active {
            active.verify_image()?;
        }
        Ok(())
    }

    fn waiting_update(&self, id: &str) -> Result<Pending, InstallError> {
        let pending = self.named_update(id, Phase::Waiting)?;
        self.require_previous(&pending)?;
        Ok(pending)
    }

    fn named_update(&self, id: &str, phase: Phase) -> Result<Pending, InstallError> {
        self.read_pending()?
            .filter(|pending| pending.candidate == id && pending.phase == phase)
            .ok_or_else(update_changed)
    }

    fn pending_runtime(&self, id: &str) -> Result<Runtime, InstallError> {
        if id.starts_with("standalone-") || id.starts_with("desktop-") {
            let path = self.runtime_dir(id);
            if path.file_name().and_then(|name| name.to_str()) == Some(id)
                && let Some(runtime) = self.read_runtime(path)
            {
                return Ok(runtime);
            }
        }
        Err(InstallError::new(
            "INSTALL_UPDATE_INVALID",
            "The staged installation is incomplete",
        ))
    }

    fn read_pending(&self) -> Result<Option<Pending>, InstallError> {
        self.read_pending_journal()
    }

    /// A peer cannot authenticate against a selector that is in flight.
    /// The replacement process itself can still select its launch image.
    pub(crate) fn guard_peer_selection(&self) -> Result<(), InstallError> {
        if self
            .read_pending()?
            .is_some_and(|p| matches!(p.phase, Phase::Retiring | Phase::Booting))
        {
            return Err(update_in_progress());
        }
        Ok(())
    }

    /// Validate the local selectors and installation records before serving.
    pub fn guard_ordinary_pending(&self) -> Result<(), InstallError> {
        self.read_pending()?;
        Ok(())
    }

    #[cfg(unix)]
    fn read_pending_journal(&self) -> Result<Option<Pending>, InstallError> {
        let Some(directory) = self.open_journal_directory()? else {
            return Ok(None);
        };
        self.read_pending_journal_at(&directory)
    }

    #[cfg(unix)]
    fn open_journal_directory(&self) -> Result<Option<File>, InstallError> {
        use std::os::unix::fs::OpenOptionsExt;
        match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.root())
        {
            Ok(directory) => Ok(Some(directory)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(InstallError::io(self.root(), error)),
        }
    }

    #[cfg(unix)]
    fn read_pending_journal_at(&self, directory: &File) -> Result<Option<Pending>, InstallError> {
        self.classify_installation_journal(directory)
    }

    // Bounded read of the ordinary journal through the held directory.
    #[cfg(unix)]
    fn read_journal_at(&self, directory: &File) -> Result<Option<Pending>, InstallError> {
        let path = self.root().join(PENDING);
        let name = CString::new(PENDING).expect("constant");
        let mut file = match open_at(
            directory,
            &name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        ) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                return Err(invalid_pending());
            }
            Err(error) => return Err(InstallError::io(&path, error)),
        };
        let before = file
            .metadata()
            .map_err(|error| InstallError::io(&path, error))?;
        if !before.is_file() || before.len() > MAX_PENDING_JOURNAL_BYTES as u64 {
            return Err(invalid_pending());
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_PENDING_JOURNAL_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| InstallError::io(&path, error))?;
        let pending = Pending::decode(&bytes)?;
        let after = open_at(
            directory,
            &name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
        .and_then(|file| file.metadata())
        .map_err(|error| InstallError::io(&path, error))?;
        if !same_journal_metadata(&before, &after)
            || !same_journal_metadata(
                &before,
                &file
                    .metadata()
                    .map_err(|error| InstallError::io(&path, error))?,
            )
        {
            return Err(invalid_pending());
        }
        Ok(Some(pending))
    }

    #[cfg(unix)]
    fn write_pending(&self, pending: &Pending) -> Result<(), InstallError> {
        let directory = open(self.root())?;
        self.read_pending_journal_at(&directory)?;
        self.write_pending_journal_at(&directory, pending)
    }

    // One durable ordinary journal writer, called under the installation lock.
    #[cfg(unix)]
    fn write_pending_journal_at(
        &self,
        directory: &File,
        pending: &Pending,
    ) -> Result<(), InstallError> {
        let root = self.root();
        let path = root.join(PENDING);
        let name = CString::new(PENDING).expect("constant");
        let temporary_name = format!(".{PENDING}.{}", layout::unique());
        let temporary = root.join(&temporary_name);
        let temporary_name = CString::new(temporary_name).expect("generated name");
        let bytes = serde_json::to_vec(pending)
            .map_err(|error| InstallError::new("INSTALL_UPDATE_INVALID", error.to_string()))?;
        if bytes.len() > MAX_PENDING_JOURNAL_BYTES {
            return Err(invalid_pending());
        }
        let mut file = open_at(
            directory,
            &temporary_name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o600,
        )
        .map_err(|error| InstallError::io(&temporary, error))?;
        let mut staged_identity = None;
        let result = (|| {
            file.write_all(&bytes)
                .and_then(|()| file.sync_all())
                .map_err(|error| InstallError::io(&temporary, error))?;
            let identity = crate::ObservedIdentity::from(
                &file
                    .metadata()
                    .map_err(|error| InstallError::io(&temporary, error))?,
            );
            staged_identity = Some(identity.clone());
            // SAFETY: both names are valid leaves of the held directory.
            if unsafe {
                libc::renameat(
                    directory.as_raw_fd(),
                    temporary_name.as_ptr(),
                    directory.as_raw_fd(),
                    name.as_ptr(),
                )
            } != 0
            {
                return Err(InstallError::io(&path, std::io::Error::last_os_error()));
            }
            directory
                .sync_all()
                .map_err(|error| InstallError::io(root, error))?;
            Ok(identity)
        })();
        if result.is_err()
            && crate::descriptor::require_same_open(&temporary, &file).is_ok_and(|actual| {
                staged_identity
                    .as_ref()
                    .is_none_or(|expected| crate::ObservedIdentity::from(&actual) == *expected)
            })
        {
            // SAFETY: the temporary leaf still identifies this transaction's
            // own created file, and any completed write remains exact. Never
            // remove a substituted or altered unknown journal.
            unsafe { libc::unlinkat(directory.as_raw_fd(), temporary_name.as_ptr(), 0) };
        }
        result.map(|_| ())
    }

    #[cfg(unix)]
    pub(crate) fn remove_pending(&self) -> Result<(), InstallError> {
        let Some(directory) = self.open_journal_directory()? else {
            return Ok(());
        };
        self.read_pending_journal_at(&directory)?;
        self.remove_pending_at(&directory).map(|_| ())
    }

    // The same descriptor unlink and durability barrier for ordinary and
    // exact prepared owner. The latter must require an actual removal.
    #[cfg(unix)]
    fn remove_pending_at(&self, directory: &File) -> Result<bool, InstallError> {
        let path = self.root().join(PENDING);
        let name = CString::new(PENDING).expect("constant");
        // SAFETY: the constant name is a leaf within this open directory.
        let removed = if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != ErrorKind::NotFound {
                return Err(InstallError::io(&path, error));
            }
            false
        } else {
            true
        };
        // Repeating a removal after a failed directory sync must still
        // make the recorded absence durable. Do not create an absent layout.
        directory
            .sync_all()
            .map_err(|error| InstallError::io(self.root(), error))?;
        Ok(removed)
    }

    pub(crate) fn promote_standalone(&self, name: &str) -> Result<(), InstallError> {
        self.guard_standby_change()?;
        let standby = self
            .standalone()
            .filter(|runtime| {
                runtime.record.kind == RuntimeKind::Standalone
                    && runtime.record.binaries.is_none()
                    && runtime.runs(name)
            })
            .ok_or_else(update_changed)?;
        // A pre-bridge standalone cannot replace a Client Only owner.
        // Retain the linked Desktop's pre-cutover launcher compatibility.
        if self
            .active()
            .is_some_and(|active| active.image_sha256.is_some())
        {
            if runtime_id(&standby)?.starts_with("desktop-")
                || (crate::BUNDLE_HAS_SSH_BRIDGE && !standby.record.ssh_bridge)
                || !crate::RUNTIME_BINARIES.into_iter().all(|name| {
                    let path = if name == crate::SERVER_BINARY {
                        standby.server_binary()
                    } else {
                        standby.binary(name)
                    };
                    layout::is_owned_executable(&path)
                })
            {
                return Err(update_changed());
            }
            parse_version(&standby.record.version)?;
            validate_publication_candidate(&standby)?;
        }
        self.activate(&standby)?;
        self.remove_pending()?;
        let _ = self.collect_garbage();
        Ok(())
    }

    pub(crate) fn guard_standby_change(&self) -> Result<(), InstallError> {
        require_standby_change(self.read_pending()?.as_ref())
    }

    pub(crate) fn pending_directories(&self) -> Result<Vec<PathBuf>, InstallError> {
        let Some(pending) = self.read_pending()? else {
            return Ok(Vec::new());
        };
        std::iter::once(pending.candidate)
            .chain(pending.previous)
            .chain(pending.standalone)
            .map(|id| self.pending_runtime(&id).map(|runtime| runtime.dir))
            .collect()
    }

    pub(crate) fn require_newer(
        &self,
        version: &str,
        kind: RuntimeKind,
    ) -> Result<(), InstallError> {
        let selected = parse_version(version)?;
        let pending = self
            .read_pending()?
            .as_ref()
            .and_then(applicable_pending)
            .map(|pending| self.pending_runtime(&pending.candidate))
            .transpose()?;
        require_newer_than(
            version,
            &selected,
            kind,
            [
                self.active().as_ref(),
                self.standalone().as_ref(),
                pending.as_ref(),
            ],
        )
    }

    fn record_failure(
        &self,
        mut pending: Pending,
        error: &InstallError,
    ) -> Result<(), InstallError> {
        pending.fail(error);
        self.write_pending(&pending)
    }
}

impl InspectionSource for Layout {
    fn is_empty(&self) -> Result<bool, InstallError> {
        let mut entries = match fs::read_dir(self.root()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return match fs::symlink_metadata(self.root()) {
                    Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
                    _ => Err(InstallError::io(self.root(), error)),
                };
            }
            Err(error) => return Err(InstallError::io(self.root(), error)),
        };
        let empty = entries
            .next()
            .transpose()
            .map_err(|error| InstallError::io(self.root(), error))?
            .is_none();
        if empty {
            // Empty through a substituted/symlinked root isn't a clean
            // installation. The ordinary nonempty path classifies pending.
            self.guard_ordinary_pending()?;
        }
        Ok(empty)
    }

    fn check_not_project(&self) -> Result<(), InstallError> {
        Layout::check_not_project(self)
    }

    fn link(&self, name: &str) -> Result<String, InstallError> {
        #[cfg(unix)]
        {
            let path = self.root().join(name);
            let target = fs::read_link(&path).map_err(|error| InstallError::io(&path, error))?;
            let dir = self.root().join(target);
            let id = dir
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|id| self.runtime_dir(id) == dir)
                .ok_or_else(|| {
                    InstallError::new("INVALID_RUNTIME", "Unrecognized installation link")
                })?;
            Ok(id.to_owned())
        }
        #[cfg(windows)]
        {
            let path = self.root().join(name);
            layout::windows_leaf::read_selector_id(self.root(), name)?
                .ok_or_else(|| InstallError::io(&path, std::io::Error::from(ErrorKind::NotFound)))
        }
    }

    fn pending(&self) -> Result<Option<Pending>, InstallError> {
        self.read_pending()
    }

    fn runtime(&self, id: &str) -> Result<RuntimeEvidence, InstallError> {
        let runtime = self.read_runtime_record(self.runtime_dir(id))?;
        Ok(RuntimeEvidence {
            has_cli: runtime.runs("svode"),
            has_mcp: runtime.runs("svode-mcp"),
            has_payload: runtime.has_payload(),
            has_server: runtime.runs_server(),
            record: runtime.record,
        })
    }
}

#[cfg(unix)]
pub(crate) fn open_at(
    directory: &File,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> std::io::Result<File> {
    // SAFETY: directory is valid for the duration of the call and name
    // is a NUL-terminated leaf. Open returns a new descriptor or -1.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    };
    if fd == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        // SAFETY: this descriptor was just opened and is owned by this call.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(unix)]
fn same_journal_metadata(before: &Metadata, after: &Metadata) -> bool {
    after.is_file()
        && (
            before.dev(),
            before.ino(),
            before.uid(),
            before.mode(),
            before.nlink(),
            before.size(),
            before.mtime(),
            before.mtime_nsec(),
            before.ctime(),
            before.ctime_nsec(),
        ) == (
            after.dev(),
            after.ino(),
            after.uid(),
            after.mode(),
            after.nlink(),
            after.size(),
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec(),
        )
}

#[cfg(unix)]
fn physical_directory(metadata: &Metadata) -> PhysicalDirectory {
    PhysicalDirectory {
        device: metadata.dev(),
        inode: metadata.ino(),
        uid: metadata.uid(),
        gid: metadata.gid(),
    }
}

pub(super) fn invalid_pending() -> InstallError {
    InstallError::new(
        "INSTALL_UPDATE_INVALID",
        "The pending installation is not a recognized regular journal",
    )
}

impl InstallError {
    /// Contention before a journal observation cannot prove a restart.
    pub fn without_observed_handoff(self) -> Self {
        if self.code == "INSTALL_UPDATE_IN_PROGRESS" {
            desktop_busy()
        } else {
            self
        }
    }
}

pub(crate) fn desktop_busy() -> InstallError {
    InstallError::new(
        "INSTALL_BUSY",
        "The installation is locked. Retry when it is free.",
    )
}

pub(super) fn update_changed() -> InstallError {
    InstallError::new(
        "INSTALL_UPDATE_CHANGED",
        "The pending installation changed. Read its current state and retry.",
    )
}

fn pending_status(pending: Pending, candidate: Runtime) -> PendingUpdate {
    pending.report(candidate.record)
}

fn interrupted_restart() -> InstallError {
    InstallError::new(
        "INSTALL_RESTART_INTERRUPTED",
        "The replacement runtime stopped during startup",
    )
}

enum StablePublishError {
    Launchers(InstallError),
    Standby(InstallError),
    Current(InstallError),
}

fn validate_publication_candidate(candidate: &Runtime) -> Result<(), InstallError> {
    validate_runtime(candidate)?;
    check_executable(&candidate.server_binary())
}

fn validate_runtime(runtime: &Runtime) -> Result<(), InstallError> {
    layout::check_installed(runtime)
}

fn check_executable(binary: &Path) -> Result<(), InstallError> {
    let mut child = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| InstallError::io(binary, error))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    Err(InstallError::new(
        "INSTALL_RUNTIME_START_FAILED",
        format!("{} failed its version check", binary.display()),
    ))
}

fn waiting_pending(
    candidate: &Runtime,
    previous: Option<&Runtime>,
    standby: Option<&Runtime>,
) -> Result<Pending, InstallError> {
    Ok(Pending {
        candidate: runtime_id(candidate)?.to_owned(),
        previous: previous.map(runtime_id).transpose()?.map(str::to_owned),
        standalone: standby.map(runtime_id).transpose()?.map(str::to_owned),
        phase: Phase::Waiting,
        confirmation: None,
        error: None,
    })
}

fn require_standby_change(pending: Option<&Pending>) -> Result<(), InstallError> {
    if pending.is_some_and(|pending| pending.phase != Phase::Failed) {
        return Err(InstallError::new(
            "INSTALL_UPDATE_IN_PROGRESS",
            "An active installation update is pending. Check its state before changing the standby bundle.",
        ));
    }
    Ok(())
}

fn applicable_pending(pending: &Pending) -> Option<&Pending> {
    (pending.phase != Phase::Failed).then_some(pending)
}

fn require_newer_than(
    version: &str,
    selected: &Version,
    kind: RuntimeKind,
    previous: [Option<&Runtime>; 3],
) -> Result<(), InstallError> {
    for previous in previous.into_iter().flatten() {
        if previous.record.kind == kind
            && selected
                .cmp_precedence(&parse_version(&previous.record.version)?)
                .is_lt()
        {
            return Err(InstallError::new(
                "INSTALL_DOWNGRADE",
                format!(
                    "Replacing Svode {} with {version} would downgrade the installation",
                    previous.record.version
                ),
            ));
        }
    }
    Ok(())
}

fn parse_version(version: &str) -> Result<Version, InstallError> {
    Version::parse(version).map_err(|error| {
        InstallError::new(
            "INVALID_RUNTIME",
            format!("Invalid Svode version {version}: {error}"),
        )
    })
}

fn runtime_id(runtime: &Runtime) -> Result<&str, InstallError> {
    runtime
        .dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(update_changed)
}

#[cfg(unix)]
fn open(path: &Path) -> Result<File, InstallError> {
    File::open(path).map_err(|error| InstallError::io(path, error))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn selection_after_publication_does_not_wait_for_an_inherited_descriptor() {
        let directory = tempfile::tempdir().unwrap();
        let layout = Layout::at(directory.path().join(".svode"));
        let transaction = PublicationLock(layout.installation_lock().unwrap());
        let inherited = transaction.0.try_clone().unwrap();
        assert!(layout.try_shared_installation_lock().is_err());
        drop(transaction);
        let reader = layout.try_shared_installation_lock().unwrap();
        drop(inherited);
        assert!(layout.try_installation_lock().unwrap().is_none());
        drop(reader);
    }

    #[test]
    fn failed_pending_rename_leaves_no_progress_and_write_can_repeat() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout::at(tmp.path().join(".svode"));
        fs::create_dir(layout.root()).unwrap();
        let path = layout.root().join(PENDING);
        // Force a real filesystem rename failure after the temporary file
        // has been written. The helper must not remove an unrelated object.
        fs::create_dir(&path).unwrap();
        let _transaction = layout.installation_lock().unwrap();
        let pending = Pending {
            candidate: "standalone-next".to_owned(),
            previous: None,
            standalone: None,
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
        };
        assert_eq!(
            layout
                .write_pending_journal_at(&open(layout.root()).unwrap(), &pending)
                .unwrap_err()
                .code,
            "INSTALL_IO_ERROR"
        );
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(layout.root()).unwrap().count(), 1);
        fs::remove_dir(&path).unwrap();
        layout
            .write_pending_journal_at(&open(layout.root()).unwrap(), &pending)
            .unwrap();
        assert_eq!(
            layout.read_pending().unwrap().unwrap().candidate,
            "standalone-next"
        );
        assert_eq!(fs::read_dir(layout.root()).unwrap().count(), 1);
    }

    #[test]
    fn releasing_a_retiring_lease_preserves_independent_runtime_fences() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let retiring = open(root).unwrap();
        retiring.lock_shared().unwrap();
        // A child between fork and exec can still hold a duplicate of the
        // retiring runtime's open file description.
        let inherited = retiring.try_clone().unwrap();
        let other = open(root).unwrap();
        other.lock_shared().unwrap();
        let next = open(root).unwrap();
        assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));

        RuntimeLease(retiring, Default::default())
            .release(root)
            .unwrap();
        assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));
        other.unlock().unwrap();
        assert!(next.try_lock().is_ok());
        drop(inherited);
    }
}
