use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::ptr::{NonNull, null_mut};

use uuid::Uuid;
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows_sys::Win32::Security::{
    GetLengthSid, GetTokenInformation, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};
use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::core::w;

use super::super::PlatformIdentity;

pub(in crate::runtime::identity) fn identity() -> io::Result<PlatformIdentity> {
    Ok(PlatformIdentity {
        machine: machine_id()?,
        account: account_sid()?,
        hostname: hostname()?,
    })
}

fn machine_id() -> io::Result<Uuid> {
    let mut buffer = [0u16; 64];
    let mut bytes = size_of::<[u16; 64]>() as u32;
    // SAFETY: the two strings are NUL-terminated and the writable buffer has
    // the specified length in bytes. No output value type is requested.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Microsoft\\Cryptography"),
            w!("MachineGuid"),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Uuid::parse_str(&String::from_utf16_lossy(&buffer[..end]))
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid MachineGuid"))
}

fn account_sid() -> io::Result<Vec<u8>> {
    #[repr(C)]
    struct TokenUserBuffer {
        user: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }

    let mut token: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess returns a process handle, and token points to
    // writable storage for the new handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful OpenProcessToken gives us ownership of token.
    let _token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut buffer = MaybeUninit::<TokenUserBuffer>::uninit();
    let mut bytes = 0;
    // SAFETY: the buffer starts aligned for TOKEN_USER and has room for the
    // appended maximum-length SID. The kernel writes the received length.
    if unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of::<TokenUserBuffer>() as u32,
            &mut bytes,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: success initialized TOKEN_USER and its SID within buffer.
    let sid = unsafe { (*buffer.as_ptr()).user.User.Sid };
    let sid = NonNull::new(sid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "account token has no SID"))?;
    // SAFETY: token information returned a valid SID which remains backed by
    // buffer until the bytes are copied.
    Ok(unsafe {
        let len = GetLengthSid(sid.as_ptr()) as usize;
        std::slice::from_raw_parts(sid.as_ptr().cast::<u8>(), len).to_vec()
    })
}

fn hostname() -> io::Result<String> {
    let mut buffer = [0u16; 256];
    let mut len = buffer.len() as u32;
    // SAFETY: the output buffer is writable for the given number of units.
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buffer.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf16_lossy(&buffer[..len as usize]))
}
