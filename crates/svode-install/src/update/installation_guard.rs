//! Refusal-only observation of unsupported installation artifacts.

use super::*;
use crate::ObservedIdentity;
use crate::descriptor::require_same_open;
use crate::directory_scan::visit_directory_names;
use std::os::unix::ffi::OsStrExt;
const MAX_ROOT_ENTRIES: usize = 256;
const MAX_RUNTIME_ENTRIES: usize = 128;
use crate::host_inspection::MAX_RUNTIME_RECORD_BYTES;
pub(super) use crate::host_inspection::legacy_completion_unverified as unverified;
/// Refuse prehost ingress on migration evidence or an unknown native
/// account/layout. Read-only and intentionally not a serving credential:
/// actual admission must still use the existing installation/host owner.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn guard_effective_account_ingress() -> Result<(), InstallError> {
    let home = crate::effective_home()?;
    guard_ingress_layouts(&home, Layout::user().ok())?;
    if crate::effective_home()? != home {
        return Err(unverified());
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn guard_ingress_layouts(native_home: &Path, ambient: Option<Layout>) -> Result<(), InstallError> {
    let native = Layout::at(native_home.join(".svode"));
    native.guard_prehost_ingress()?;
    if let Some(ambient) = ambient.filter(|layout| layout.root() != native.root()) {
        ambient.guard_prehost_ingress()?;
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Layout {
    pub(super) fn guard_prehost_ingress(&self) -> Result<(), InstallError> {
        if self.root().file_name() != Some(std::ffi::OsStr::new(".svode")) {
            return Err(unverified());
        }
        let parent = self.root().parent().ok_or_else(unverified)?;
        let transaction = self.try_shared_installation_lock()?;
        let observe_parent = || {
            let metadata = require_same_open(parent, &transaction)?;
            // SAFETY: geteuid has no pointer arguments.
            if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
                return Err(unverified());
            }
            let canonical = fs::canonicalize(parent).map_err(|_| unverified())?;
            Ok((physical_directory(&metadata), canonical))
        };
        let before = observe_parent()?;
        // Every path comes from a home Layout. Resolve the root through
        // the locked containing directory, not through another pathname.
        match open_optional_directory(&transaction, c".svode")? {
            Some(directory) => {
                // Legacy pending/completed/historical and missing lineage
                // evidence retain the existing ordinary refusal policy.
                // Ordinary pending still follows the existing update owner.
                // A Home project is not installation authority; no
                // installation-specific project exclusion is imposed here.
                self.read_pending_journal_at(&directory)?;
            }
            None => {
                // The parent and its lock must be real even for an absent
                // root. Confirm absence by path and the same descriptor.
                if !fs::symlink_metadata(self.root())
                    .is_err_and(|error| error.kind() == ErrorKind::NotFound)
                    || open_optional_directory(&transaction, c".svode")?.is_some()
                {
                    return Err(unverified());
                }
            }
        }
        if observe_parent()? != before {
            return Err(unverified());
        }
        Ok(())
    }
}

impl Layout {
    pub(super) fn classify_installation_journal(
        &self,
        directory: &File,
    ) -> Result<Option<Pending>, InstallError> {
        let before = owned_directory(self.root(), directory)?;
        let pending = self.read_journal_at(directory)?;
        self.require_no_legacy_evidence(directory)?;
        if owned_directory(self.root(), directory)? != before {
            return Err(unverified());
        }
        Ok(pending)
    }

    fn require_no_legacy_evidence(&self, directory: &File) -> Result<(), InstallError> {
        visit_directory_names(directory, MAX_ROOT_ENTRIES, |name| {
            if name.to_bytes().starts_with(b".legacy-") {
                return Err(unverified());
            }
            Ok(())
        })
        .map_err(|_| unverified())?;
        for name in [c"current", c"standalone"] {
            require_local_runtime_link(directory, name)?;
        }
        let Some(runtimes) = open_optional_directory(directory, c"runtimes")? else {
            return Ok(());
        };
        let path = self.root().join(layout::RUNTIMES);
        let before = owned_directory(&path, &runtimes)?;
        visit_directory_names(&runtimes, MAX_RUNTIME_ENTRIES, |name| {
            read_runtime_metadata_at(&path, &runtimes, name)?;
            Ok(())
        })
        .map_err(|error| {
            if error.code == "INVALID_RUNTIME"
                || error.code == "INSTALL_LEGACY_COMPLETION_UNVERIFIED"
            {
                error
            } else {
                unverified()
            }
        })?;
        if owned_directory(&path, &runtimes)? != before {
            return Err(unverified());
        }
        Ok(())
    }
}

pub(super) fn owned_directory(
    path: &Path,
    directory: &File,
) -> Result<ObservedIdentity, InstallError> {
    let metadata = require_same_open(path, directory)?;
    // SAFETY: geteuid takes no arguments.
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(unverified());
    }
    // Ordinary existing installations may have the supported historical
    // group-write mode. This refusal classifier never repairs permissions.
    Ok(ObservedIdentity::from(&metadata))
}

pub(super) fn open_optional_directory(
    parent: &File,
    name: &CStr,
) -> Result<Option<File>, InstallError> {
    match open_at(
        parent,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(unverified()),
    }
}

fn read_runtime_metadata_at(
    runtimes_path: &Path,
    runtimes: &File,
    name: &CStr,
) -> Result<Option<Runtime>, InstallError> {
    let path = runtimes_path.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
    let directory = open_optional_directory(runtimes, name)?.ok_or_else(unverified)?;
    let before_directory = owned_directory(&path, &directory)?;
    let record_path = path.join(layout::RECORD);
    let mut file = match open_at(
        &directory,
        c"runtime.json",
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    ) {
        Ok(file) => file,
        // An incomplete ordinary staging directory need not contain a
        // record yet. Existing ordinary recovery/cleanup remains valid.
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if !name.to_bytes().starts_with(b".staging-")
                || owned_directory(&path, &directory)? != before_directory
                || !fs::symlink_metadata(&record_path)
                    .is_err_and(|error| error.kind() == ErrorKind::NotFound)
            {
                return Err(unverified());
            }
            return Ok(None);
        }
        Err(_) => return Err(unverified()),
    };
    let before = require_same_open(&record_path, &file)?;
    if !before.is_file() || before.nlink() != 1 || before.len() > MAX_RUNTIME_RECORD_BYTES as u64 {
        return Err(unverified());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_RUNTIME_RECORD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unverified())?;
    if bytes.len() > MAX_RUNTIME_RECORD_BYTES {
        return Err(unverified());
    }
    let runtime = layout::decode_runtime_record(path.clone(), &bytes)?;
    if ObservedIdentity::from(&require_same_open(&record_path, &file)?)
        != ObservedIdentity::from(&before)
        || owned_directory(&path, &directory)? != before_directory
    {
        return Err(unverified());
    }
    Ok(Some(runtime))
}

/// The ordinary selectors written by Layout are a single relative runtime
/// leaf. Do not follow an arbitrary external path in order to decide that
/// its lineage is absent. A missing or broken local ordinary link retains
/// the existing recovery/fallback policy.
fn require_local_runtime_link(root: &File, name: &CStr) -> Result<(), InstallError> {
    read_local_runtime_link(root, name).map(|_| ())
}

pub(super) fn read_local_runtime_link(
    root: &File,
    name: &CStr,
) -> Result<Option<String>, InstallError> {
    let mut bytes = [0u8; 512];
    // SAFETY: valid directory, constant leaf and bounded output buffer.
    let count = unsafe {
        libc::readlinkat(
            root.as_raw_fd(),
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if count < 0 {
        return if std::io::Error::last_os_error().kind() == ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(unverified())
        };
    }
    if count as usize >= bytes.len() {
        return Err(unverified());
    }
    let target = std::str::from_utf8(&bytes[..count as usize]).map_err(|_| unverified())?;
    let id = target.strip_prefix("runtimes/").ok_or_else(unverified)?;
    if !crate::host_inspection::is_runtime_id(id) {
        return Err(unverified());
    }
    Ok(Some(id.to_owned()))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "installation_guard/prehost_tests.rs"]
mod prehost_tests;
