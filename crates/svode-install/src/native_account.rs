//! Read-only native account location shared by installation ingress and installed-source resolution.

use std::path::PathBuf;

use crate::InstallError;

/// Bounded lookup of the actual effective account's native profile/passwd home,
/// independent of ambient HOME/USERPROFILE, product configuration and caller paths.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn effective_home() -> Result<PathBuf, InstallError> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

    let error = || {
        InstallError::new(
            "INSTALL_LEGACY_SOURCE_UNVERIFIED",
            "The native effective account home is unavailable or unverified",
        )
    };
    // SAFETY: geteuid takes no pointer arguments.
    let uid = unsafe { libc::geteuid() };
    let mut info = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buffer = vec![0u8; 64 * 1024];
    // SAFETY: writable info/result and bounded buffer for account lookup.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            info.as_mut_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result != info.as_mut_ptr() {
        return Err(error());
    }
    // SAFETY: getpwuid_r success with the exact returned record pointer.
    let info = unsafe { info.assume_init() };
    if info.pw_uid != uid || info.pw_dir.is_null() {
        return Err(error());
    }
    let offset = (info.pw_dir as usize)
        .checked_sub(buffer.as_ptr() as usize)
        .ok_or_else(error)?;
    let bytes = buffer.get(offset..).ok_or_else(error)?;
    let end = bytes.iter().position(|byte| *byte == 0).ok_or_else(error)?;
    let home = PathBuf::from(OsStr::from_bytes(&bytes[..end]));
    if !home.is_absolute() || home == Path::new("/") {
        return Err(error());
    }
    Ok(home)
}

#[cfg(windows)]
pub fn effective_home() -> Result<PathBuf, InstallError> {
    crate::windows_native::effective_profile_dir()
}
