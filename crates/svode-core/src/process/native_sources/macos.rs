//! Local same-UID process evidence from libproc and dynamic code validity.
use super::*;
use std::ffi::c_void;
use std::os::unix::ffi::OsStrExt;

const PROC_UID_ONLY: u32 = 4; // sys/proc_info.h, effective UID filter
const MAX_PIDS: usize = 1_000_000;

pub(super) fn account_pids(uid: libc::uid_t) -> Option<AccountPids> {
    // SAFETY: null buffer asks libproc for the required byte count.
    let estimate = unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, std::ptr::null_mut(), 0) };
    if estimate <= 0 {
        return None;
    }
    let item = std::mem::size_of::<libc::pid_t>();
    let mut count = (estimate as usize).div_ceil(item).checked_add(64)?;
    for _ in 0..4 {
        if count > MAX_PIDS {
            return None;
        }
        let mut pids = vec![0; count];
        let bytes = i32::try_from(count.checked_mul(item)?).ok()?;
        // SAFETY: writable PID array with the exact supplied buffer size.
        let used =
            unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr().cast(), bytes) };
        if used <= 0 || used > bytes || !(used as usize).is_multiple_of(item) {
            return None;
        }
        if used == bytes {
            count = count.checked_mul(2)?;
            continue;
        }
        pids.truncate(used as usize / item);
        pids.retain(|pid| *pid > 0);
        pids.sort_unstable();
        pids.dedup();
        return Some(AccountPids {
            pids,
            uncertain: false,
        });
    }
    None
}

pub(super) fn process(pid: libc::pid_t) -> Presence<ProcessObservation> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: typed writable buffer; libproc initializes it on a full result.
    let actual = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if actual != size {
        return if actual <= 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            Presence::Gone
        } else {
            Presence::Unknown
        };
    }
    // SAFETY: full proc_bsdinfo result checked above.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid as u32 || info.pbi_start_tvsec == 0 || info.pbi_start_tvusec >= 1_000_000
    {
        return Presence::Unknown;
    }
    let Ok(parent) = libc::pid_t::try_from(info.pbi_ppid) else {
        return Presence::Unknown;
    };
    let Ok(group) = libc::pid_t::try_from(info.pbi_pgid) else {
        return Presence::Unknown;
    };
    Presence::Present(ProcessObservation {
        generation: Generation {
            pid,
            uid: info.pbi_uid,
            start: (info.pbi_start_tvsec, info.pbi_start_tvusec),
            dead: info.pbi_status == libc::SZOMB,
        },
        parent,
        group,
    })
}

pub(super) fn generation(pid: libc::pid_t) -> Presence<Generation> {
    match process(pid) {
        Presence::Present(process) => Presence::Present(process.generation),
        Presence::Gone => Presence::Gone,
        Presence::Unknown => Presence::Unknown,
    }
}

pub(super) fn loaded_path(pid: libc::pid_t) -> Presence<LoadedPath> {
    let mut bytes = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: writable path buffer of the SDK-defined maximum size.
    let count = unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
    if count <= 0 || count as usize >= bytes.len() {
        return Presence::Unknown;
    }
    let Some(end) = bytes.iter().position(|byte| *byte == 0) else {
        return Presence::Unknown;
    };
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]));
    if !safe_source_path(&path) {
        return Presence::Unknown;
    }
    Presence::Present(LoadedPath {
        path,
        deleted: false,
    })
}

pub(super) fn image_match(
    pid: libc::pid_t,
    _loaded: &LoadedPath,
    source: Option<&FileIdentity>,
) -> ImageMatch {
    // SecCodeCheckValidity is a check of the dynamic code reference, not
    // a claim from signing information or the current on-disk CDHash.
    // The installed SDK explicitly warns that signing information may
    // come from disk after replacement of the running code.
    let result = dynamic_validity(pid);
    match result {
        Some(0) if source.is_some() => ImageMatch::Current,
        Some(-67034) => ImageMatch::Stale, // errSecCSStaticCodeChanged
        _ => ImageMatch::Unknown,
    }
}

type CfRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFNumberCreate(allocator: CfRef, number_type: isize, value: *const c_void) -> CfRef;
    fn CFDictionaryCreate(
        allocator: CfRef,
        keys: *const CfRef,
        values: *const CfRef,
        count: isize,
        key_callbacks: CfRef,
        value_callbacks: CfRef,
    ) -> CfRef;
    fn CFRelease(value: CfRef);
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributePid: CfRef;
    fn SecCodeCopyGuestWithAttributes(
        host: CfRef,
        attributes: CfRef,
        flags: u32,
        guest: *mut CfRef,
    ) -> i32;
    fn SecCodeCheckValidity(code: CfRef, flags: u32, requirement: CfRef) -> i32;
}

struct OwnedCf(CfRef);
impl OwnedCf {
    fn from_created(value: CfRef) -> Option<Self> {
        if value.is_null() {
            None
        } else {
            Some(Self(value))
        }
    }
}
impl Drop for OwnedCf {
    fn drop(&mut self) {
        // SAFETY: retained CoreFoundation object owned by this guard.
        unsafe { CFRelease(self.0) };
    }
}

fn dynamic_validity(pid: libc::pid_t) -> Option<i32> {
    let null = std::ptr::null();
    // SAFETY: pid_t is a signed 32-bit integer, kCFNumberSInt32Type=3.
    let number = OwnedCf::from_created(unsafe {
        CFNumberCreate(null, 3, (&pid as *const libc::pid_t).cast())
    })?;
    // SAFETY: SDK-exported, process-lifetime CFString key.
    let keys = [unsafe { kSecGuestAttributePid }];
    if keys[0].is_null() {
        return None;
    }
    let values = [number.0];
    // SAFETY: initialized one-element key/value arrays. Null callbacks
    // retain neither value; both live until after the dictionary is released.
    let dictionary = OwnedCf::from_created(unsafe {
        CFDictionaryCreate(null, keys.as_ptr(), values.as_ptr(), 1, null, null)
    })?;
    let mut code = null;
    // SAFETY: retained code reference returned on success; valid dictionary.
    if unsafe { SecCodeCopyGuestWithAttributes(null, dictionary.0, 0, &mut code) } != 0 {
        return None;
    }
    let code = OwnedCf::from_created(code)?;
    // SAFETY: live dynamic SecCodeRef and default options; no code execution,
    // signal, requirement mutation or privileged access.
    Some(unsafe { SecCodeCheckValidity(code.0, 0, null) })
}
