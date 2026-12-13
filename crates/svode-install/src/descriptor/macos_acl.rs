//! Native ACL evidence for the macOS installation's configuration parent.

use super::*;
use std::ffi::{c_char, c_int, c_void};
use std::path::PathBuf;

// Darwin sys/acl.h. acl_get_*_np returns an owned acl_t or NULL.
pub(super) const ACL_TYPE_EXTENDED: c_int = 0x100;
unsafe extern "C" {
    pub(super) fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
    pub(super) fn acl_get_link_np(path: *const c_char, kind: c_int) -> *mut c_void;
    pub(super) fn acl_free(acl: *mut c_void) -> c_int;
    fn acl_size(acl: *mut c_void) -> isize;
    fn acl_copy_ext_native(buf: *mut c_void, acl: *mut c_void, size: isize) -> isize;
}

// Darwin sys/kauth.h: kauth_filesec containing exactly one kauth_ace.
// Compare the entire external representation. Querying just the named
// permissions and inheritance flags could miss unknown or private bits.
#[repr(C)]
#[derive(Default, PartialEq, Eq)]
struct SingleEntry {
    magic: u32,
    owner: [u8; 16],
    group: [u8; 16],
    entry_count: u32,
    acl_flags: u32,
    applicable: [u8; 16],
    ace_flags: u32,
    rights: u32,
}

const DELETE_GUARD: SingleEntry = SingleEntry {
    magic: 0x012c_c16d, // KAUTH_FILESEC_MAGIC
    // acl_copy_ext_native exports only the ACL. The descriptor supplies ownership.
    owner: [0; 16],
    group: [0; 16],
    entry_count: 1,
    acl_flags: 0,
    // Darwin's well-known group:everyone UUID.
    applicable: 0xabcdefab_cdef_abcd_efab_cdef0000000c_u128.to_be_bytes(),
    ace_flags: 2,   // KAUTH_ACE_DENY, with no inheritance or other flags
    rights: 1 << 4, // KAUTH_VNODE_DELETE, not KAUTH_VNODE_DELETE_CHILD
};

fn matches_delete_guard(entry: &SingleEntry, copied: isize) -> bool {
    copied == size_of::<SingleEntry>() as isize && *entry == DELETE_GUARD
}

// A successful observation has exactly two possible states: no ACL or the
// single delete guard. An empty ACL or an unreadable ACL is neither.
fn has_delete_guard(path: &Path, file: &File) -> Result<bool, InstallError> {
    // SAFETY: the open descriptor remains held throughout the observation.
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        return require_no_macos_acl(path, acl).map(|()| false);
    }

    let mut entry = SingleEntry::default();
    let size = size_of::<SingleEntry>() as isize;
    // SAFETY: acl is a non-null owned copy. The native output is bounded by
    // the initialized, suitably aligned C structure. Release on every path.
    let copied = unsafe {
        if acl_size(acl) == size {
            acl_copy_ext_native((&raw mut entry).cast(), acl, size)
        } else {
            -1
        }
    };
    // SAFETY: no further use of the owned ACL.
    if unsafe { acl_free(acl) } != 0 || !matches_delete_guard(&entry, copied) {
        return Err(ambiguous_acl(path));
    }
    Ok(true)
}

pub(super) fn verify_config_ancestor(
    config: &Path,
    path: &Path,
    file: &File,
    resolve_home: impl FnOnce() -> Result<PathBuf, InstallError>,
) -> Result<(), InstallError> {
    require_plain_mode_filesystem(path, file)?;
    let before = require_same_open(path, file)?;
    let guarded = has_delete_guard(path, file)?;
    if guarded {
        if !before.is_dir() || !observable_mode(&before) || before.mode() & 0o7777 != 0o700 {
            return Err(ambiguous_acl(path));
        }
        let library = resolve_home()?.join("Library");
        let support = library.join("Application Support");
        // Before creation, Library may be the nearest existing ancestor. Never
        // extend the exception to HOME, the application leaf or another profile.
        let missing_support = path == library
            && fs::symlink_metadata(&support)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if config != support.join("app.svode.desktop")
            || (path != support && !missing_support)
            || fs::canonicalize(path).map_err(|e| InstallError::io(path, e))? != path
        {
            return Err(changed());
        }
    }
    // Re-read the ACL itself even if the filesystem has coarse ctime.
    if has_delete_guard(path, file)? != guarded
        || ObservedIdentity::from(&require_same_open(path, file)?)
            != ObservedIdentity::from(&before)
    {
        return Err(changed());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
