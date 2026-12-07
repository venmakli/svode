//! Durable installation updates shared by the launcher and the serving host.

use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::host_inspection::{
    HostInstallation, InspectionSource, Pending, Phase, RuntimeEvidence, inspect_installation,
    reserve_update, update_in_progress,
};
use crate::layout::{self, Launchers, Layout, Runtime};
use crate::{InstallError, LAUNCHER_BINARY, PendingUpdate, RuntimeKind, RuntimeRecord};

const PENDING: &str = "pending-install.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallStatus {
    pub active: Option<RuntimeRecord>,
    pub active_id: Option<String>,
    pub pending: Option<PendingUpdate>,
}

/// Prevents a launcher from switching the serving installation under a process.
pub struct RuntimeLease(File);

impl RuntimeLease {
    fn release(self, root: &Path) -> Result<(), InstallError> {
        // Closing our descriptor alone can leave the shared lock held by
        // a child that inherited it between fork and exec.
        self.0
            .unlock()
            .map_err(|error| InstallError::io(root, error))
    }
}

pub enum ServingBundle {
    External,
    Installed(RuntimeLease),
    Replaced(PathBuf),
}

impl Layout {
    /// Serialize ownership and pointer changes even while the installation is
    /// absent or being removed. Locking the containing directory leaves no
    /// separate lock file after uninstall.
    pub(crate) fn installation_lock(&self) -> Result<File, InstallError> {
        let directory = self.root().parent().unwrap_or(self.root());
        let file = open(directory)?;
        file.lock()
            .map_err(|error| InstallError::io(directory, error))?;
        Ok(file)
    }

    fn try_installation_lock(&self) -> Result<Option<File>, InstallError> {
        let directory = self.root().parent().unwrap_or(self.root());
        let file = open(directory)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(InstallError::io(directory, error)),
        }
    }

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
        let file = open(self.root())?;
        file.lock_shared()
            .map_err(|error| InstallError::io(self.root(), error))?;
        Ok(ServingBundle::Installed(RuntimeLease(file)))
    }

    pub fn install_status(&self) -> Result<InstallStatus, InstallError> {
        let _transaction = self.installation_lock()?;
        self.recover_abandoned_restart()?;
        let active = self.active();
        let active_id = active
            .as_ref()
            .map(runtime_id)
            .transpose()?
            .map(str::to_owned);
        let pending = self
            .read_pending()?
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

    /// Take a coherent snapshot without running either bundle or recovering an update.
    pub fn inspect_installation(&self) -> Result<HostInstallation, InstallError> {
        let directory = self.root().parent().unwrap_or(self.root());
        let transaction = open(directory)?;
        transaction.try_lock_shared().map_err(|error| match error {
            TryLockError::WouldBlock => update_in_progress(),
            TryLockError::Error(error) => InstallError::io(directory, error),
        })?;

        inspect_installation(self)
    }

    /// An explicit start or update can recover a pending operation after the
    /// former runtime is gone. A live instance always owns its own retirement.
    pub fn apply_idle_update(&self) -> Result<bool, InstallError> {
        let _transaction = self.installation_lock()?;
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
        if let Err(error) = self.publish(&pending) {
            self.record_failure(pending, &error)?;
            return Err(error);
        }
        self.remove_pending()?;
        let _ = self.collect_garbage();
        Ok(true)
    }

    /// Stage a complete candidate and switch it immediately only if no
    /// process holds the active installation.
    pub(crate) fn stage_update(&self, candidate: &Runtime) -> Result<bool, InstallError> {
        let idle = self.try_idle_installation()?;
        let pending = Pending {
            candidate: runtime_id(candidate)?.to_owned(),
            previous: self
                .active()
                .as_ref()
                .map(runtime_id)
                .transpose()?
                .map(str::to_owned),
            standalone: self
                .standalone()
                .as_ref()
                .map(runtime_id)
                .transpose()?
                .map(str::to_owned),
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
        };
        self.write_pending(&pending)?;
        if let Some(_idle) = idle {
            if let Err(error) = self.publish(&pending) {
                self.record_failure(pending, &error)?;
                return Err(error);
            }
            self.remove_pending()?;
            let _ = self.collect_garbage();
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

    pub(crate) fn has_desktop_update(&self) -> Result<bool, InstallError> {
        self.read_pending()?
            .filter(|pending| pending.phase != Phase::Failed)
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
        pending.confirmation = Some(confirmation);
        self.write_pending(&pending)
    }

    /// Pin the candidate while closing the serving runtime's admission fence.
    pub fn reserve_restart(
        &self,
        decide: impl FnOnce(Option<&str>) -> bool,
        has_work: impl FnOnce() -> bool,
    ) -> Result<Option<String>, InstallError> {
        if !self.root().join(PENDING).exists() {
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
            |pending| {
                self.require_previous(pending)?;
                self.pending_runtime(&pending.candidate)
                    .and_then(|candidate| validate_runtime(&candidate))
            },
            |pending| self.write_pending(pending),
            decide,
            has_work,
        )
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
    pub fn publish_restart(
        &self,
        id: &str,
        lease: RuntimeLease,
    ) -> Result<(File, File, PathBuf), InstallError> {
        let transaction = self.installation_lock()?;
        let mut pending = self.named_update(id, Phase::Retiring)?;
        self.require_previous(&pending)?;
        lease.release(self.root())?;
        let lease = self.try_idle_installation()?.ok_or_else(|| {
            InstallError::new(
                "INSTALL_RUNTIME_BUSY",
                "Another runtime is serving the installation",
            )
        })?;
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
        pending.phase = Phase::Failed;
        pending.confirmation = None;
        pending.error = Some(reason.to_owned());
        self.write_pending(&pending)?;
        Ok(previous.map(|runtime| runtime.server_binary()))
    }

    fn publish(&self, pending: &Pending) -> Result<(), InstallError> {
        self.require_previous(pending)?;
        let candidate = self.pending_runtime(&pending.candidate)?;
        validate_runtime(&candidate)?;
        check_executable(&candidate.server_binary())?;
        let launchers =
            self.install_launchers(&candidate.binary(LAUNCHER_BINARY), Launchers::Owner);
        if let Err(error) = launchers {
            if candidate.image_sha256.is_some() {
                self.restore_image_launchers(pending)?;
            }
            return Err(error);
        }
        if candidate.record.kind == RuntimeKind::Standalone {
            self.set_standalone(&candidate)?;
        }
        if let Err(error) = self.activate(&candidate) {
            self.restore_standalone(pending)?;
            if candidate.image_sha256.is_some() {
                self.restore_image_launchers(pending)?;
            }
            return Err(error);
        }
        Ok(())
    }

    fn restore_previous(&self, pending: &Pending) -> Result<(), InstallError> {
        self.restore_image_launchers(pending)?;
        self.restore_standalone(pending)?;
        match &pending.previous {
            Some(previous) => self.activate(&self.pending_runtime(previous)?),
            None => self.remove_active_link(),
        }
    }

    fn restore_image_launchers(&self, pending: &Pending) -> Result<(), InstallError> {
        if let Some(previous) = &pending.previous {
            let previous = self.pending_runtime(previous)?;
            // A linked generation cannot prove its former launcher bytes.
            // Leave legacy rollback behavior to its existing transition.
            let replacing_with_image = self
                .pending_runtime(&pending.candidate)
                .is_ok_and(|candidate| candidate.image_sha256.is_some());
            if previous.image_sha256.is_some()
                || (previous.record.kind == RuntimeKind::Standalone && replacing_with_image)
            {
                validate_runtime(&previous)?;
                self.install_launchers(&previous.binary(LAUNCHER_BINARY), Launchers::Owner)?;
            }
        }
        Ok(())
    }

    fn restore_standalone(&self, pending: &Pending) -> Result<(), InstallError> {
        match &pending.standalone {
            Some(previous) => self.set_standalone(&self.pending_runtime(previous)?),
            None => self.remove_standalone_link(),
        }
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
        let path = self.root().join(PENDING);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| InstallError::new("INSTALL_UPDATE_INVALID", error.to_string())),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(InstallError::io(&path, error)),
        }
    }

    fn write_pending(&self, pending: &Pending) -> Result<(), InstallError> {
        let path = self.root().join(PENDING);
        let temporary = path.with_extension("next");
        let bytes = serde_json::to_vec(pending)
            .map_err(|error| InstallError::new("INSTALL_UPDATE_INVALID", error.to_string()))?;
        fs::write(&temporary, bytes).map_err(|error| InstallError::io(&temporary, error))?;
        fs::rename(&temporary, &path).map_err(|error| InstallError::io(&path, error))
    }

    pub(crate) fn remove_pending(&self) -> Result<(), InstallError> {
        let path = self.root().join(PENDING);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(InstallError::io(&path, error))
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn promote_standalone(&self, name: &str) -> Result<(), InstallError> {
        if let Some(pending) = self.read_pending()? {
            self.recover_restart(pending)?;
        }
        let standby = self
            .standalone()
            .filter(|runtime| runtime.runs(name))
            .ok_or_else(update_changed)?;
        self.activate(&standby)?;
        self.remove_pending()
    }

    pub(crate) fn guard_standby_change(&self) -> Result<(), InstallError> {
        if self
            .read_pending()?
            .is_some_and(|pending| pending.phase != Phase::Failed)
        {
            return Err(InstallError::new(
                "INSTALL_UPDATE_IN_PROGRESS",
                "An active installation update is pending. Check its state before changing the standby bundle.",
            ));
        }
        Ok(())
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
            .filter(|pending| pending.phase != Phase::Failed)
            .map(|pending| self.pending_runtime(&pending.candidate))
            .transpose()?;
        for previous in [self.active(), self.standalone(), pending]
            .into_iter()
            .flatten()
        {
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
        Ok(entries
            .next()
            .transpose()
            .map_err(|error| InstallError::io(self.root(), error))?
            .is_none())
    }

    fn check_not_project(&self) -> Result<(), InstallError> {
        Layout::check_not_project(self)
    }

    fn link(&self, name: &str) -> Result<String, InstallError> {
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

fn update_changed() -> InstallError {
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

fn open(path: &Path) -> Result<File, InstallError> {
    File::open(path).map_err(|error| InstallError::io(path, error))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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

        RuntimeLease(retiring).release(root).unwrap();
        assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));
        other.unlock().unwrap();
        assert!(next.try_lock().is_ok());
        drop(inherited);
    }
}
