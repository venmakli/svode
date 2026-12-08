//! Bounded enumeration of an already opened installation directory.
use crate::{InstallError, host_inspection::legacy_completion_unverified as unverified};
use std::{ffi::CStr, fs::File, os::fd::AsRawFd};
struct DirectoryStream(*mut libc::DIR);
impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: this owned DIR was returned by fdopendir and is only
        // closed here (also closes the transferred descriptor).
        unsafe { libc::closedir(self.0) };
    }
}

#[cfg(target_os = "macos")]
fn errno_address() -> *mut libc::c_int {
    // SAFETY: native thread-local errno storage.
    unsafe { libc::__error() }
}
#[cfg(target_os = "linux")]
fn errno_address() -> *mut libc::c_int {
    // SAFETY: native thread-local errno storage.
    unsafe { libc::__errno_location() }
}

/// Bounded native enumeration of the held directory itself, not from a
/// mutable absolute path. Used by installation guards.
pub(crate) fn visit_directory_names(
    file: &File,
    maximum: usize,
    mut visit: impl FnMut(&CStr) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    // Open "." relative to the held descriptor rather than dup: fdopendir
    // has its own offset, so the readback pass can enumerate again.
    let names = crate::update::open_at(
        file,
        c".",
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .map_err(|_| unverified())?;
    // SAFETY: fdopendir takes ownership on success only.
    let stream = unsafe { libc::fdopendir(names.as_raw_fd()) };
    if stream.is_null() {
        return Err(unverified());
    }
    std::mem::forget(names);
    let stream = DirectoryStream(stream);
    let mut count = 0usize;
    loop {
        let errno = errno_address();
        // SAFETY: readdir reports errors via errno, returns a valid entry
        // until the next invocation on this owned stream.
        let next = unsafe {
            *errno = 0;
            libc::readdir(stream.0)
        };
        if next.is_null() {
            if unsafe { *errno } != 0 {
                return Err(unverified());
            }
            break;
        }
        // SAFETY: POSIX dirent name is NUL-terminated and valid until
        // the next readdir on this stream.
        let name = unsafe { CStr::from_ptr((*next).d_name.as_ptr()) };
        if name == c"." || name == c".." {
            continue;
        }
        if count == maximum {
            return Err(unverified());
        }
        count += 1;
        visit(name)?;
    }
    Ok(())
}
