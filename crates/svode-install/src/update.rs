//! Durable installation updates shared by the launcher and the serving host.

use std::ffi::{CStr, CString};
use std::fs::{self, File, Metadata, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::host_inspection::{
    HostInstallation, InspectionSource, MAX_PENDING_JOURNAL_BYTES, Pending, PendingJournal, Phase,
    RuntimeEvidence, inspect_installation, reserve_update, update_in_progress,
};
use crate::layout::{self, Launchers, Layout, Runtime};
use crate::legacy_transition::{
    LegacyBootBoundary, LegacyBootObservation, LegacyCandidate, LegacyCatalogReceipt,
    LegacyConfigTargetBinding, LegacyLayoutIdentity, LegacyPendingRecord, LegacyRetiredInventory,
    LegacyTransition, LegacyTransitionBinding, LegacyTransitionProgress, PhysicalDirectory,
    UNSEALED_CONTINUITY, boot_observation_changed, continuity_seal_changed, receipt_changed,
};
use crate::{
    BUNDLE_HAS_SSH_BRIDGE, DesktopRuntime, InstallError, LAUNCHER_BINARY, PendingUpdate,
    RuntimeKind, RuntimeRecord,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::{
    StoredLegacyTransitionCatalog, candidate_tree::CandidateTreeObservation,
    release_catalog::VerifiedDesktopReleaseCatalog,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod legacy_permission_receipt;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use legacy_permission_receipt::{
    LegacyCatalogOrigin, LegacyConfigTargetProvider, LegacyReceiptPreparation,
    LegacyReceiptProvider, LegacyReceiptScope,
};

pub(crate) const PENDING: &str = "pending-install.json";
mod legacy_completion;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod ordinary_removal;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use legacy_completion::{PreparedHistoricalInheritedOrigin, guard_effective_account_ingress};

/// A transient leaf owned only by the same durable journal writer. A
/// historical re-observation may tolerate this exact file, not any prefix
/// or caller-provided name.
#[allow(
    dead_code,
    reason = "only the prepared native historical owner reads this writer evidence"
)]
struct StagedJournal<'a> {
    name: &'a CStr,
    file: &'a File,
    bytes: &'a [u8],
    identity: &'a crate::ObservedIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalSlot {
    Pending,
    Completed,
}

impl JournalSlot {
    pub(crate) fn leaf(self) -> &'static str {
        match self {
            Self::Pending => PENDING,
            Self::Completed => legacy_completion::COMPLETED_RECEIPT,
        }
    }
}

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

    fn try_shared_installation_lock(&self) -> Result<File, InstallError> {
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
        let pending = waiting_pending(
            candidate,
            self.active().as_ref(),
            self.standalone().as_ref(),
        )?;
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
            // Retain the ordinary no-pending fast path and existing
            // nonblocking lock behavior, but missing legacy evidence is
            // not a clean idle installation.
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

    // The same actual native validation used before ordinary and prepared
    // historical reservation. No version probe or runtime start here.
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

    fn require_restart_idle_installation(&self) -> Result<File, InstallError> {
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
            .and_then(|root| {
                self.publish_stable_candidate(
                    &root,
                    &candidate,
                    &mut layout::OrdinaryStableObserver,
                )
            });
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

    // One actual publisher ordering; ordinary recovery retains its prior
    // error handling, prepared history retains unknown evidence instead.
    fn publish_stable_candidate(
        &self,
        root: &File,
        candidate: &Runtime,
        observer: &mut impl layout::StableLeafObserver,
    ) -> Result<(), StablePublishError> {
        self.install_launchers_observed(
            root,
            &candidate.binary(LAUNCHER_BINARY),
            Launchers::Owner,
            observer,
        )
        .map_err(StablePublishError::Launchers)?;
        if candidate.record.kind == RuntimeKind::Standalone {
            self.switch_observed(root, layout::STANDALONE, candidate, observer)
                .map_err(StablePublishError::Standby)?;
        }
        self.switch_observed(root, layout::CURRENT, candidate, observer)
            .map_err(StablePublishError::Current)
    }

    fn restore_previous(&self, pending: &Pending) -> Result<(), InstallError> {
        let source = self.previous_launcher_source(pending)?;
        let root = if source.is_some() {
            self.open_launcher_root()?
        } else {
            match File::open(self.root()) {
                Ok(root) => root,
                Err(error)
                    if error.kind() == ErrorKind::NotFound
                        && pending.previous.is_none()
                        && pending.standalone.is_none() =>
                {
                    return Ok(());
                }
                Err(error) => return Err(InstallError::io(self.root(), error)),
            }
        };
        self.restore_previous_observed(
            &root,
            pending,
            source.as_ref(),
            &mut layout::OrdinaryStableObserver,
        )
    }

    // One actual prior restoration ordering, shared by ordinary restart
    // rollback and the exact prepared owner. The observer can prove an
    // already-correct selector without manufacturing another selection.
    fn restore_previous_observed(
        &self,
        root: &File,
        pending: &Pending,
        source: Option<&Runtime>,
        observer: &mut impl layout::StableLeafObserver,
    ) -> Result<(), InstallError> {
        if let Some(previous) = source {
            self.install_launchers_observed(
                root,
                &previous.binary(LAUNCHER_BINARY),
                Launchers::Owner,
                observer,
            )?;
        }
        self.restore_standalone_observed(root, pending, observer)?;
        let prior = pending
            .previous
            .as_deref()
            .map(|id| self.pending_runtime(id))
            .transpose()?;
        self.restore_selector_observed(root, layout::CURRENT, prior.as_ref(), observer)
    }

    fn previous_launcher_source(&self, pending: &Pending) -> Result<Option<Runtime>, InstallError> {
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
        let root = match File::open(self.root()) {
            Ok(root) => root,
            Err(error) if error.kind() == ErrorKind::NotFound && pending.standalone.is_none() => {
                return Ok(());
            }
            Err(error) => return Err(InstallError::io(self.root(), error)),
        };
        self.restore_standalone_observed(&root, pending, &mut layout::OrdinaryStableObserver)
    }

    fn restore_standalone_observed(
        &self,
        root: &File,
        pending: &Pending,
        observer: &mut impl layout::StableLeafObserver,
    ) -> Result<(), InstallError> {
        let standby = pending
            .standalone
            .as_deref()
            .map(|id| self.pending_runtime(id))
            .transpose()?;
        self.restore_selector_observed(root, layout::STANDALONE, standby.as_ref(), observer)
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

    /// Begin or resume planning the first legacy transition under the same
    /// lock and in the same journal as ordinary installation updates. The
    /// inputs must reflect trusted source/host/account inspection by the
    /// installing owner. No part of this operation retires a path or grants
    /// permission to serve. The returned value is recorded progress only.
    pub fn begin_legacy_transition(
        &self,
        binding: &LegacyTransitionBinding,
        expected_retired: &LegacyRetiredInventory,
    ) -> Result<LegacyTransitionProgress, InstallError> {
        self.begin_legacy_transition_with(binding, expected_retired, |_| Ok(None))
    }

    /// Persist the exact verified catalog and full-tree observation in the
    /// first legacy-transition journal, before any destructive changes. The
    /// supplied catalog must come from the trusted native guard's official
    /// acquisition and recent complete source proof; the installer has no
    /// network caller, publisher authority or permission to admit work.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn begin_legacy_transition_with_receipt(
        &self,
        binding: &LegacyTransitionBinding,
        expected_retired: &LegacyRetiredInventory,
        desktop: &DesktopRuntime<'_>,
        catalog: &VerifiedDesktopReleaseCatalog,
        observed: &CandidateTreeObservation,
    ) -> Result<LegacyTransitionProgress, InstallError> {
        self.begin_legacy_transition_with(binding, expected_retired, |identity| {
            LegacyCatalogReceipt::new(
                binding,
                identity,
                expected_retired,
                desktop,
                catalog,
                observed,
            )
            .map(Some)
        })
    }

    /// Read-only recovery for an exact pending transition. A missing receipt
    /// in an existing journal is not a reason to fetch again, and a decoded
    /// receipt is not installed-source or publisher authorization. The
    /// native guard must freshly recompare the returned catalog and then
    /// require the same receipt under the transition lock.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn load_legacy_transition_receipt(
        &self,
        binding: &LegacyTransitionBinding,
        expected_retired: &LegacyRetiredInventory,
    ) -> Result<Option<StoredLegacyTransitionCatalog>, InstallError> {
        self.read_legacy_transition_receipt(Some((binding, expected_retired)))
    }

    /// Recover the recorded intent of a pending receipt-bearing transition
    /// after its former live paths may already have been retired. This
    /// validates the local record and held physical layout only; recorded
    /// progress and identities must not be treated as fresh observations.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn inspect_legacy_transition_receipt(
        &self,
    ) -> Result<Option<StoredLegacyTransitionCatalog>, InstallError> {
        self.read_legacy_transition_receipt(None)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn read_legacy_transition_receipt(
        &self,
        expected: Option<(&LegacyTransitionBinding, &LegacyRetiredInventory)>,
    ) -> Result<Option<StoredLegacyTransitionCatalog>, InstallError> {
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let identity = self.legacy_layout_identity(&transaction, &idle)?;
        if let Some((binding, inventory)) = expected {
            binding.validate()?;
            inventory.validate()?;
        }
        let result = match self.read_pending_journal_at(&idle)? {
            None => None,
            Some(PendingJournal::Ordinary(_)) => return Err(update_in_progress()),
            Some(PendingJournal::Legacy(record)) => {
                let transition = record.legacy_transition;
                let (binding, inventory) =
                    expected.unwrap_or((&transition.binding, &transition.expected_retired));
                transition.require_exact(binding, &identity, inventory)?;
                Some(
                    transition
                        .catalog_receipt
                        .as_ref()
                        .ok_or_else(receipt_changed)?
                        .reopen(binding, &identity, inventory, transition.progress)?,
                )
            }
        };
        if self.legacy_layout_identity(&transaction, &idle)? != identity {
            return Err(legacy_layout_changed());
        }
        Ok(result)
    }

    fn begin_legacy_transition_with(
        &self,
        binding: &LegacyTransitionBinding,
        expected_retired: &LegacyRetiredInventory,
        receive: impl FnOnce(
            &LegacyLayoutIdentity,
        ) -> Result<Option<LegacyCatalogReceipt>, InstallError>,
    ) -> Result<LegacyTransitionProgress, InstallError> {
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let identity = self.legacy_layout_identity(&transaction, &idle)?;
        binding.validate()?;
        expected_retired.validate()?;
        let transition = match self.read_pending_journal_at(&idle)? {
            None => {
                let receipt = receive(&identity)?;
                let mut transition =
                    LegacyTransition::new(binding.clone(), identity, expected_retired.clone());
                transition.bind_catalog_receipt(receipt)?;
                transition
            }
            Some(PendingJournal::Ordinary(_)) => return Err(update_in_progress()),
            Some(PendingJournal::Legacy(record)) => {
                let transition = record.legacy_transition;
                transition.require_exact(binding, &identity, expected_retired)?;
                // Existing receipt-less preparations cannot be promoted
                // into this path, and no receipt may be replaced or dropped.
                if transition.catalog_receipt != receive(&identity)? {
                    return Err(receipt_changed());
                }
                transition
            }
        };
        let progress = transition.progress;
        // A repeated attempt also crosses the durable write barrier; a
        // previous failed directory sync may have left the record visible.
        self.write_legacy_transition(&transaction, &idle, transition)?;
        Ok(progress)
    }

    /// Stage an immutable candidate in an existing exact Retiring intent.
    /// The source and intent come from the trusted installing owner; this
    /// operation neither recognizes a supported installed legacy package
    /// nor proves that its processes have drained. It never selects a
    /// runtime, edits launchers, or retires legacy paths.
    pub fn prepare_legacy_candidate(
        &self,
        binding: &LegacyTransitionBinding,
        expected_retired: &LegacyRetiredInventory,
        desktop: &DesktopRuntime<'_>,
    ) -> Result<Runtime, InstallError> {
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let identity = self.legacy_layout_identity(&transaction, &idle)?;
        let Some(PendingJournal::Legacy(pending)) = self.read_pending_journal_at(&idle)? else {
            return Err(update_changed());
        };
        let transition = pending.legacy_transition;
        transition.require_exact(binding, &identity, expected_retired)?;
        self.prepare_legacy_candidate_locked(
            &transaction,
            &idle,
            transition,
            desktop,
            |_, _| Ok(()),
        )
        .map(|(runtime, _)| runtime)
    }

    // The guarded path additionally checks the durable journal and actual
    // source around each stage, including the exact local proposed topology
    // before recording it. The old explicit preparation API has no proof.
    fn prepare_legacy_candidate_locked(
        &self,
        transaction: &File,
        idle: &File,
        transition: LegacyTransition,
        desktop: &DesktopRuntime<'_>,
        mut verify: impl FnMut(&LegacyTransition, &LegacyTransition) -> Result<(), InstallError>,
    ) -> Result<(Runtime, LegacyTransition), InstallError> {
        let identity = &transition.layout;
        if transition.progress != LegacyTransitionProgress::Retiring
            || transition.stable_retirement.is_some()
        {
            return Err(update_changed());
        }
        parse_version(desktop.version)?;
        if !desktop.binaries.is_absolute() || !desktop.payload.is_absolute() {
            return Err(update_changed());
        }
        if let Some(receipt) = &transition.catalog_receipt {
            receipt.require_image_location(desktop.version, desktop.binaries, desktop.payload)?;
        }
        if let Some(candidate) = &transition.candidate
            && (candidate.version != desktop.version
                || candidate.binaries != desktop.binaries
                || candidate.payload != desktop.payload)
        {
            return Err(update_changed());
        }

        verify(&transition, &transition)?;
        let expected = &transition.binding.candidate_content_sha256;
        layout::check_source(desktop.binaries, desktop.payload)?;
        if desktop.immutable_image_sha256()? != *expected {
            return Err(legacy_candidate_changed());
        }
        let record = RuntimeRecord {
            kind: RuntimeKind::Desktop,
            version: desktop.version.to_owned(),
            binaries: Some(desktop.binaries.to_owned()),
            ssh_bridge: BUNDLE_HAS_SSH_BRIDGE,
            legacy_lineage_sha256: transition.migration_lineage_sha256.clone(),
        };

        if self.legacy_layout_identity(transaction, idle)? != *identity {
            return Err(legacy_layout_changed());
        }
        let runtimes = self.legacy_runtime_parent(idle, transition.candidate.is_none())?;
        let dir = match &transition.candidate {
            Some(candidate) => self.runtime_dir(&candidate.id),
            None => {
                // Each attempt creates a fresh generation; never adopt an
                // unbound leftover merely because its content matches.
                self.create_runtime(
                    &record,
                    Some(expected),
                    layout::RuntimeDirectoryMode::Owned,
                    |dir| {
                        crate::image::fill(
                            dir,
                            desktop.binaries,
                            desktop.payload,
                            expected,
                            layout::RuntimeDirectoryMode::Owned,
                        )
                    },
                )?
                .dir
            }
        };
        self.require_legacy_runtime_parent(&runtimes)?;
        self.require_unselected_candidate(&dir)?;
        crate::image::sync_unpublished_candidate(&dir)?;
        runtimes
            .sync_all()
            .map_err(|error| InstallError::io(&self.root().join(layout::RUNTIMES), error))?;
        let runtime = self.read_runtime_record(dir)?;
        layout::verify_unpublished_image(&runtime, &record, expected)?;
        if desktop.immutable_image_sha256()? != *expected {
            return Err(legacy_candidate_changed());
        }
        self.require_unselected_candidate(&runtime.dir)?;
        self.require_legacy_runtime_parent(&runtimes)?;
        let mut proposed = transition.clone();
        proposed.candidate = Some(LegacyCandidate {
            id: runtime_id(&runtime)?.to_owned(),
            version: desktop.version.to_owned(),
            binaries: desktop.binaries.to_owned(),
            payload: desktop.payload.to_owned(),
        });
        proposed.validate()?;
        verify(&transition, &proposed)?;
        // Sync candidate files and containing directories before binding
        // the generation in the exact same persistent transaction record.
        // A crash before the rename leaves only an unreachable generation.
        self.write_legacy_transition(transaction, idle, proposed.clone())?;
        verify(&proposed, &proposed)?;
        self.require_legacy_runtime_parent(&runtimes)?;
        self.require_unselected_candidate(&runtime.dir)?;
        Ok((runtime, proposed))
    }

    /// Prepare the known legacy stable namespace for strict retirement.
    /// Only the trusted in-process native installation owner may invoke
    /// this explicit transition step, and independently verify the entire
    /// observation (including source and known-live refusal) before and
    /// after mode normalization. No source provenance, historical drain,
    /// journal, boot or publication authority is returned.
    pub fn normalize_legacy_stable_permissions(
        &self,
        desktop: &DesktopRuntime<'_>,
        verify_source: impl FnMut(&crate::LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<LegacyRetiredInventory, InstallError> {
        parse_version(desktop.version)?;
        if !desktop.binaries.is_absolute() || !desktop.payload.is_absolute() {
            return Err(update_changed());
        }
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        if self.read_pending_journal_at(&idle)?.is_some() {
            return Err(update_in_progress());
        }
        let inventory = crate::legacy_permissions::normalize(
            self,
            desktop,
            &transaction,
            &idle,
            verify_source,
        )?;
        self.legacy_layout_identity(&transaction, &idle)?;
        // This exact inventory was read between the authorized final
        // observation and its reread. Do not replace it with a new,
        // unobserved inventory from a nonparticipating legacy writer.
        Ok(inventory)
    }

    /// Observe the exact legacy v0.0.11 stable namespace before binding an
    /// installation transition. Candidate origin is checked against the
    /// actual current linked Desktop record. This does not verify the old
    /// installed package or its process generations.
    pub fn inspect_legacy_stable_retirement(
        &self,
        desktop: &DesktopRuntime<'_>,
    ) -> Result<LegacyRetiredInventory, InstallError> {
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let identity = self.legacy_layout_identity(&transaction, &idle)?;
        if self.read_pending_journal_at(&idle)?.is_some() {
            return Err(update_in_progress());
        }
        let plan = crate::legacy_retirement::inspect(self, desktop.binaries, None)?;
        if self.legacy_layout_identity(&transaction, &idle)? != identity {
            return Err(legacy_layout_changed());
        }
        crate::legacy_retirement::inventory(&plan)
    }

    /// Observe the strict retirement inventory tied to the officially
    /// released old launcher copies and copied payload. The same read-only
    /// permission observation recognizes the exact old link-only record and
    /// its origin. A returned inventory only binds this preserved subset;
    /// it is not proof of the historical installed main or of cessation.
    pub fn inspect_released_legacy_stable_retirement(
        &self,
        desktop: &DesktopRuntime<'_>,
    ) -> Result<LegacyRetiredInventory, InstallError> {
        parse_version(desktop.version)?;
        if !desktop.binaries.is_absolute() || !desktop.payload.is_absolute() {
            return Err(update_changed());
        }
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let identity = self.legacy_layout_identity(&transaction, &idle)?;
        if self.read_pending_journal_at(&idle)?.is_some() {
            return Err(update_in_progress());
        }
        let inventory = crate::legacy_permissions::inspect_released_retirement(
            self,
            desktop,
            &transaction,
            &idle,
        )?;
        if self.legacy_layout_identity(&transaction, &idle)? != identity {
            return Err(legacy_layout_changed());
        }
        Ok(inventory)
    }

    /// Retire only a complete and exactly bound stable namespace from the
    /// supported legacy layout. The trusted native installation owner must
    /// independently verify installed source and refuse known live work in
    /// verify_source; its successful return is not a whole-work drain proof.
    /// RetiredTopology is physical retirement progress only. The pending
    /// record continues to block publication, including after this method.
    pub fn retire_legacy_stable_namespace(
        &self,
        binding: &LegacyTransitionBinding,
        expected: &LegacyRetiredInventory,
        mut verify_source: impl FnMut() -> Result<(), InstallError>,
    ) -> Result<(), InstallError> {
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let identity = self.legacy_layout_identity(&transaction, &idle)?;
        let Some(PendingJournal::Legacy(record)) = self.read_pending_journal_at(&idle)? else {
            return Err(update_changed());
        };
        let transition = record.legacy_transition;
        transition.require_exact(binding, &identity, expected)?;
        self.retire_legacy_stable_namespace_locked(
            &transaction,
            &idle,
            transition,
            &mut verify_source,
            |_, _| Ok(()),
        )
        .map(|_| ())
    }

    fn retire_legacy_stable_namespace_locked(
        &self,
        transaction: &File,
        idle: &File,
        mut transition: LegacyTransition,
        verify_source: &mut impl FnMut() -> Result<(), InstallError>,
        mut verify: impl FnMut(&LegacyTransition, &LegacyTransition) -> Result<(), InstallError>,
    ) -> Result<LegacyTransition, InstallError> {
        verify_source()?;
        verify(&transition, &transition)?;
        let runtimes = self.legacy_runtime_parent(idle, false)?;
        self.verify_retirement_candidate(&transition, true)?;
        self.require_legacy_runtime_parent(&runtimes)?;
        let candidate = transition
            .candidate
            .as_ref()
            .ok_or_else(update_changed)?
            .clone();
        if transition.stable_retirement.is_none() {
            if transition.progress != LegacyTransitionProgress::Retiring {
                return Err(update_changed());
            }
            let plan =
                crate::legacy_retirement::inspect(self, &candidate.binaries, Some(&candidate.id))?;
            if crate::legacy_retirement::inventory(&plan)? != transition.expected_retired {
                return Err(update_changed());
            }
            // A complete unbound staging directory can remain after a
            // crash, but it is not at a selected or stable path. Never
            // adopt it: only a newly created directory bound in the same
            // record is eligible for exchange.
            let replacement = crate::legacy_retirement::stage_launchers(self, idle, &candidate.id)?;
            self.require_legacy_runtime_parent(&runtimes)?;
            self.verify_retirement_candidate(&transition, true)?;
            crate::legacy_retirement::verify_candidate_launcher(self, &candidate.id, &replacement)?;
            self.require_legacy_runtime_parent(&runtimes)?;
            let mut proposed = transition.clone();
            proposed.stable_retirement = Some(plan);
            proposed.launcher_replacement = Some(replacement);
            proposed.validate()?;
            verify(&transition, &proposed)?;
            // Persist exact rollback/retirement identities before moving a
            // single accepted legacy path.
            self.write_legacy_transition(transaction, idle, proposed.clone())?;
            transition = proposed;
            verify(&transition, &transition)?;
        }
        let plan = transition
            .stable_retirement
            .as_ref()
            .ok_or_else(update_changed)?;
        if crate::legacy_retirement::inventory(plan)? != transition.expected_retired {
            return Err(update_changed());
        }
        // Prepared journals from an older retirement mechanism did not
        // retain a guard-aware launcher pair at the stable addresses. Their
        // topology progress must never be treated as current evidence.
        let replacement = transition
            .launcher_replacement
            .as_ref()
            .ok_or_else(update_changed)?;
        crate::legacy_retirement::verify_candidate_launcher(self, &candidate.id, replacement)?;
        if transition.progress == LegacyTransitionProgress::RetiredTopology {
            crate::legacy_retirement::verify_locations(
                self,
                plan,
                replacement,
                &candidate.id,
                true,
            )?;
        } else {
            crate::legacy_retirement::retire(
                self,
                idle,
                plan,
                replacement,
                &candidate.id,
                &mut || {
                    verify_source()?;
                    verify(&transition, &transition)
                },
            )?;
        }
        // The staged and still-installed candidate must remain exact.
        self.require_legacy_runtime_parent(&runtimes)?;
        self.verify_retirement_candidate(&transition, true)?;
        crate::legacy_retirement::verify_candidate_launcher(self, &candidate.id, replacement)?;
        verify_source()?;
        verify(&transition, &transition)?;
        crate::legacy_retirement::verify_locations(self, plan, replacement, &candidate.id, true)?;
        self.require_legacy_runtime_parent(&runtimes)?;
        transition.progress = LegacyTransitionProgress::RetiredTopology;
        self.write_legacy_transition(transaction, idle, transition.clone())?;
        verify(&transition, &transition)?;
        Ok(transition)
    }

    /// Record the immutable local boot baseline only after the actual stable
    /// namespace is retired with guarded launchers. On every invocation the
    /// trusted native installing owner must independently observe the full
    /// supported source, host/account, retired inventory and native boot
    /// identity, refusing known live work. Do not expose this closure as a
    /// client API or obtain its observation from the saved journal.
    ///
    /// A changed generation is a local boot boundary observation only.
    /// Publication, startup, repair, rollback and settlement remain guarded;
    /// this operation cannot select a runtime or authorize work. The final
    /// native guard must separately prove the supported source remained
    /// retired and no legacy process started after a restart. Snapshot
    /// equality and a changed boot identity alone do not prove either.
    pub fn observe_legacy_boot_boundary(
        &self,
        mut observe: impl FnMut() -> Result<LegacyBootObservation, InstallError>,
    ) -> Result<LegacyBootBoundary, InstallError> {
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let identity = self.legacy_layout_identity(&transaction, &idle)?;
        let Some(PendingJournal::Legacy(record)) = self.read_pending_journal_at(&idle)? else {
            return Err(update_changed());
        };
        let transition = record.legacy_transition;
        if transition.layout != identity {
            return Err(legacy_layout_changed());
        }
        self.observe_legacy_boot_boundary_locked(&transaction, &idle, transition, None, |_| {
            observe()
        })
        .map(|(boundary, _)| boundary)
    }

    fn observe_legacy_boot_boundary_locked(
        &self,
        transaction: &File,
        idle: &File,
        mut transition: LegacyTransition,
        config_target: Option<&LegacyConfigTargetBinding>,
        mut observe: impl FnMut(&LegacyTransition) -> Result<LegacyBootObservation, InstallError>,
    ) -> Result<(LegacyBootBoundary, LegacyTransition), InstallError> {
        if (config_target.is_some()
            && (transition.catalog_receipt.is_none()
                || (transition.boot_baseline.is_some()
                    && (transition.continuity_seal.is_none()
                        || transition.config_target.as_ref() != config_target))))
            || (config_target.is_none()
                && (transition.continuity_seal.is_some()
                    || transition.config_target.is_some()
                    || transition.selection.is_some()))
        {
            // The explicit compatibility helper has no seal/config guard,
            // and an older unbound B0 can never be retrofitted.
            return Err(continuity_seal_changed());
        }
        if let Some(baseline) = &transition.boot_baseline {
            baseline.validate_local()?;
        }
        let runtimes = self.legacy_runtime_parent(idle, false)?;
        self.require_legacy_boot_snapshot(transaction, idle, &runtimes, &transition)?;
        let observed = observe(&transition)?;
        observed.generation.validate_local()?;
        transition.require_exact(
            &observed.binding,
            &transition.layout,
            &observed.retired_inventory,
        )?;

        self.require_legacy_boot_snapshot(transaction, idle, &runtimes, &transition)?;
        // A retry may be reading a baseline after a failed directory sync.
        // Do not replace it; complete the directory barrier, then re-observe.
        if transition.boot_baseline.is_some() {
            idle.sync_all()
                .map_err(|error| InstallError::io(self.root(), error))?;
        }
        // The complete trusted observation, not just the boot identity, must
        // still match before the first write or any comparison to the baseline.
        if observe(&transition)? != observed {
            return Err(boot_observation_changed());
        }
        self.require_legacy_boot_snapshot(transaction, idle, &runtimes, &transition)?;

        if let Some(baseline) = &transition.boot_baseline {
            let boundary = if *baseline == observed.generation {
                LegacyBootBoundary::AwaitingRestart
            } else {
                LegacyBootBoundary::ChangedGeneration
            };
            return Ok((boundary, transition));
        }
        transition.boot_baseline = Some(observed.generation.clone());
        if let Some(config) = config_target {
            transition.config_target = Some(config.clone());
            transition.continuity_seal = Some(UNSEALED_CONTINUITY.to_owned());
        }
        transition.validate()?;
        self.write_legacy_transition(transaction, idle, transition.clone())?;

        self.require_legacy_boot_snapshot(transaction, idle, &runtimes, &transition)?;
        // A failure after the durable write may leave B0 in the journal,
        // but must not return evidence or grant permission. On retry the
        // baseline is immutable and all live observations are required again.
        if observe(&transition)? != observed {
            return Err(boot_observation_changed());
        }
        self.require_legacy_boot_snapshot(transaction, idle, &runtimes, &transition)?;
        Ok((LegacyBootBoundary::AwaitingRestart, transition))
    }

    /// Close only the specific ordinary legacy config mode after the
    /// independently verified exceptional reboot boundary. The config
    /// path comes from the trusted native installing owner's fixed-product
    /// config resolver, never a wire argument or development override.
    /// The callback must independently match the resolved native path and
    /// physical directory/parent observation, the whole supported source,
    /// host and account, continuous retirement and absence of any known
    /// new legacy occupant. Its report is a fresh native observation,
    /// not a caller's saved B1 receipt or an assertion from the journal.
    ///
    /// This prepared step leaves the installation pending, without
    /// admitting an owner, repairing data or opening its runtime.
    pub fn normalize_legacy_app_config_after_boot(
        &self,
        config: &Path,
        mut observe: impl FnMut(
            &crate::LegacyAppConfigPermissionObservation,
        ) -> Result<LegacyBootObservation, InstallError>,
    ) -> Result<(), InstallError> {
        use crate::legacy_permissions::{
            LegacyAppConfigDirectory, close_verified_app_config, config_changed,
        };

        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let identity = self.legacy_layout_identity(&transaction, &idle)?;
        let Some(PendingJournal::Legacy(record)) = self.read_pending_journal_at(&idle)? else {
            return Err(update_changed());
        };
        let transition = record.legacy_transition;
        if transition.continuity_seal.is_some() {
            // Actual B1 and config ownership need their own sealed native
            // continuity guard. Keep the field-absent fixture API only.
            return Err(continuity_seal_changed());
        }
        if transition.layout != identity {
            return Err(legacy_layout_changed());
        }
        let restart_required = || {
            InstallError::new(
                "INSTALL_LEGACY_RESTART_REQUIRED",
                "The legacy application configuration requires a verified changed local boot generation",
            )
        };
        let baseline = transition
            .boot_baseline
            .as_ref()
            .ok_or_else(restart_required)?;
        baseline.validate_local()?;
        let runtimes = self.legacy_runtime_parent(&idle, false)?;
        self.require_legacy_boot_snapshot(&transaction, &idle, &runtimes, &transition)?;
        // B0 may be visible after an interrupted directory sync; complete
        // the existing durability barrier before invoking the verifier.
        idle.sync_all()
            .map_err(|e| InstallError::io(self.root(), e))?;

        let directory = LegacyAppConfigDirectory::open(config)?;
        if config.starts_with(&identity.path) {
            return Err(config_changed());
        }

        let verify = |expected: &crate::LegacyAppConfigPermissionObservation| {
            self.require_legacy_boot_snapshot(&transaction, &idle, &runtimes, &transition)?;
            if directory.observe()? != *expected {
                return Err(config_changed());
            }
            let current = observe(expected)?;
            current.generation.validate_local()?;
            transition.require_exact(&current.binding, &identity, &current.retired_inventory)?;
            if current.generation == *baseline {
                return Err(restart_required());
            }
            self.require_legacy_boot_snapshot(&transaction, &idle, &runtimes, &transition)?;
            if directory.observe()? != *expected {
                return Err(config_changed());
            }
            Ok(current)
        };
        close_verified_app_config(&directory, verify)
    }

    fn require_legacy_boot_snapshot(
        &self,
        transaction: &File,
        idle: &File,
        runtimes: &File,
        transition: &LegacyTransition,
    ) -> Result<(), InstallError> {
        // A generic topology receipt or previous partial retirement does
        // not qualify, even if a boot identity could be independently read.
        if transition.progress != LegacyTransitionProgress::RetiredTopology {
            return Err(update_changed());
        }
        let candidate = transition.candidate.as_ref().ok_or_else(update_changed)?;
        let retirement = transition
            .stable_retirement
            .as_ref()
            .ok_or_else(update_changed)?;
        let replacement = transition
            .launcher_replacement
            .as_ref()
            .ok_or_else(update_changed)?;
        if crate::legacy_retirement::inventory(retirement)? != transition.expected_retired {
            return Err(update_changed());
        }

        let require_journal_layout = || -> Result<(), InstallError> {
            if self.legacy_layout_identity(transaction, idle)? != transition.layout {
                return Err(legacy_layout_changed());
            }
            self.require_legacy_runtime_parent(runtimes)?;
            let Some(PendingJournal::Legacy(record)) = self.read_pending_journal_at(idle)? else {
                return Err(update_changed());
            };
            if record.legacy_transition != *transition {
                return Err(update_changed());
            }
            Ok(())
        };
        require_journal_layout()?;
        self.verify_retirement_candidate(transition, false)?;
        crate::legacy_retirement::verify_candidate_launcher(self, &candidate.id, replacement)?;
        crate::legacy_retirement::verify_locations(
            self,
            retirement,
            replacement,
            &candidate.id,
            true,
        )?;
        require_journal_layout()
    }

    fn verify_retirement_candidate(
        &self,
        transition: &LegacyTransition,
        sync: bool,
    ) -> Result<(), InstallError> {
        let candidate = transition.candidate.as_ref().ok_or_else(update_changed)?;
        let desktop = DesktopRuntime {
            binaries: &candidate.binaries,
            payload: &candidate.payload,
            version: &candidate.version,
        };
        let record = RuntimeRecord {
            kind: RuntimeKind::Desktop,
            version: candidate.version.clone(),
            binaries: Some(candidate.binaries.clone()),
            ssh_bridge: BUNDLE_HAS_SSH_BRIDGE,
            legacy_lineage_sha256: transition.migration_lineage_sha256.clone(),
        };
        let dir = self.runtime_dir(&candidate.id);
        if sync {
            crate::image::sync_unpublished_candidate(&dir)?;
        } else {
            crate::image::verify_unpublished_candidate(&dir)?;
        }
        let runtime = self.read_runtime_record(dir)?;
        layout::verify_unpublished_image(
            &runtime,
            &record,
            &transition.binding.candidate_content_sha256,
        )?;
        if desktop.immutable_image_sha256()? != transition.binding.candidate_content_sha256 {
            return Err(legacy_candidate_changed());
        }
        Ok(())
    }

    fn legacy_runtime_parent(&self, idle: &File, create: bool) -> Result<File, InstallError> {
        let path = self.root().join(layout::RUNTIMES);
        let name = CString::new(layout::RUNTIMES).expect("constant");
        let open = || {
            open_at(
                idle,
                &name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
                0,
            )
        };
        let directory = match open() {
            Ok(file) => file,
            Err(error) if create && error.kind() == ErrorKind::NotFound => {
                // SAFETY: name is a constant leaf inside the leased root.
                if unsafe { libc::mkdirat(idle.as_raw_fd(), name.as_ptr(), 0o755) } != 0 {
                    return Err(InstallError::io(&path, std::io::Error::last_os_error()));
                }
                open().map_err(|error| InstallError::io(&path, error))?
            }
            Err(error) => return Err(InstallError::io(&path, error)),
        };
        self.require_legacy_runtime_parent(&directory)?;
        Ok(directory)
    }

    fn require_legacy_runtime_parent(&self, directory: &File) -> Result<(), InstallError> {
        let path = self.root().join(layout::RUNTIMES);
        let opened = directory
            .metadata()
            .map_err(|error| InstallError::io(&path, error))?;
        let actual = fs::symlink_metadata(&path).map_err(|error| InstallError::io(&path, error))?;
        // SAFETY: geteuid takes no arguments and cannot fail.
        let user = unsafe { libc::geteuid() };
        if !actual.is_dir()
            || actual.uid() != user
            || actual.mode() & 0o022 != 0
            || physical_directory(&opened) != physical_directory(&actual)
        {
            return Err(legacy_layout_changed());
        }
        Ok(())
    }

    fn require_unselected_candidate(&self, candidate: &Path) -> Result<(), InstallError> {
        let candidate =
            fs::canonicalize(candidate).map_err(|error| InstallError::io(candidate, error))?;
        for name in [layout::CURRENT, layout::STANDALONE] {
            let path = self.root().join(name);
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Ok(metadata) if metadata.is_symlink() => {
                    let selected =
                        fs::canonicalize(&path).map_err(|error| InstallError::io(&path, error))?;
                    if selected == candidate {
                        return Err(update_changed());
                    }
                }
                _ => return Err(update_changed()),
            }
        }
        Ok(())
    }

    /// Report freshly observed retired topology; also use this operation to
    /// reconcile a previously recorded RetiredTopology after interruption.
    /// Re-observe the exact candidate/source/host/account and retained
    /// rollback data, rather than supplying the saved journal's fields.
    /// It remains the native owner's job to observe all retired paths and
    /// establish actual cessation independently.
    pub fn record_legacy_retired_topology(
        &self,
        observed_binding: &LegacyTransitionBinding,
        observed_inventory: &LegacyRetiredInventory,
    ) -> Result<(), InstallError> {
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let identity = self.legacy_layout_identity(&transaction, &idle)?;
        let Some(PendingJournal::Legacy(record)) = self.read_pending_journal_at(&idle)? else {
            return Err(update_changed());
        };
        let mut transition = record.legacy_transition;
        transition.require_exact(observed_binding, &identity, observed_inventory)?;
        if transition.stable_retirement.is_some() {
            return Err(update_changed());
        }
        transition.progress = LegacyTransitionProgress::RetiredTopology;
        self.write_legacy_transition(&transaction, &idle, transition)
    }

    fn legacy_layout_identity(
        &self,
        transaction: &File,
        idle: &File,
    ) -> Result<LegacyLayoutIdentity, InstallError> {
        self.legacy_layout_identity_with_root(transaction, idle, false)
    }

    fn legacy_layout_identity_with_root(
        &self,
        transaction: &File,
        idle: &File,
        allow_bootstrap_root: bool,
    ) -> Result<LegacyLayoutIdentity, InstallError> {
        let path = self.root();
        let metadata = fs::symlink_metadata(path).map_err(|error| InstallError::io(path, error))?;
        let root_lease = idle
            .metadata()
            .map_err(|error| InstallError::io(path, error))?;
        let parent_path = path.parent().ok_or_else(legacy_layout_changed)?;
        let parent_path_metadata = fs::symlink_metadata(parent_path)
            .map_err(|error| InstallError::io(parent_path, error))?;
        let parent = transaction
            .metadata()
            .map_err(|error| InstallError::io(parent_path, error))?;
        // SAFETY: geteuid takes no arguments and cannot fail.
        let user = unsafe { libc::geteuid() };
        let owned_directory = |metadata: &Metadata| {
            metadata.is_dir() && metadata.uid() == user && metadata.mode() & 0o022 == 0
        };
        let owned_root = |metadata: &Metadata| {
            owned_directory(metadata)
                || (allow_bootstrap_root
                    && metadata.is_dir()
                    && metadata.uid() == user
                    && metadata.mode() & 0o7777 == 0o775)
        };
        let root = physical_directory(&metadata);
        let transaction_parent = physical_directory(&parent);
        if !owned_root(&metadata)
            || !owned_root(&root_lease)
            || !owned_directory(&parent)
            || !owned_directory(&parent_path_metadata)
            || root != physical_directory(&root_lease)
            || transaction_parent != physical_directory(&parent_path_metadata)
        {
            return Err(legacy_layout_changed());
        }
        let canonical = fs::canonicalize(path).map_err(|error| InstallError::io(path, error))?;
        let canonical_parent = canonical.parent().ok_or_else(legacy_layout_changed)?;
        let canonical_metadata = fs::symlink_metadata(canonical_parent)
            .map_err(|error| InstallError::io(canonical_parent, error))?;
        let canonical_root_metadata = fs::symlink_metadata(&canonical)
            .map_err(|error| InstallError::io(&canonical, error))?;
        if !owned_directory(&canonical_metadata)
            || !owned_root(&canonical_root_metadata)
            || transaction_parent != physical_directory(&canonical_metadata)
            || root != physical_directory(&canonical_root_metadata)
        {
            return Err(legacy_layout_changed());
        }
        Ok(LegacyLayoutIdentity {
            path: canonical,
            directory: root,
            transaction_parent,
        })
    }

    fn write_legacy_transition(
        &self,
        transaction: &File,
        idle: &File,
        transition: LegacyTransition,
    ) -> Result<(), InstallError> {
        self.write_legacy_transition_with(transaction, idle, transition, false)
    }

    fn write_legacy_transition_with(
        &self,
        transaction: &File,
        idle: &File,
        transition: LegacyTransition,
        initial_only: bool,
    ) -> Result<(), InstallError> {
        transition.validate()?;
        let expected = transition.layout.clone();
        if self.legacy_layout_identity(transaction, idle)? != expected {
            return Err(legacy_layout_changed());
        }
        // Once the actual B0 owner reserved its fixed field, this root
        // must never be changed by another atomic journal replacement.
        // Only the narrower descriptor-bound seal completion may write it.
        if let Some(PendingJournal::Legacy(record)) = self.read_pending_journal_at(idle)? {
            let previous = record.legacy_transition;
            if previous.catalog_receipt != transition.catalog_receipt
                || previous.migration_lineage_sha256 != transition.migration_lineage_sha256
            {
                return Err(receipt_changed());
            }
            if previous.continuity_seal.is_some() {
                return Err(continuity_seal_changed());
            }
            if previous.selection.is_some() {
                // The only remaining atomic rewrite of a bound stage is
                // the actual initial B0/config reservation. No old progress
                // helper may replace even an unsealed bound stage.
                let mut before = transition.clone();
                before.boot_baseline = None;
                before.config_target = None;
                before.continuity_seal = None;
                if before != previous
                    || transition.boot_baseline.is_none()
                    || transition.config_target.is_none()
                    || transition.continuity_seal.as_deref() != Some(UNSEALED_CONTINUITY)
                {
                    return Err(continuity_seal_changed());
                }
            }
        }
        // Anchor persistence to the exact leased directory, not a path
        // that a legacy process might have substituted during the write.
        let require_readback = transition.catalog_receipt.is_some();
        let pending = PendingJournal::Legacy(Box::new(LegacyPendingRecord {
            legacy_transition: transition,
        }));
        self.write_pending_journal_at_with(idle, &pending, initial_only)?;
        if require_readback {
            // Success requires reading the actual renamed record, not just
            // a completed fsync of the caller's in-process value.
            match (&pending, self.read_pending_journal_at(idle)?) {
                (PendingJournal::Legacy(original), Some(PendingJournal::Legacy(actual)))
                    if original.legacy_transition == actual.legacy_transition => {}
                _ => return Err(receipt_changed()),
            }
        }
        if self.legacy_layout_identity(transaction, idle)? != expected {
            return Err(legacy_layout_changed());
        }
        Ok(())
    }

    fn read_pending(&self) -> Result<Option<Pending>, InstallError> {
        self.read_pending_journal()?
            .map(PendingJournal::ordinary)
            .transpose()
    }

    /// Refusal-only local installation classification. Ordinary writers
    /// and launchers cannot bypass legacy pending, completed or orphaned
    /// lineage evidence. No successful classification is serving proof;
    /// use the existing installation owner and serving admission for that.
    pub fn guard_ordinary_pending(&self) -> Result<(), InstallError> {
        self.read_pending()?;
        Ok(())
    }

    fn read_pending_journal(&self) -> Result<Option<PendingJournal>, InstallError> {
        let Some(directory) = self.open_journal_directory()? else {
            return Ok(None);
        };
        self.read_pending_journal_at(&directory)
    }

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

    fn read_pending_journal_at(
        &self,
        directory: &File,
    ) -> Result<Option<PendingJournal>, InstallError> {
        self.classify_installation_journal(directory)?.pending()
    }

    // The existing bounded native journal reader also reads the one
    // reserved completed slot. It does not open a writable descriptor.
    fn read_journal_at(
        &self,
        directory: &File,
        slot: JournalSlot,
    ) -> Result<Option<PendingJournal>, InstallError> {
        let path = self.root().join(slot.leaf());
        let name = CString::new(slot.leaf()).expect("constant");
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
        let journal = PendingJournal::decode(&bytes)?;
        if matches!(slot, JournalSlot::Completed) {
            if !matches!(&journal, PendingJournal::Legacy(_))
                || !crate::legacy_permissions::observable_mode(&before)
                || before.mode() & 0o7777 != 0o600
                || before.dev()
                    != directory
                        .metadata()
                        .map_err(|e| InstallError::io(self.root(), e))?
                        .dev()
                || serde_json::to_vec(&journal).map_err(|_| invalid_pending())? != bytes
            {
                return Err(invalid_pending());
            }
            crate::require_plain_unix_descriptor_permissions(&path, &file)?;
            if crate::ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
                &path, &file,
            )?) != crate::ObservedIdentity::from(&before)
            {
                return Err(invalid_pending());
            }
        }
        if let PendingJournal::Legacy(_) = &journal {
            // SAFETY: geteuid takes no arguments and cannot fail.
            let user = unsafe { libc::geteuid() };
            let after = open_at(
                directory,
                &name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                0,
            )
            .and_then(|file| file.metadata())
            .map_err(|error| InstallError::io(&path, error))?;
            // A copy of a receipt in another file is not the record that
            // was just read. Legacy journal metadata must also be owned,
            // non-shared, and unchanged while being observed.
            if before.uid() != user
                || before.mode() & 0o022 != 0
                || before.nlink() != 1
                || !same_journal_metadata(
                    &before,
                    &file
                        .metadata()
                        .map_err(|error| InstallError::io(&path, error))?,
                )
                || !same_journal_metadata(&before, &after)
            {
                return Err(invalid_pending());
            }
        }
        Ok(Some(journal))
    }

    fn write_pending(&self, pending: &Pending) -> Result<(), InstallError> {
        let directory = open(self.root())?;
        if let Some(journal) = self.read_pending_journal_at(&directory)? {
            journal.ordinary()?;
        }
        self.write_pending_journal_at(&directory, &PendingJournal::Ordinary(pending.clone()))
    }

    // One durable write path for both forms, called under installation_lock.
    // A crash before rename leaves only an unreferenced unique temporary file;
    // the next attempt cannot mistake that file for committed progress.
    fn write_pending_journal_at(
        &self,
        directory: &File,
        pending: &PendingJournal,
    ) -> Result<(), InstallError> {
        self.write_pending_journal_at_with(directory, pending, false)
    }

    fn write_pending_journal_at_with(
        &self,
        directory: &File,
        pending: &PendingJournal,
        initial_only: bool,
    ) -> Result<(), InstallError> {
        self.write_pending_journal_checked(directory, pending, initial_only, |_| Ok(()))
            .map(|_| ())
    }

    // The prepared historical owner can re-observe its exact original cut
    // while this writer's one private temporary leaf is present. The same
    // implementation owns creation, sync, rename and the directory barrier.
    fn write_pending_journal_checked(
        &self,
        directory: &File,
        pending: &PendingJournal,
        initial_only: bool,
        before_rename: impl FnOnce(&StagedJournal<'_>) -> Result<(), InstallError>,
    ) -> Result<(File, crate::ObservedIdentity), InstallError> {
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
            before_rename(&StagedJournal {
                name: &temporary_name,
                file: &file,
                bytes: &bytes,
                identity: &identity,
            })?;
            if initial_only {
                // An initial publication must never replace a record
                // introduced by a nonparticipating writer.
                crate::legacy_retirement::rename_exclusive(
                    directory,
                    &temporary_name,
                    directory,
                    &name,
                )
                .map_err(|error| InstallError::io(&path, error))?;
            } else {
                // SAFETY: both C strings are valid leaf names and the same
                // open directory is held for the transaction and rename.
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
            }
            directory
                .sync_all()
                .map_err(|error| InstallError::io(root, error))?;
            Ok(identity)
        })();
        if result.is_err()
            && crate::legacy_permissions::require_same_open(&temporary, &file).is_ok_and(|actual| {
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
        result.map(|identity| (file, identity))
    }

    pub(crate) fn remove_pending(&self) -> Result<(), InstallError> {
        let Some(directory) = self.open_journal_directory()? else {
            return Ok(());
        };
        if let Some(journal) = self.read_pending_journal_at(&directory)? {
            journal.ordinary()?;
        }
        self.remove_pending_at(&directory).map(|_| ())
    }

    // The same descriptor unlink and durability barrier for ordinary and
    // exact prepared owner. The latter must require an actual removal.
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

fn physical_directory(metadata: &Metadata) -> PhysicalDirectory {
    PhysicalDirectory {
        device: metadata.dev(),
        inode: metadata.ino(),
        uid: metadata.uid(),
        gid: metadata.gid(),
    }
}

fn legacy_layout_changed() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_TRANSITION_CHANGED",
        "The physical installation layout changed during the legacy transition",
    )
}

fn legacy_candidate_changed() -> InstallError {
    InstallError::new(
        "INSTALL_IMAGE_CHANGED",
        "The legacy transition candidate does not match the recorded content",
    )
}

fn invalid_pending() -> InstallError {
    InstallError::new(
        "INSTALL_UPDATE_INVALID",
        "The pending installation is not a recognized regular journal",
    )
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
        historical_restart_origin: None,
        historical_standby_adjustment: None,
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

fn open(path: &Path) -> Result<File, InstallError> {
    File::open(path).map_err(|error| InstallError::io(path, error))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn legacy_binding() -> LegacyTransitionBinding {
        LegacyTransitionBinding {
            legacy_source_sha256: "a".repeat(64),
            candidate_content_sha256: "b".repeat(64),
            host_identity_sha256: "c".repeat(64),
            account_identity_sha256: "d".repeat(64),
        }
    }

    fn legacy_inventory(alias: &Path, rollback: &Path) -> LegacyRetiredInventory {
        use sha2::{Digest, Sha256};
        LegacyRetiredInventory {
            topology_sha256: format!(
                "{:x}",
                Sha256::digest(if alias.exists() {
                    b"fixture-alias-present".as_slice()
                } else {
                    b"fixture-alias-absent".as_slice()
                })
            ),
            rollback_sha256: format!("{:x}", Sha256::digest(fs::read(rollback).unwrap())),
        }
    }

    #[test]
    fn legacy_journal_reopens_and_reconciles_only_exact_retired_topology() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout::at(tmp.path().join(".svode"));
        fs::create_dir_all(layout.root()).unwrap();
        let alias = layout.root().join("fixture-legacy-alias");
        let rollback = tmp.path().join("fixture-rollback");
        fs::write(&rollback, "kept exact bytes").unwrap();
        let binding = legacy_binding();
        let inventory = legacy_inventory(&alias, &rollback);
        fs::write(&alias, "old source").unwrap();

        assert_eq!(
            layout
                .begin_legacy_transition(&binding, &inventory)
                .unwrap(),
            LegacyTransitionProgress::Retiring
        );
        let path = layout.root().join(PENDING);
        let retiring = fs::read(&path).unwrap();
        // A crash before rename may leave a complete temporary record. Only
        // the renamed journal is authoritative for progress on the next read.
        let mut staged: serde_json::Value = serde_json::from_slice(&retiring).unwrap();
        staged["legacy_transition"]["progress"] = "retired_topology".into();
        fs::write(
            layout.root().join(".pending-install.json.interrupted"),
            serde_json::to_vec(&staged).unwrap(),
        )
        .unwrap();
        let reopened = Layout::at(layout.root().to_path_buf());
        assert_eq!(
            reopened
                .begin_legacy_transition(&binding, &inventory)
                .unwrap(),
            LegacyTransitionProgress::Retiring
        );
        assert!(
            reopened
                .record_legacy_retired_topology(&binding, &legacy_inventory(&alias, &rollback))
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), retiring);
        assert_eq!(fs::read(&alias).unwrap(), b"old source");

        // Only the test (not the prepared journal) retires a fixture path.
        fs::remove_file(&alias).unwrap();
        reopened
            .record_legacy_retired_topology(&binding, &legacy_inventory(&alias, &rollback))
            .unwrap();
        let retired = fs::read(&path).unwrap();
        assert_ne!(retired, retiring);
        let restarted = Layout::at(layout.root().to_path_buf());
        assert_eq!(
            restarted
                .begin_legacy_transition(&binding, &inventory)
                .unwrap(),
            LegacyTransitionProgress::RetiredTopology
        );
        // Repeat compares fresh evidence even when the journal already says
        // RetiredTopology. A reappeared alias/changed rollback cannot
        // authorize anything by relying on that marker.
        fs::write(&alias, "reappeared").unwrap();
        assert_eq!(
            restarted
                .record_legacy_retired_topology(&binding, &legacy_inventory(&alias, &rollback))
                .unwrap_err()
                .code,
            "INSTALL_LEGACY_TRANSITION_CHANGED"
        );
        fs::remove_file(&alias).unwrap();
        fs::write(&rollback, "different bytes").unwrap();
        assert!(
            restarted
                .record_legacy_retired_topology(&binding, &legacy_inventory(&alias, &rollback))
                .is_err()
        );
        fs::write(&rollback, "kept exact bytes").unwrap();
        restarted
            .record_legacy_retired_topology(&binding, &legacy_inventory(&alias, &rollback))
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), retired);
        assert!(layout.active().is_none());
        assert!(layout.standalone().is_none());
        assert!(!layout.launcher("svode").exists());
    }

    #[test]
    fn legacy_journal_refuses_changed_source_account_host_and_physical_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout::at(tmp.path().join(".svode"));
        fs::create_dir_all(layout.root()).unwrap();
        let binding = legacy_binding();
        let inventory = LegacyRetiredInventory {
            topology_sha256: "e".repeat(64),
            rollback_sha256: "f".repeat(64),
        };
        layout
            .begin_legacy_transition(&binding, &inventory)
            .unwrap();
        let path = layout.root().join(PENDING);
        let bytes = fs::read(&path).unwrap();
        for change in 0..4 {
            let mut wrong = binding.clone();
            match change {
                0 => wrong.legacy_source_sha256 = "1".repeat(64),
                1 => wrong.candidate_content_sha256 = "1".repeat(64),
                2 => wrong.host_identity_sha256 = "1".repeat(64),
                _ => wrong.account_identity_sha256 = "1".repeat(64),
            }
            assert_eq!(
                layout
                    .begin_legacy_transition(&wrong, &inventory)
                    .unwrap_err()
                    .code,
                "INSTALL_LEGACY_TRANSITION_CHANGED"
            );
            assert_eq!(
                layout
                    .record_legacy_retired_topology(&wrong, &inventory)
                    .unwrap_err()
                    .code,
                "INSTALL_LEGACY_TRANSITION_CHANGED"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
        // Same path, owner and journal bytes but a different physical layout.
        fs::rename(layout.root(), tmp.path().join("displaced")).unwrap();
        fs::create_dir(layout.root()).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            layout
                .record_legacy_retired_topology(&binding, &inventory)
                .unwrap_err()
                .code,
            "INSTALL_LEGACY_TRANSITION_CHANGED"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn legacy_journal_refuses_shared_or_linked_layout_and_journal_without_repair() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("home");
        let layout = Layout::at(parent.join(".svode"));
        fs::create_dir_all(layout.root()).unwrap();
        let binding = legacy_binding();
        let inventory = LegacyRetiredInventory {
            topology_sha256: "e".repeat(64),
            rollback_sha256: "f".repeat(64),
        };
        let journal = layout.root().join(PENDING);
        for shared in [layout.root(), parent.as_path()] {
            fs::set_permissions(shared, fs::Permissions::from_mode(0o775)).unwrap();
            assert!(
                layout
                    .begin_legacy_transition(&binding, &inventory)
                    .is_err()
            );
            assert!(!journal.exists());
            assert_eq!(fs::metadata(shared).unwrap().mode() & 0o777, 0o775);
            fs::set_permissions(shared, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let alias = tmp.path().join("alias");
        symlink(&parent, &alias).unwrap();
        let via_parent_link = Layout::at(alias.join(".svode"));
        assert!(
            via_parent_link
                .begin_legacy_transition(&binding, &inventory)
                .is_err()
        );
        let root_link = parent.join("root-link");
        symlink(layout.root(), &root_link).unwrap();
        assert!(
            Layout::at(root_link)
                .begin_legacy_transition(&binding, &inventory)
                .is_err()
        );
        assert!(!journal.exists());

        layout
            .begin_legacy_transition(&binding, &inventory)
            .unwrap();
        let bytes = fs::read(&journal).unwrap();
        fs::set_permissions(&journal, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(
            layout
                .record_legacy_retired_topology(&binding, &inventory)
                .is_err()
        );
        assert_eq!(fs::metadata(&journal).unwrap().mode() & 0o777, 0o660);
        fs::set_permissions(&journal, fs::Permissions::from_mode(0o600)).unwrap();
        let copied = parent.join("copied-journal");
        fs::rename(&journal, &copied).unwrap();
        symlink(&copied, &journal).unwrap();
        assert!(
            layout
                .record_legacy_retired_topology(&binding, &inventory)
                .is_err()
        );
        assert_eq!(fs::read(&copied).unwrap(), bytes);
        fs::remove_file(&journal).unwrap();
        fs::hard_link(&copied, &journal).unwrap();
        assert!(
            layout
                .record_legacy_retired_topology(&binding, &inventory)
                .is_err()
        );
        assert_eq!(fs::read(&copied).unwrap(), bytes);
        fs::remove_file(&copied).unwrap();
        layout
            .record_legacy_retired_topology(&binding, &inventory)
            .unwrap();
    }

    #[test]
    fn ordinary_pending_schema_and_legacy_progress_are_mutually_exclusive() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let layout = Layout::at(tmp.path().join(".svode"));
        fs::create_dir(layout.root()).unwrap();
        // This fixture exercises the strict ordinary legacy journal, not the
        // separate shared-root bootstrap permission transition.
        fs::set_permissions(layout.root(), fs::Permissions::from_mode(0o755)).unwrap();
        let path = layout.root().join(PENDING);
        let pending = Pending {
            candidate: "standalone-next".to_owned(),
            previous: None,
            standalone: None,
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
            historical_restart_origin: None,
            historical_standby_adjustment: None,
        };
        let binding = legacy_binding();
        let inventory = LegacyRetiredInventory {
            topology_sha256: "e".repeat(64),
            rollback_sha256: "f".repeat(64),
        };
        // Ordinary shape remains exactly the previous serialized form.
        {
            let _transaction = layout.installation_lock().unwrap();
            layout.write_pending(&pending).unwrap();
        }
        let ordinary = fs::read(&path).unwrap();
        assert_eq!(ordinary, serde_json::to_vec(&pending).unwrap());
        // Existing pre-field journal records remain readable too.
        fs::write(
            &path,
            br#"{"candidate":"standalone-next","previous":null,"standalone":null,"phase":"waiting","extra_ordinary_metadata":123}"#,
        )
        .unwrap();
        assert_eq!(
            layout.read_pending().unwrap().unwrap().candidate,
            pending.candidate
        );
        let before = fs::read(&path).unwrap();
        assert!(
            layout
                .begin_legacy_transition(&binding, &inventory)
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        {
            let _transaction = layout.installation_lock().unwrap();
            layout.remove_pending().unwrap();
        }

        layout
            .begin_legacy_transition(&binding, &inventory)
            .unwrap();
        let legacy = fs::read(&path).unwrap();
        {
            let _transaction = layout.installation_lock().unwrap();
            assert_eq!(
                layout.write_pending(&pending).unwrap_err().code,
                "INSTALL_LEGACY_TRANSITION_PENDING"
            );
            assert_eq!(
                layout.remove_pending().unwrap_err().code,
                "INSTALL_LEGACY_TRANSITION_PENDING"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), legacy);
        // A mixed, corrupt or unknown journal cannot be used by either path.
        let mut mixed: serde_json::Value = serde_json::from_slice(&legacy).unwrap();
        mixed.as_object_mut().unwrap().extend(
            serde_json::to_value(&pending)
                .unwrap()
                .as_object()
                .unwrap()
                .clone(),
        );
        let mut invalid_version: serde_json::Value = serde_json::from_slice(&legacy).unwrap();
        invalid_version["legacy_transition"]["version"] = 2.into();
        let mut invalid_digest: serde_json::Value = serde_json::from_slice(&legacy).unwrap();
        invalid_digest["legacy_transition"]["binding"]["candidate_content_sha256"] =
            "not-a-digest".into();
        for bytes in [
            serde_json::to_vec(&mixed).unwrap(),
            serde_json::to_vec(&invalid_version).unwrap(),
            serde_json::to_vec(&invalid_digest).unwrap(),
            b"{broken".to_vec(),
        ] {
            fs::write(&path, &bytes).unwrap();
            assert_eq!(
                layout
                    .begin_legacy_transition(&binding, &inventory)
                    .unwrap_err()
                    .code,
                "INSTALL_UPDATE_INVALID"
            );
            assert_eq!(
                layout
                    .record_legacy_retired_topology(&binding, &inventory)
                    .unwrap_err()
                    .code,
                "INSTALL_UPDATE_INVALID"
            );
            assert_eq!(
                layout.guard_ordinary_pending().unwrap_err().code,
                "INSTALL_UPDATE_INVALID"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn legacy_catalog_receipt_journal_write_bound_preserves_existing_ordinary_record() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout::at(tmp.path().join(".svode"));
        fs::create_dir(layout.root()).unwrap();
        let path = layout.root().join(PENDING);
        let _transaction = layout.installation_lock().unwrap();
        let pending = Pending {
            candidate: "standalone-next".into(),
            previous: None,
            standalone: None,
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
            historical_restart_origin: None,
            historical_standby_adjustment: None,
        };
        layout.write_pending(&pending).unwrap();
        let first = fs::read(&path).unwrap();
        assert_eq!(first, serde_json::to_vec(&pending).unwrap());
        // The maximum journal bound applies at the shared writer too,
        // before it can create a temporary file or replace committed data.
        let overlong = Pending {
            error: Some("x".repeat(MAX_PENDING_JOURNAL_BYTES)),
            ..pending
        };
        assert!(layout.write_pending(&overlong).is_err());
        assert_eq!(fs::read(&path).unwrap(), first);
        assert_eq!(fs::read_dir(layout.root()).unwrap().count(), 1);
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
        let pending = PendingJournal::Ordinary(Pending {
            candidate: "standalone-next".to_owned(),
            previous: None,
            standalone: None,
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
            historical_restart_origin: None,
            historical_standby_adjustment: None,
        });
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

        RuntimeLease(retiring).release(root).unwrap();
        assert!(matches!(next.try_lock(), Err(TryLockError::WouldBlock)));
        other.unlock().unwrap();
        assert!(next.try_lock().is_ok());
        drop(inherited);
    }
}
