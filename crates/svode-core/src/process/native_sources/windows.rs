//! Windows native process generation, loaded-image, and same-account live
//! source observation for installed Desktop/server admission.

use super::*;
use std::{
    collections::HashSet,
    ffi::OsString,
    fs::{File, OpenOptions},
    io,
    mem::{size_of, size_of_val, zeroed},
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
    ptr::null_mut,
};

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, FILETIME, HANDLE,
        INVALID_HANDLE_VALUE, STATUS_PENDING, WAIT_OBJECT_0,
    },
    Security::{EqualSid, GetTokenInformation, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, FileBasicInfo,
        FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, GetFileType,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, GetProcessTimes,
            OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            QueryFullProcessImageNameW, WaitForSingleObject,
        },
    },
};

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: owns the non-pseudo Win32 handle.
        unsafe { CloseHandle(self.0) };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Generation {
    pub pid: u32,
    pub creation_time: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ProcessObservation {
    pub generation: Generation,
    pub parent: u32,
}

/// Exact regular NTFS file identity, not a package-content manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileIdentity {
    volume: u64,
    id: [u8; 16],
    size: u64,
    created: i64,
    written: i64,
    changed: i64,
}

impl FileIdentity {
    fn read(path: &Path) -> Option<Self> {
        let canonical = std::fs::canonicalize(path).ok()?;
        if canonical != path {
            return None;
        }
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        Self::from_handle(&file)
    }

    fn from_handle(file: &File) -> Option<Self> {
        let handle = file.as_raw_handle();
        // SAFETY: live disk handle for read-only attribute queries.
        if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
            return None;
        }
        // SAFETY: POD Win32 output structs initialized before Win32 queries.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        let mut id_info: FILE_ID_INFO = unsafe { zeroed() };
        let mut basic: FILE_BASIC_INFO = unsafe { zeroed() };
        // SAFETY: live handle and initialized output structs with exact sizes.
        let ok = unsafe {
            GetFileInformationByHandle(handle, &mut info) != 0
                && GetFileInformationByHandleEx(
                    handle,
                    FileIdInfo,
                    (&mut id_info as *mut FILE_ID_INFO).cast(),
                    size_of::<FILE_ID_INFO>() as u32,
                ) != 0
                && GetFileInformationByHandleEx(
                    handle,
                    FileBasicInfo,
                    (&mut basic as *mut FILE_BASIC_INFO).cast(),
                    size_of::<FILE_BASIC_INFO>() as u32,
                ) != 0
        };
        if !ok
            || id_info.VolumeSerialNumber == 0
            || id_info.FileId.Identifier == [0; 16]
            || info.dwFileAttributes
                & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE)
                != 0
            || info.nNumberOfLinks != 1
        {
            return None;
        }
        Some(Self {
            volume: id_info.VolumeSerialNumber,
            id: id_info.FileId.Identifier,
            size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
            created: basic.CreationTime,
            written: basic.LastWriteTime,
            changed: basic.ChangeTime,
        })
    }
}

struct TokenUserBuf {
    words: Vec<usize>,
}

impl TokenUserBuf {
    fn for_process(process: HANDLE) -> Option<Self> {
        let mut token = null_mut();
        // SAFETY: queries process token with read-only TOKEN_QUERY access.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 || token.is_null() {
            return None;
        }
        let token = OwnedHandle(token);
        let mut length = 0u32;
        // SAFETY: documented size query with null output buffer.
        let ok = unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut length) };
        if ok != 0
            || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
            || (length as usize) < size_of::<TOKEN_USER>()
        {
            return None;
        }
        let mut words = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
        // SAFETY: aligned writable buffer sized to the exact reported byte length.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                words.as_mut_ptr().cast(),
                size_of_val(&words[..]) as u32,
                &mut length,
            )
        } == 0
        {
            return None;
        }
        Some(Self { words })
    }

    fn sid(&self) -> PSID {
        // SAFETY: initialized TOKEN_USER within self.words.
        unsafe { (*self.words.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn same_account(&self, other: &Self) -> bool {
        let left = self.sid();
        let right = other.sid();
        if left.is_null() || right.is_null() {
            return false;
        }
        // SAFETY: both SIDs remain live inside their TokenUserBuf allocations.
        unsafe { EqualSid(left, right) != 0 }
    }
}

fn current_account() -> Option<TokenUserBuf> {
    // SAFETY: GetCurrentProcess returns the current process pseudo-handle.
    TokenUserBuf::for_process(unsafe { GetCurrentProcess() })
}

fn filetime_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn process_generation(handle: HANDLE, pid: u32) -> Option<Generation> {
    let mut exit_code = 0u32;
    // SAFETY: live process handle and writable output.
    if unsafe { GetExitCodeProcess(handle, &mut exit_code) } == 0
        || exit_code != STATUS_PENDING as u32
    {
        return None;
    }
    // SAFETY: POD Win32 FILETIME output structs initialized before GetProcessTimes.
    let mut created: FILETIME = unsafe { zeroed() };
    let mut exited: FILETIME = unsafe { zeroed() };
    let mut kernel: FILETIME = unsafe { zeroed() };
    let mut user: FILETIME = unsafe { zeroed() };
    // SAFETY: live process handle and writable FILETIME outputs.
    if unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let creation_time = filetime_u64(created);
    (creation_time != 0).then_some(Generation { pid, creation_time })
}

fn process_image_path(handle: HANDLE) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 4096];
    let mut len = buffer.len() as u32;
    // SAFETY: live process handle and writable UTF-16 output buffer.
    if unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) } == 0
        || len == 0
        || len as usize >= buffer.len()
    {
        return None;
    }
    let raw = PathBuf::from(OsString::from_wide(&buffer[..len as usize]));
    std::fs::canonicalize(&raw).ok()
}

struct SnapshotEntry {
    pid: u32,
    parent_pid: u32,
    exe_name: String,
}

fn snapshot_processes() -> Option<Vec<SnapshotEntry>> {
    // SAFETY: TH32CS_SNAPPROCESS enumerates system processes read-only.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return None;
    }
    let snapshot = OwnedHandle(snapshot);
    // SAFETY: POD Win32 struct with required dwSize initialized.
    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: valid snapshot handle and initialized PROCESSENTRY32W.
    if unsafe { Process32FirstW(snapshot.0, &mut entry) } == 0 {
        return None;
    }
    let mut out = Vec::new();
    loop {
        let len = entry
            .szExeFile
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(entry.szExeFile.len());
        let exe_name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        out.push(SnapshotEntry {
            pid: entry.th32ProcessID,
            parent_pid: entry.th32ParentProcessID,
            exe_name,
        });
        // SAFETY: valid snapshot handle and initialized PROCESSENTRY32W.
        if unsafe { Process32NextW(snapshot.0, &mut entry) } == 0 {
            break;
        }
    }
    Some(out)
}

fn parent_pid_for(pid: u32) -> Option<u32> {
    snapshot_processes()?
        .into_iter()
        .find(|entry| entry.pid == pid)
        .map(|entry| entry.parent_pid)
}

fn safe_source_path(path: &Path) -> bool {
    if !path.is_absolute() || path.file_name().is_none() {
        return false;
    }
    let mut components = path.components();
    let valid_prefix = matches!(
        components.next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    );
    valid_prefix && components.all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

fn open_same_account_process(pid: u32, account: &TokenUserBuf) -> Option<OwnedHandle> {
    if pid == 0 {
        return None;
    }
    // SAFETY: read-only limited process query.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let handle = OwnedHandle(handle);
    let peer_account = TokenUserBuf::for_process(handle.0)?;
    if !account.same_account(&peer_account) {
        return None;
    }
    Some(handle)
}

pub(super) fn observe_current_source() -> Result<CurrentNativeSource, NativeSourceProcessError> {
    let error = NativeSourceProcessError::CurrentImageUnverified;
    // SAFETY: no pointer arguments.
    let pid = unsafe { GetCurrentProcessId() };
    let process = unsafe { GetCurrentProcess() };
    let before = process_generation(process, pid).ok_or(error)?;
    let path = process_image_path(process).ok_or(error)?;
    if !safe_source_path(&path) {
        return Err(error);
    }
    let identity = FileIdentity::read(&path).ok_or(error)?;
    let after_path = process_image_path(process).ok_or(error)?;
    let after = process_generation(process, pid).ok_or(error)?;
    if after_path != path || after != before || FileIdentity::read(&path) != Some(identity) {
        return Err(error);
    }
    Ok(CurrentNativeSource {
        path,
        generation: before,
        identity,
    })
}

pub(super) fn observe_same_account_process(pid: u32) -> Option<NativeProcessObservation> {
    let account = current_account()?;
    let handle = open_same_account_process(pid, &account)?;
    let before = process_generation(handle.0, pid)?;
    let parent = parent_pid_for(pid)?;
    let after = process_generation(handle.0, pid)?;
    if before != after {
        return None;
    }
    Some(NativeProcessObservation(ProcessObservation {
        generation: before,
        parent,
    }))
}

pub(super) fn current_parent_pid() -> Option<u32> {
    // SAFETY: no pointer arguments.
    parent_pid_for(unsafe { GetCurrentProcessId() })
}

pub(super) fn direct_parent(child: &ProcessObservation, parent: &ProcessObservation) -> bool {
    child.parent == parent.generation.pid
        && child.generation.pid != parent.generation.pid
        && child.generation.creation_time >= parent.generation.creation_time
}

pub(super) fn exit_probe(observed: &ProcessObservation) -> impl Fn() -> bool {
    let generation = observed.generation;
    // Pin the exact kernel object before the check. Failure to open or
    // query a process, including a reused PID, never proves its exit.
    // SAFETY: the PID is from the prior native observation, no pointers.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            generation.pid,
        )
    };
    let process = std::ptr::NonNull::new(handle)
        .map(|handle| OwnedHandle(handle.as_ptr()))
        .filter(|handle| process_generation(handle.0, generation.pid) == Some(generation));
    move || {
        process.as_ref().is_some_and(|handle| {
            // SAFETY: the retained process handle has SYNCHRONIZE access.
            unsafe { WaitForSingleObject(handle.0, 0) == WAIT_OBJECT_0 }
        })
    }
}

pub(super) fn observe_executable_source(path: &Path) -> Option<NativeExecutableSource> {
    let canonical = std::fs::canonicalize(path).ok()?;
    if !safe_source_path(&canonical) {
        return None;
    }
    let identity = FileIdentity::read(&canonical)?;
    Some(NativeExecutableSource {
        path: canonical,
        identity,
    })
}

pub(super) fn matches_loaded(
    source: &NativeExecutableSource,
    process: &NativeProcessObservation,
) -> bool {
    let Some(account) = current_account() else {
        return false;
    };
    let Some(handle) = open_same_account_process(process.0.generation.pid, &account) else {
        return false;
    };
    let Some(before) = process_generation(handle.0, process.0.generation.pid) else {
        return false;
    };
    if before != process.0.generation {
        return false;
    }
    let Some(loaded) = process_image_path(handle.0) else {
        return false;
    };
    if loaded != source.path || FileIdentity::read(&loaded) != Some(source.identity) {
        return false;
    }
    process_generation(handle.0, process.0.generation.pid) == Some(process.0.generation)
        && process.is_current()
}

pub(super) fn observe(
    current_source: &Path,
    supported_locations: &[PathBuf],
    target_parent: Option<(&NativeProcessObservation, &NativeExecutableSource)>,
) -> Result<NoObservedLiveSource, NativeSourceProcessError> {
    let current = observe_current_source()?;
    let current_canonical = std::fs::canonicalize(current_source)
        .map_err(|_| NativeSourceProcessError::CurrentImageUnverified)?;
    if current.path != current_canonical {
        return Err(NativeSourceProcessError::CurrentImageUnverified);
    }
    if supported_locations.is_empty() {
        return Err(NativeSourceProcessError::UnverifiedScope);
    }
    let mut canonical_locations = HashSet::new();
    let mut location_identities = HashSet::new();
    let mut watched_names = HashSet::new();
    for location in supported_locations {
        if !safe_source_path(location) {
            return Err(NativeSourceProcessError::UnverifiedScope);
        }
        if let Some(name) = location.file_name().and_then(|name| name.to_str()) {
            watched_names.insert(name.to_ascii_lowercase());
        }
        if let Ok(canonical) = std::fs::canonicalize(location) {
            if let Some(identity) = FileIdentity::read(&canonical) {
                location_identities.insert((identity.volume, identity.id));
            }
            canonical_locations.insert(canonical);
        }
        canonical_locations.insert(location.clone());
    }
    if let Some((parent, source)) = target_parent {
        let current_obs = observe_same_account_process(current.generation.pid)
            .ok_or(NativeSourceProcessError::CurrentImageUnverified)?;
        if !current_obs.is_direct_child_of(parent) || !matches_loaded(source, parent) {
            return Err(NativeSourceProcessError::GenerationUnverified);
        }
    }

    let account = current_account().ok_or(NativeSourceProcessError::GenerationUnverified)?;
    let entries = snapshot_processes().ok_or(NativeSourceProcessError::GenerationUnverified)?;
    for entry in entries {
        if entry.pid == 0 || entry.pid == 4 || entry.pid == current.generation.pid {
            continue;
        }
        // SAFETY: read-only limited process query.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.pid) };
        if handle.is_null() {
            let error = io::Error::last_os_error();
            // Fail closed if an inaccessible process (e.g. elevated Svode)
            // bears any watched Svode executable name.
            if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                && watched_names.contains(&entry.exe_name.to_ascii_lowercase())
            {
                return Err(NativeSourceProcessError::GenerationUnverified);
            }
            continue;
        }
        let handle = OwnedHandle(handle);
        let Some(peer_account) = TokenUserBuf::for_process(handle.0) else {
            if watched_names.contains(&entry.exe_name.to_ascii_lowercase()) {
                return Err(NativeSourceProcessError::GenerationUnverified);
            }
            continue;
        };
        if !account.same_account(&peer_account) {
            continue;
        }
        let Some(generation) = process_generation(handle.0, entry.pid) else {
            continue;
        };
        let Some(image) = process_image_path(handle.0) else {
            if watched_names.contains(&entry.exe_name.to_ascii_lowercase()) {
                return Err(NativeSourceProcessError::GenerationUnverified);
            }
            continue;
        };
        let identity_match = FileIdentity::read(&image)
            .is_some_and(|id| location_identities.contains(&(id.volume, id.id)));
        let path_match = canonical_locations.contains(&image);
        if path_match || identity_match {
            if let Some((parent, source)) = target_parent
                && generation == parent.0.generation
                && matches_loaded(source, parent)
            {
                continue;
            }
            return Err(NativeSourceProcessError::KnownLiveSource);
        }
    }

    if observe_current_source()? != current {
        return Err(NativeSourceProcessError::CurrentImageUnverified);
    }
    Ok(NoObservedLiveSource { _private: () })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "only run by the native process exit probe"]
    fn wait_for_input_close() {
        use std::io::Read;
        assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn peer_exit_requires_the_retained_handle_of_the_verified_generation() {
        use std::process::{Command, Stdio};
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "process::native_sources::native::tests::wait_for_input_close",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let peer = observe_same_account_process(child.id()).unwrap();
        let exited = peer.exit_probe();
        let mut reused = peer.clone();
        reused.0.generation.creation_time ^= 1;
        let other = reused.exit_probe();
        assert!(!exited());
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        assert!(exited());
        assert!(!other());
    }
}
