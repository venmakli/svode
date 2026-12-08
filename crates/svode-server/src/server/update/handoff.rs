//! Native restart transport. An environment value only names the candidate
//! and inherited descriptor; each accepting owner proves its own authority.

use std::fs::File;
use std::io;
use std::os::fd::{FromRawFd, RawFd};

use super::Result;

pub(super) const RESTART_ENV: &str = "SVODE_INSTALL_RESTART";

pub(super) struct RestartDescriptor {
    pub(super) id: String,
    descriptor: RawFd,
}

impl RestartDescriptor {
    /// Called before the executor or workers start. No descendant inherits
    /// the restart transport environment.
    pub(super) fn read() -> Result<Option<Self>> {
        let Some(value) = std::env::var_os(RESTART_ENV) else {
            return Ok(None);
        };
        // SAFETY: the native restart owner runs before other threads.
        unsafe { std::env::remove_var(RESTART_ENV) };
        let (id, descriptor) = value
            .to_str()
            .and_then(|value| value.rsplit_once(':'))
            .ok_or("Invalid installation restart handoff")?;
        Ok(Some(Self {
            id: id.to_owned(),
            descriptor: descriptor.parse()?,
        }))
    }

    pub(super) fn inspect(&self) -> Result<libc::stat> {
        let mut actual = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat writes the initialized stat only on success.
        if self.descriptor < 3 || unsafe { libc::fstat(self.descriptor, actual.as_mut_ptr()) } != 0
        {
            return Err("Invalid installation restart descriptor".into());
        }
        Ok(unsafe { actual.assume_init() })
    }

    /// SAFETY: must be called only in the native pre-executor accepting
    /// process, once the specific inherited descriptor shape is verified
    /// and no other File owns it. This is transport ownership, not origin
    /// proof.
    pub(super) unsafe fn take(self) -> Result<(String, File)> {
        inheritable(self.descriptor, false)?;
        // SAFETY: the accepting restart owner has exclusive ownership.
        Ok((self.id, unsafe { File::from_raw_fd(self.descriptor) }))
    }
}

pub(super) fn inheritable(descriptor: RawFd, inherit: bool) -> io::Result<()> {
    // SAFETY: fcntl gets and changes flags of a verified owned descriptor.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    let flags = if inherit {
        flags & !libc::FD_CLOEXEC
    } else {
        flags | libc::FD_CLOEXEC
    };
    // SAFETY: F_SETFD takes the flags returned by F_GETFD.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
