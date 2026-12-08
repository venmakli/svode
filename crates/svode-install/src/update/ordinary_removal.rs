//! Ordinary uninstall keeps the existing idle lease while its actual CLI
//! removes managed client configs. The CLI must still take the shared
//! parent observation lock; it receives no bypass or inherited authority.

use super::legacy_completion::{open_optional_directory, owned_directory, read_local_runtime_link};
use super::*;
use crate::ObservedIdentity;
use crate::host_inspection::MAX_RUNTIME_RECORD_BYTES;
use crate::legacy_permissions::require_same_open;
use crate::ownership::active_desktop;

#[derive(Debug, PartialEq, Eq)]
struct FileCut {
    identity: ObservedIdentity,
    bytes: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
struct SelectorCut {
    identity: ObservedIdentity,
    runtime_id: String,
    directory: Option<ObservedIdentity>,
    record: Option<FileCut>,
}

/// Transient cut of the existing ordinary owner, not a durable receipt.
/// The containing directory's timestamps are deliberately not compared:
/// disconnecting agent clients changes directories beside .svode.
#[derive(Debug, PartialEq, Eq)]
struct RemovalCut {
    parent: PhysicalDirectory,
    root: ObservedIdentity,
    bin: Option<ObservedIdentity>,
    runtimes: Option<ObservedIdentity>,
    current: Option<SelectorCut>,
    standalone: Option<SelectorCut>,
    pending: Option<FileCut>,
}

impl Layout {
    pub(crate) fn with_ordinary_removal_cleanup(
        &self,
        transaction: &File,
        idle: &File,
        cleanup: impl FnOnce(&Layout),
    ) -> Result<(), InstallError> {
        let cut = RemovalCut::capture(self, transaction, idle)?;
        let convert = |result: Result<(), TryLockError>| {
            result.map_err(|error| match error {
                TryLockError::WouldBlock => update_in_progress(),
                TryLockError::Error(error) => InstallError::io(self.root(), error),
            })
        };
        // Native flock conversion can release the old mode before
        // acquiring the new one. Neither conversion may be assumed atomic.
        // The same existing root idle lease remains exclusive throughout.
        convert(transaction.try_lock_shared())?;
        cut.require_current(self, transaction, idle)?;
        cleanup(self);
        convert(transaction.try_lock())?;
        cut.require_current(self, transaction, idle)
    }
}

impl RemovalCut {
    fn capture(layout: &Layout, transaction: &File, idle: &File) -> Result<Self, InstallError> {
        let root = layout.root();
        let parent_path = root.parent().ok_or_else(update_changed)?;
        let parent = physical_parent(parent_path, transaction)?;
        let root_identity = owned_directory(root, idle)?;
        // The one existing classifier denies any legacy/missing/unknown
        // receipt or lineage before selection or removal.
        let pending = ordinary_pending_bytes(layout, idle)?;
        // An external app may return to a previously broken linked Desktop
        // path without changing the stable link or its RuntimeRecord.
        // Reuse the actual ownership predicate, not only its record bytes.
        if active_desktop(layout).is_some() {
            return Err(update_changed());
        }

        let bin = open_optional_directory(idle, c"bin")?;
        let runtimes = open_optional_directory(idle, c"runtimes")?;
        let bin_path = root.join("bin");
        let runtimes_path = root.join(layout::RUNTIMES);
        let bin_identity = directory_identity(&bin_path, bin.as_ref())?;
        let runtimes_identity = directory_identity(&runtimes_path, runtimes.as_ref())?;
        let current = selector(root, idle, runtimes.as_ref(), c"current")?;
        let standalone = selector(root, idle, runtimes.as_ref(), c"standalone")?;

        if physical_parent(parent_path, transaction)? != parent
            || owned_directory(root, idle)? != root_identity
            || directory_identity(&bin_path, bin.as_ref())? != bin_identity
            || directory_identity(&runtimes_path, runtimes.as_ref())? != runtimes_identity
            || selector(root, idle, runtimes.as_ref(), c"current")? != current
            || selector(root, idle, runtimes.as_ref(), c"standalone")? != standalone
            || ordinary_pending_bytes(layout, idle)? != pending
            || active_desktop(layout).is_some()
        {
            return Err(update_changed());
        }
        Ok(Self {
            parent,
            root: root_identity,
            bin: bin_identity,
            runtimes: runtimes_identity,
            current,
            standalone,
            pending,
        })
    }

    fn require_current(
        &self,
        layout: &Layout,
        transaction: &File,
        idle: &File,
    ) -> Result<(), InstallError> {
        if &Self::capture(layout, transaction, idle)? != self {
            return Err(update_changed());
        }
        Ok(())
    }
}

fn physical_parent(path: &Path, descriptor: &File) -> Result<PhysicalDirectory, InstallError> {
    let metadata = require_same_open(path, descriptor)?;
    // SAFETY: geteuid takes no pointer arguments.
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(update_changed());
    }
    Ok(physical_directory(&metadata))
}

fn directory_identity(
    path: &Path,
    descriptor: Option<&File>,
) -> Result<Option<ObservedIdentity>, InstallError> {
    match descriptor {
        Some(directory) => Ok(Some(owned_directory(path, directory)?)),
        None => {
            require_absent(path)?;
            Ok(None)
        }
    }
}

fn require_absent(path: &Path) -> Result<(), InstallError> {
    if fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        Ok(())
    } else {
        Err(update_changed())
    }
}

fn ordinary_pending_bytes(layout: &Layout, root: &File) -> Result<Option<FileCut>, InstallError> {
    let pending = layout
        .read_pending_journal_at(root)?
        .map(PendingJournal::ordinary)
        .transpose()?;
    let observed = small_file(
        root,
        c"pending-install.json",
        &layout.root().join(PENDING),
        MAX_PENDING_JOURNAL_BYTES,
    )?;
    let decoded = observed
        .as_ref()
        .map(|file| PendingJournal::decode(&file.bytes).and_then(PendingJournal::ordinary))
        .transpose()?;
    if serde_json::to_vec(&pending).map_err(|_| update_changed())?
        != serde_json::to_vec(&decoded).map_err(|_| update_changed())?
    {
        return Err(update_changed());
    }
    Ok(observed)
}

fn selector(
    root_path: &Path,
    root: &File,
    runtimes: Option<&File>,
    leaf: &CStr,
) -> Result<Option<SelectorCut>, InstallError> {
    use std::os::unix::ffi::OsStrExt;
    let path = root_path.join(std::ffi::OsStr::from_bytes(leaf.to_bytes()));
    let Some(runtime_id) = read_local_runtime_link(root, leaf)? else {
        require_absent(&path)?;
        return Ok(None);
    };
    let identity = || {
        let metadata =
            fs::symlink_metadata(&path).map_err(|error| InstallError::io(&path, error))?;
        if !metadata.is_symlink() {
            return Err(update_changed());
        }
        Ok(ObservedIdentity::from(&metadata))
    };
    let before = identity()?;
    let directory = runtimes
        .map(|parent| {
            let name = CString::new(runtime_id.as_bytes()).map_err(|_| update_changed())?;
            open_optional_directory(parent, &name)
        })
        .transpose()?
        .flatten();
    let runtime_path = root_path.join(layout::RUNTIMES).join(&runtime_id);
    let directory_before = directory_identity(&runtime_path, directory.as_ref())?;
    let record = directory
        .as_ref()
        .map(|dir| {
            small_file(
                dir,
                c"runtime.json",
                &runtime_path.join(layout::RECORD),
                MAX_RUNTIME_RECORD_BYTES,
            )
        })
        .transpose()?
        .flatten();
    if let Some(record) = &record {
        // The existing record decoder owns the ordinary schema. The
        // surrounding classifier checks all generations for lineage.
        layout::decode_runtime_record(runtime_path.clone(), &record.bytes)?;
    }
    if read_local_runtime_link(root, leaf)?.as_ref() != Some(&runtime_id)
        || identity()? != before
        || directory_identity(&runtime_path, directory.as_ref())? != directory_before
    {
        return Err(update_changed());
    }
    Ok(Some(SelectorCut {
        identity: before,
        runtime_id,
        directory: directory_before,
        record,
    }))
}

fn small_file(
    parent: &File,
    name: &CStr,
    path: &Path,
    limit: usize,
) -> Result<Option<FileCut>, InstallError> {
    let mut file = match open_at(
        parent,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            require_absent(path)?;
            return Ok(None);
        }
        Err(error) => return Err(InstallError::io(path, error)),
    };
    let metadata = require_same_open(path, &file)?;
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > limit as u64 {
        return Err(update_changed());
    }
    let before = ObservedIdentity::from(&metadata);
    let mut bytes = Vec::new();
    (&mut file)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| InstallError::io(path, error))?;
    if bytes.len() > limit || ObservedIdentity::from(&require_same_open(path, &file)?) != before {
        return Err(update_changed());
    }
    Ok(Some(FileCut {
        identity: before,
        bytes,
    }))
}
