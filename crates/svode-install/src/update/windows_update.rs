//! Windows private file-lock, journal classification, prehost ingress, and
//! ordinary removal primitives for the single `svode-install` owner.

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use crate::InstallError;
use crate::host_inspection::{
    MAX_PENDING_JOURNAL_BYTES, MAX_RUNTIME_RECORD_BYTES, Pending, legacy_completion_unverified,
    update_in_progress,
};
use crate::layout::{self, Layout, windows_leaf};
use crate::ownership::active_desktop;
use crate::windows_native::{
    FileIdentity, INSTALL_LOCK_FILE, LockMode, PrivateFileLock, RUNTIME_LOCK_FILE, open_dir_handle,
    owner_sid, read_verified_file, require_ordinary_disk_path, require_same_open,
    write_private_atomic,
};

use super::{PENDING, RuntimeLease, invalid_pending, update_changed};

const MAX_ROOT_ENTRIES: usize = 256;
const MAX_RUNTIME_ENTRIES: usize = 128;

pub(crate) type InstallationLock = PrivateFileLock;
pub(crate) type IdleLock = PrivateFileLock;

/// Refuse prehost ingress on invalid metadata or an unknown native
/// account/layout. Read-only and intentionally not a serving credential.
pub fn guard_effective_account_ingress() -> Result<(), InstallError> {
    let home = crate::effective_home()?;
    guard_ingress_layouts(&home, Layout::user().ok())?;
    if crate::effective_home()? != home {
        return Err(legacy_completion_unverified());
    }
    Ok(())
}

fn guard_ingress_layouts(native_home: &Path, ambient: Option<Layout>) -> Result<(), InstallError> {
    let native = Layout::at(native_home.join(".svode"));
    native.guard_prehost_ingress()?;
    if let Some(ambient) = ambient.filter(|layout| layout.root() != native.root()) {
        ambient.guard_prehost_ingress()?;
    }
    Ok(())
}

impl Layout {
    pub(crate) fn installation_lock(&self) -> Result<InstallationLock, InstallError> {
        PrivateFileLock::acquire(
            self.root(),
            INSTALL_LOCK_FILE,
            LockMode::ExclusiveBlocking,
            true,
        )?
        .ok_or_else(update_in_progress)
    }

    pub(crate) fn try_installation_lock(&self) -> Result<Option<InstallationLock>, InstallError> {
        PrivateFileLock::acquire(self.root(), INSTALL_LOCK_FILE, LockMode::ExclusiveTry, true)
    }

    pub(super) fn short_topology_lock(&self) -> Result<InstallationLock, InstallError> {
        PrivateFileLock::acquire(self.root(), INSTALL_LOCK_FILE, LockMode::SharedTry, true)?
            .ok_or_else(update_in_progress)
    }

    pub(crate) fn try_shared_installation_lock(
        &self,
    ) -> Result<Option<InstallationLock>, InstallError> {
        PrivateFileLock::acquire_existing_shared_try(self.root(), INSTALL_LOCK_FILE)
    }

    pub(crate) fn try_idle_installation(&self) -> Result<Option<IdleLock>, InstallError> {
        match fs::symlink_metadata(self.root()) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(InstallError::io(self.root(), error)),
            Ok(_) => {}
        }
        PrivateFileLock::acquire(self.root(), RUNTIME_LOCK_FILE, LockMode::ExclusiveTry, true)
    }

    pub(super) fn restart_lease_held(&self) -> Result<bool, InstallError> {
        // Do not create a missing lock file under a shared transaction.
        // ExclusiveTry returns None for both contention and absence.
        if PrivateFileLock::acquire(
            self.root(),
            RUNTIME_LOCK_FILE,
            LockMode::ExclusiveTry,
            false,
        )?
        .is_some()
        {
            return Ok(false);
        }
        Ok(PrivateFileLock::acquire_existing_shared_try(self.root(), RUNTIME_LOCK_FILE)?.is_some())
    }

    pub(super) fn acquire_shared_runtime_lease(&self) -> Result<RuntimeLease, InstallError> {
        let lock = PrivateFileLock::acquire(
            self.root(),
            RUNTIME_LOCK_FILE,
            LockMode::SharedBlocking,
            true,
        )?
        .ok_or_else(update_in_progress)?;
        Ok(RuntimeLease(lock, Default::default()))
    }

    pub(super) fn guard_prehost_ingress(&self) -> Result<(), InstallError> {
        let unverified = legacy_completion_unverified;
        if self.root().file_name() != Some(OsStr::new(".svode")) {
            return Err(unverified());
        }
        let parent = self.root().parent().ok_or_else(unverified)?;
        let owner = owner_sid()?;
        let _transaction = self.try_shared_installation_lock()?;
        let parent_canonical =
            require_ordinary_disk_path(parent, true).map_err(|_| unverified())?;
        let (parent_handle, parent_before) =
            open_dir_handle(&parent_canonical, &owner, false).map_err(|_| unverified())?;
        match fs::symlink_metadata(self.root()) {
            Ok(_) => {
                self.read_pending_journal()?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(unverified()),
        }
        let parent_after =
            require_same_open(&parent_canonical, &parent_handle, &owner, true, false)
                .map_err(|_| unverified())?;
        if !parent_before.same_incarnation(&parent_after)
            || require_ordinary_disk_path(parent, true).map_err(|_| unverified())?
                != parent_canonical
        {
            return Err(unverified());
        }
        Ok(())
    }

    pub(super) fn read_pending_journal(&self) -> Result<Option<Pending>, InstallError> {
        let owner = owner_sid()?;
        let (root_handle, before) = match open_dir_handle(self.root(), &owner, false) {
            Ok(opened) => opened,
            Err(_) => {
                return match fs::symlink_metadata(self.root()) {
                    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                    _ => Err(legacy_completion_unverified()),
                };
            }
        };
        let pending = self.read_journal_file()?;
        self.verify_installation_entries(&owner)?;
        let after = require_same_open(self.root(), &root_handle, &owner, true, false)
            .map_err(|_| legacy_completion_unverified())?;
        if !before.same_incarnation(&after) {
            return Err(legacy_completion_unverified());
        }
        Ok(pending)
    }

    fn read_journal_file(&self) -> Result<Option<Pending>, InstallError> {
        let path = self.root().join(PENDING);
        let Some((bytes, _)) = read_verified_file(&path, MAX_PENDING_JOURNAL_BYTES, false)
            .map_err(|error| {
                if error.code == "INSTALL_LEGACY_PERMISSIONS_UNVERIFIED" {
                    invalid_pending()
                } else {
                    error
                }
            })?
        else {
            return Ok(None);
        };
        Pending::decode(&bytes).map(Some)
    }

    fn verify_installation_entries(&self, owner: &str) -> Result<(), InstallError> {
        let unverified = legacy_completion_unverified;
        let entries = fs::read_dir(self.root()).map_err(|_| unverified())?;
        let mut count = 0usize;
        for entry in entries {
            count += 1;
            if count > MAX_ROOT_ENTRIES {
                return Err(unverified());
            }
            entry.map_err(|_| unverified())?;
        }
        for selector in [layout::CURRENT, layout::STANDALONE] {
            windows_leaf::read_selector_id(self.root(), selector).map_err(|_| unverified())?;
        }
        let runtimes = self.root().join(layout::RUNTIMES);
        let (runtimes_handle, runtimes_before) = match open_dir_handle(&runtimes, owner, false) {
            Ok(opened) => opened,
            Err(_) => {
                return match fs::symlink_metadata(&runtimes) {
                    Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                    _ => Err(unverified()),
                };
            }
        };
        let entries = fs::read_dir(&runtimes).map_err(|_| unverified())?;
        let mut runtime_count = 0usize;
        for entry in entries {
            runtime_count += 1;
            if runtime_count > MAX_RUNTIME_ENTRIES {
                return Err(unverified());
            }
            let entry = entry.map_err(|_| unverified())?;
            let path = entry.path();
            let (dir_handle, dir_before) =
                open_dir_handle(&path, owner, false).map_err(|_| unverified())?;
            let record_path = path.join(layout::RECORD);
            match read_verified_file(&record_path, MAX_RUNTIME_RECORD_BYTES, false) {
                Ok(Some((bytes, _))) => {
                    layout::decode_runtime_record(path.clone(), &bytes)?;
                }
                Ok(None) => {
                    let is_staging = entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with(".staging-"));
                    if !is_staging {
                        return Err(unverified());
                    }
                }
                Err(_) => return Err(unverified()),
            }
            let dir_after = require_same_open(&path, &dir_handle, owner, true, false)
                .map_err(|_| unverified())?;
            if !dir_before.same_incarnation(&dir_after) {
                return Err(unverified());
            }
        }
        let runtimes_after = require_same_open(&runtimes, &runtimes_handle, owner, true, false)
            .map_err(|_| unverified())?;
        if !runtimes_before.same_incarnation(&runtimes_after) {
            return Err(unverified());
        }
        Ok(())
    }

    pub(super) fn write_pending(&self, pending: &Pending) -> Result<(), InstallError> {
        self.read_pending_journal()?;
        let bytes = serde_json::to_vec(pending)
            .map_err(|error| InstallError::new("INSTALL_UPDATE_INVALID", error.to_string()))?;
        if bytes.len() > MAX_PENDING_JOURNAL_BYTES {
            return Err(invalid_pending());
        }
        write_private_atomic(&self.root().join(PENDING), &bytes)
    }

    pub(crate) fn remove_pending(&self) -> Result<(), InstallError> {
        match fs::symlink_metadata(self.root()) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(InstallError::io(self.root(), error)),
            Ok(_) => {}
        }
        self.read_pending_journal()?;
        let path = self.root().join(PENDING);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(InstallError::io(&path, error)),
        }
    }

    pub(super) fn verify_first_open_root(&self, idle: &IdleLock) -> Result<(), InstallError> {
        idle.verify()?;
        let owner = owner_sid()?;
        let canonical = require_ordinary_disk_path(self.root(), true)?;
        if canonical
            != self
                .root()
                .canonicalize()
                .map_err(|error| InstallError::io(self.root(), error))?
        {
            return Err(InstallError::new(
                "INSTALL_FIRST_OPEN_UNVERIFIED",
                "The installation root path is not canonical",
            ));
        }
        let (handle, _) = open_dir_handle(&canonical, &owner, true)?;
        require_same_open(&canonical, &handle, &owner, true, true)?;
        Ok(())
    }

    pub(crate) fn with_ordinary_removal_cleanup(
        &self,
        transaction: &mut InstallationLock,
        idle: &IdleLock,
        cleanup: impl FnOnce(&Layout),
    ) -> Result<(), InstallError> {
        let cut = WindowsRemovalCut::capture(self, transaction, idle)?;
        // Windows LockFileEx conversion releases the old mode before taking the
        // new one. Keep the exclusive runtime lease held throughout and recheck
        // the exact snapshot before and after cleanup.
        if !transaction.try_downgrade_to_shared()? {
            return Err(update_in_progress());
        }
        cut.require_current(self, transaction, idle)?;
        cleanup(self);
        if !transaction.try_upgrade_to_exclusive()? {
            return Err(update_in_progress());
        }
        cut.require_current(self, transaction, idle)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct WindowsRemovalCut {
    parent: (u64, [u8; 16], i64),
    root: FileIdentity,
    bin: Option<FileIdentity>,
    runtimes: Option<FileIdentity>,
    current: Option<Vec<u8>>,
    standalone: Option<Vec<u8>>,
    pending: Option<(Vec<u8>, FileIdentity)>,
}

impl WindowsRemovalCut {
    fn capture(
        layout: &Layout,
        transaction: &InstallationLock,
        idle: &IdleLock,
    ) -> Result<Self, InstallError> {
        transaction.verify()?;
        idle.verify()?;
        let owner = owner_sid()?;
        let parent_path = layout.root().parent().ok_or_else(update_changed)?;
        let (_, parent_id) =
            open_dir_handle(parent_path, &owner, false).map_err(|_| update_changed())?;
        let (_, root_id) =
            open_dir_handle(layout.root(), &owner, false).map_err(|_| update_changed())?;
        layout.read_pending_journal()?;
        if active_desktop(layout).is_some() {
            return Err(update_changed());
        }
        let optional_dir = |path: &Path| -> Result<Option<FileIdentity>, InstallError> {
            match open_dir_handle(path, &owner, false) {
                Ok((_, id)) => Ok(Some(id)),
                Err(_) => match fs::symlink_metadata(path) {
                    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                    _ => Err(update_changed()),
                },
            }
        };
        let bin = optional_dir(&layout.root().join("bin"))?;
        let runtimes = optional_dir(&layout.root().join(layout::RUNTIMES))?;
        let current = read_verified_file(&layout.root().join(layout::CURRENT), 512, false)
            .map_err(|_| update_changed())?
            .map(|(bytes, _)| bytes);
        let standalone = read_verified_file(&layout.root().join(layout::STANDALONE), 512, false)
            .map_err(|_| update_changed())?
            .map(|(bytes, _)| bytes);
        let pending = read_verified_file(
            &layout.root().join(PENDING),
            MAX_PENDING_JOURNAL_BYTES,
            false,
        )
        .map_err(|_| update_changed())?;
        Ok(Self {
            parent: (parent_id.volume, parent_id.id, parent_id.created),
            root: root_id,
            bin,
            runtimes,
            current,
            standalone,
            pending,
        })
    }

    fn require_current(
        &self,
        layout: &Layout,
        transaction: &InstallationLock,
        idle: &IdleLock,
    ) -> Result<(), InstallError> {
        if &Self::capture(layout, transaction, idle)? != self {
            return Err(update_changed());
        }
        Ok(())
    }
}
