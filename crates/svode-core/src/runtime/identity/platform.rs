#[cfg(not(windows))]
use std::io;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use uuid::Uuid;

#[cfg(not(windows))]
use super::PlatformIdentity;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::identity;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn identity() -> io::Result<PlatformIdentity> {
    // SAFETY: geteuid has no pointer arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let mut hostname = [0u8; 256];
    // SAFETY: the writable hostname buffer is valid for its entire length.
    if unsafe { libc::gethostname(hostname.as_mut_ptr().cast(), hostname.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let end = hostname
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(hostname.len());
    Ok(PlatformIdentity {
        machine: machine_id()?,
        account: uid.to_be_bytes().to_vec(),
        hostname: String::from_utf8_lossy(&hostname[..end]).into_owned(),
    })
}

#[cfg(target_os = "linux")]
fn machine_id() -> io::Result<Uuid> {
    for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        match std::fs::read_to_string(path) {
            Ok(value) => {
                if let Ok(id) = Uuid::parse_str(value.trim())
                    && !id.is_nil()
                {
                    return Ok(id);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no valid machine ID in /etc/machine-id or /var/lib/dbus/machine-id",
    ))
}

#[cfg(target_os = "macos")]
fn machine_id() -> io::Result<Uuid> {
    unsafe extern "C" {
        fn gethostuuid(id: *mut u8, wait: *const libc::timespec) -> libc::c_int;
    }

    let mut id = [0; 16];
    let timeout = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    // SAFETY: the output is a 16-byte UUID and the timeout is valid for the call.
    if unsafe { gethostuuid(id.as_mut_ptr(), &timeout) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let id = Uuid::from_bytes(id);
    if id.is_nil() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the host UUID is empty",
        ));
    }
    Ok(id)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn identity() -> io::Result<PlatformIdentity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "runtime identity is unavailable on this platform",
    ))
}
