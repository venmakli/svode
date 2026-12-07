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

// The macOS ABI returns argc, the exec pathname, NUL padding, argv and
// data following argv. Cap the native buffer independently of caller data.
const MAX_PROCARGS2_BUFFER: usize = 1024 * 1024;

pub(super) fn argv_matches(pid: libc::pid_t, expected: &ExpectedArgv<'_>) -> bool {
    let mut argmax: libc::c_int = 0;
    let mut length = std::mem::size_of_val(&argmax);
    let mut argmax_mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: native sysctl uses the provided writable int and size, no
    // input data or mutation. Refuse unexpected ABI length/size.
    let status = unsafe {
        libc::sysctl(
            argmax_mib.as_mut_ptr(),
            argmax_mib.len() as u32,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || length != std::mem::size_of_val(&argmax) {
        return false;
    }
    let Ok(capacity) = usize::try_from(argmax) else {
        return false;
    };
    if !(std::mem::size_of::<libc::c_int>()..=MAX_PROCARGS2_BUFFER).contains(&capacity) {
        return false;
    }
    let mut bytes = vec![0u8; capacity];
    let mut length = capacity;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: fixed kernel MIB for the verified same-account process;
    // writable bounded buffer and size, read-only query.
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            bytes.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    let matches = status == 0
        && bytes
            .get(..length)
            .is_some_and(|bytes| procargs2_matches(bytes, expected));
    // Do not retain the native buffer. KERN_PROCARGS2 has data after
    // argv which was neither parsed nor logged.
    bytes.fill(0);
    matches
}

fn procargs2_matches(bytes: &[u8], expected: &ExpectedArgv<'_>) -> bool {
    let int_size = std::mem::size_of::<libc::c_int>();
    let Some(header) = bytes.get(..int_size) else {
        return false;
    };
    let Ok(header) = header.try_into() else {
        return false;
    };
    let argc = libc::c_int::from_ne_bytes(header);
    if usize::try_from(argc).ok() != Some(expected.count()) {
        return false;
    }
    // Require the exact direct absolute exec path, not a basename or
    // interpreter shortcut, followed by the native NUL separator/padding.
    let Some(rest) = bytes
        .get(int_size..)
        .and_then(|bytes| bytes.strip_prefix(expected.program))
        .and_then(|bytes| bytes.strip_prefix(&[0]))
    else {
        return false;
    };
    // Native 64-bit Mac exec strings start at pointer alignment from
    // the exec-path field. Require this exact observed layout instead
    // of skipping arbitrary zeros (which could hide an empty argv[0]).
    // Other/malformed layouts are not a supported direct observation.
    let terminated = expected.program.len() + 1;
    let padding = terminated.next_multiple_of(std::mem::size_of::<usize>()) - terminated;
    let Some(zeroes) = rest.get(..padding) else {
        return false;
    };
    if zeroes.iter().any(|byte| *byte != 0) {
        return false;
    }
    // Only compare argc expected argv strings. Never inspect, convert or
    // log the bytes following that exact sequence.
    expected.matches_prefix(&rest[padding..])
}

pub(super) fn working_directory(pid: libc::pid_t) -> Option<NativeWorkingDirectory> {
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
    // SAFETY: full writable SDK-defined proc_vnodepathinfo result.
    let actual = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if actual != size {
        return None;
    }
    // SAFETY: exact complete native struct result checked above.
    let info = unsafe { info.assume_init() };
    let cwd = info.pvi_cdir;
    let stat = cwd.vip_vi.vi_stat;
    if stat.vst_mode & libc::S_IFMT != libc::S_IFDIR {
        return None;
    }
    let bytes: Vec<_> = cwd
        .vip_path
        .iter()
        .flatten()
        .map(|byte| *byte as u8)
        .collect();
    let end = bytes.iter().position(|byte| *byte == 0)?;
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end]));
    if !path.is_absolute() {
        return None;
    }
    Some(NativeWorkingDirectory {
        path,
        identity: DirectoryIdentity {
            device: stat.vst_dev as u64,
            inode: stat.vst_ino,
        },
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_native_argv_parser_refuses_malformed_procargs2_without_reading_tail() {
        let program = b"/tmp/direct";
        let args = vec!["two words".into(), "Своде".into(), String::new()];
        let expected = ExpectedArgv::new(program, &args).unwrap();
        let mut header = (expected.count() as libc::c_int).to_ne_bytes().to_vec();
        header.extend_from_slice(program);
        header.push(0);
        let padding =
            (program.len() + 1).next_multiple_of(std::mem::size_of::<usize>()) - program.len() - 1;
        header.extend(std::iter::repeat_n(0, padding));
        let argv = "/tmp/direct\0two words\0Своде\0\0".as_bytes();
        let exact = [header.as_slice(), argv].concat();
        assert!(procargs2_matches(&exact, &expected));
        // These bytes belong to post-argv data. Match only the declared
        // exact argv; even malformed/non-UTF8 tail data is not interpreted.
        let unread_tail = [exact.as_slice(), b"\xffnot-argv\0\xff"].concat();
        assert!(procargs2_matches(&unread_tail, &expected));
        assert!(!procargs2_matches(&exact[..exact.len() - 1], &expected));
        let mut wrong_count = exact.clone();
        wrong_count[..4].copy_from_slice(&0i32.to_ne_bytes());
        assert!(!procargs2_matches(&wrong_count, &expected));
        wrong_count[..4].copy_from_slice(&5i32.to_ne_bytes());
        assert!(!procargs2_matches(&wrong_count, &expected));
        wrong_count[..4].copy_from_slice(&(-1i32).to_ne_bytes());
        assert!(!procargs2_matches(&wrong_count, &expected));
        let extra_padding_or_empty_argv0 = [header.as_slice(), b"\0", argv].concat();
        assert!(!procargs2_matches(&extra_padding_or_empty_argv0, &expected));
        let wrong_path = [&header[..header.len() - padding - 1], b"x\0", argv].concat();
        assert!(!procargs2_matches(&wrong_path, &expected));
        let wrong_argv = [header.as_slice(), "direct\0two words\0Своде\0\0".as_bytes()].concat();
        assert!(!procargs2_matches(&wrong_argv, &expected));
    }
}
