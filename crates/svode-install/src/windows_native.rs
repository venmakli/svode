//! Windows native security descriptors, private file-lock primitives, and
//! physical descriptor verification shared by the single `svode-install` owner.

use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    mem::{size_of, size_of_val, zeroed},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{addr_of, null_mut},
};

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER,
        ERROR_LOCK_VIOLATION, ERROR_PATH_NOT_FOUND, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE, LocalFree,
    },
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SE_FILE_OBJECT,
        },
        CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl,
        GetTokenInformation, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PSID,
        SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS,
        FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK,
        FileBasicInfo, FileIdInfo, GetDriveTypeW, GetFileInformationByHandle,
        GetFileInformationByHandleEx, GetFileType, GetVolumeInformationByHandleW,
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE,
        UnlockFileEx,
    },
    System::{
        Com::CoTaskMemFree,
        IO::OVERLAPPED,
        SystemServices::ACCESS_ALLOWED_ACE_TYPE,
        Threading::{GetCurrentProcess, OpenProcessToken},
        WindowsProgramming::DRIVE_FIXED,
    },
    UI::Shell::{FOLDERID_Profile, SHGetKnownFolderPath},
};

use crate::InstallError;

pub(crate) const INSTALL_LOCK_FILE: &str = "install.lock";
pub(crate) const RUNTIME_LOCK_FILE: &str = "runtime.lock";

struct Token(HANDLE);
impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: owns the non-pseudo handle returned by OpenProcessToken.
        unsafe { CloseHandle(self.0) };
    }
}

struct LocalAllocation(*mut c_void);
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: owns the LocalAlloc buffer returned by Win32 security APIs.
        unsafe { LocalFree(self.0) };
    }
}

struct CoTaskAllocation(*mut u16);
impl Drop for CoTaskAllocation {
    fn drop(&mut self) {
        // SAFETY: owns the COM allocator string returned by SHGetKnownFolderPath.
        unsafe { CoTaskMemFree(self.0.cast()) };
    }
}

pub(crate) fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn checked(ok: i32, path: &Path) -> Result<(), InstallError> {
    if ok == 0 {
        Err(InstallError::io(path, io::Error::last_os_error()))
    } else {
        Ok(())
    }
}

fn security_error(path: &Path) -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_PERMISSIONS_UNVERIFIED",
        format!(
            "The Windows installation descriptor or ACL is unverified: {}",
            path.display()
        ),
    )
}

fn sid_string(sid: PSID) -> Result<String, InstallError> {
    let unavailable = || {
        InstallError::new(
            "INSTALL_LEGACY_SOURCE_UNVERIFIED",
            "The native Windows account identity is unavailable",
        )
    };
    if sid.is_null() {
        return Err(unavailable());
    }
    let mut string = null_mut();
    // SAFETY: caller keeps the backing SID allocation live during conversion.
    if unsafe { ConvertSidToStringSidW(sid, &mut string) } == 0 || string.is_null() {
        return Err(unavailable());
    }
    let _allocation = LocalAllocation(string.cast());
    let mut count = 0;
    // SAFETY: ConvertSidToStringSidW returns a NUL-terminated UTF-16 string.
    let value = unsafe {
        while *string.add(count) != 0 {
            count += 1;
        }
        String::from_utf16(std::slice::from_raw_parts(string, count))
    };
    value.map_err(|_| unavailable())
}

pub(crate) fn owner_sid() -> Result<String, InstallError> {
    let unavailable = || {
        InstallError::new(
            "INSTALL_LEGACY_SOURCE_UNVERIFIED",
            "The native Windows account identity is unavailable",
        )
    };
    let mut token = null_mut();
    // SAFETY: queries current process token into a valid output pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(unavailable());
    }
    let token = Token(token);
    let mut length = 0u32;
    // SAFETY: documented size query with null buffer and valid length pointer.
    let ok = unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut length) };
    if ok != 0
        || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
        || (length as usize) < size_of::<TOKEN_USER>()
    {
        return Err(unavailable());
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
        return Err(unavailable());
    }
    // SAFETY: GetTokenInformation initialized TOKEN_USER and its inline SID.
    sid_string(unsafe { (*words.as_ptr().cast::<TOKEN_USER>()).User.Sid })
}

/// Strip the Win32 `\\?\` verbatim disk prefix (`\\?\C:\...` -> `C:\...`)
/// when present on an ordinary fixed-disk path.
pub(crate) fn strip_verbatim_disk(path: &Path) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
        && rest.as_bytes().get(2) == Some(&b'\\')
    {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

pub(crate) fn same_canonical_path(path: &Path) -> bool {
    path.canonicalize()
        .ok()
        .is_some_and(|canonical| canonical == path || strip_verbatim_disk(&canonical) == path)
}

pub(crate) fn effective_profile_dir() -> Result<PathBuf, InstallError> {
    let unverified = || {
        InstallError::new(
            "INSTALL_LEGACY_SOURCE_UNVERIFIED",
            "The native effective account home is unavailable or unverified",
        )
    };
    let mut raw: *mut u16 = null_mut();
    // SAFETY: FOLDERID_Profile is a static GUID; output pointer is valid and
    // freed via CoTaskMemFree on drop.
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_Profile, 0, null_mut(), &mut raw) };
    if hr < 0 || raw.is_null() {
        return Err(unverified());
    }
    let _guard = CoTaskAllocation(raw);
    let mut count = 0;
    // SAFETY: SHGetKnownFolderPath returns a NUL-terminated UTF-16 path.
    let units = unsafe {
        while *raw.add(count) != 0 {
            count += 1;
        }
        std::slice::from_raw_parts(raw, count)
    };
    let path = PathBuf::from(std::ffi::OsString::from_wide(units));
    let canonical = require_ordinary_disk_path(&path, true).map_err(|_| unverified())?;
    let normalized = strip_verbatim_disk(&canonical);
    if normalized.parent().is_none() {
        return Err(unverified());
    }
    Ok(normalized)
}

fn security_descriptor(owner: &str, directory: bool) -> Result<LocalAllocation, InstallError> {
    let flags = if directory { "OICI" } else { "" };
    let sddl: Vec<u16> = format!("O:{owner}D:P(A;{flags};GA;;;{owner})")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = null_mut();
    // SAFETY: NUL-terminated SDDL string and valid output allocation pointer.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
        || descriptor.is_null()
    {
        return Err(InstallError::new(
            "INSTALL_IO_ERROR",
            format!(
                "Could not construct private Windows security descriptor: {}",
                io::Error::last_os_error()
            ),
        ));
    }
    Ok(LocalAllocation(descriptor))
}

fn security_attributes(descriptor: &LocalAllocation) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    }
}

/// Stable native NTFS identity + mutable metadata snapshot of a live handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub volume: u64,
    pub id: [u8; 16],
    pub attributes: u32,
    pub size: u64,
    pub links: u32,
    pub created: i64,
    pub written: i64,
    pub changed: i64,
}

impl FileIdentity {
    pub(crate) fn same_incarnation(&self, other: &Self) -> bool {
        self.volume == other.volume && self.id == other.id && self.created == other.created
    }
}

pub(crate) fn observe_handle(file: &File, path: &Path) -> Result<FileIdentity, InstallError> {
    let handle = file.as_raw_handle();
    // SAFETY: live handle for read-only metadata queries.
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(security_error(path));
    }
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut id_info = FILE_ID_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: valid handle and initialized output structs with exact byte sizes.
    unsafe {
        checked(GetFileInformationByHandle(handle, &mut info), path)?;
        checked(
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&mut id_info as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            ),
            path,
        )?;
        checked(
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ),
            path,
        )?;
    }
    if id_info.VolumeSerialNumber == 0 || id_info.FileId.Identifier == [0; 16] {
        return Err(security_error(path));
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0 {
        return Err(security_error(path));
    }
    Ok(FileIdentity {
        volume: id_info.VolumeSerialNumber,
        id: id_info.FileId.Identifier,
        attributes: info.dwFileAttributes,
        size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
        links: info.nNumberOfLinks,
        created: basic.CreationTime,
        written: basic.LastWriteTime,
        changed: basic.ChangeTime,
    })
}

fn verify_ntfs(file: &File, path: &Path) -> Result<(), InstallError> {
    let mut fs_name = [0u16; 64];
    // SAFETY: live handle and writable filesystem name buffer.
    checked(
        unsafe {
            GetVolumeInformationByHandleW(
                file.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            )
        },
        path,
    )?;
    if fs_name[..5] != [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0] {
        return Err(security_error(path));
    }
    Ok(())
}

// Fresh Windows profiles can be created by LocalSystem. The OS grants this
// capability traversal on the profile root itself, without listing, writing
// or inheritance. Match the complete protected descriptor, never a SID prefix.
const PROFILE_TRAVERSE_SID: &str = "S-1-15-3-65536-599108337-2355189375-1353122160-3480128286-3345335107-485756383-4087318168-230526575";

fn system_profile_acl(
    path: &Path,
    account: &str,
    object_owner: &str,
    directory: bool,
    private: bool,
    protected: bool,
    allowed: &[(String, u32, u32)],
) -> bool {
    let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    let expected = [
        ("S-1-5-18", inherit, FILE_ALL_ACCESS),
        ("S-1-5-32-544", inherit, FILE_ALL_ACCESS),
        (account, inherit, FILE_ALL_ACCESS),
        (PROFILE_TRAVERSE_SID, 0, FILE_TRAVERSE | SYNCHRONIZE),
    ];
    directory
        && !private
        && protected
        && object_owner == "S-1-5-18"
        && allowed.len() == expected.len()
        && expected.into_iter().all(|entry| {
            allowed
                .iter()
                .any(|(sid, flags, mask)| (sid.as_str(), *flags, *mask) == entry)
        })
        && effective_profile_dir().is_ok_and(|profile| {
            path == profile
                || profile
                    .canonicalize()
                    .is_ok_and(|canonical| path == canonical)
        })
}

/// Verify an already-open Win32 handle: NTFS disk object, exact type, no
/// reparse point, single link for regular files, owner SID, and DACL policy.
/// When `private` is true, requires a protected owner-only DACL (1 ACE).
/// Ordinary objects require the current user as owner with ACEs limited to
/// that user, LocalSystem or Administrators. Only the exact native profile
/// parent can instead have the OS-created root descriptor above.
pub(crate) fn verify_handle(
    file: &File,
    path: &Path,
    owner: &str,
    directory: bool,
    private: bool,
) -> Result<FileIdentity, InstallError> {
    let identity = observe_handle(file, path)?;
    if (identity.attributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || (!directory && identity.links != 1)
    {
        return Err(security_error(path));
    }
    verify_ntfs(file, path)?;

    let mut sid = null_mut();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: GetSecurityInfo allocates descriptor; sid and acl live within it.
    let result = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut sid,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if result != 0 {
        return Err(InstallError::io(
            path,
            io::Error::from_raw_os_error(result as i32),
        ));
    }
    let _descriptor = LocalAllocation(descriptor);
    let object_owner = sid_string(sid)?;
    if acl.is_null() {
        return Err(security_error(path));
    }

    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: descriptor is valid and output pointers are initialized.
    checked(
        unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) },
        path,
    )?;
    // SAFETY: acl is non-null from GetSecurityInfo.
    let count = unsafe { (*acl).AceCount };
    if private && (control & SE_DACL_PROTECTED == 0 || count != 1) {
        return Err(security_error(path));
    }
    if count == 0 || (object_owner != owner && count != 4) {
        return Err(security_error(path));
    }
    let mut profile = Vec::new();
    for index in 0..count {
        let mut ace = null_mut();
        // SAFETY: index < AceCount within this allocated ACL.
        checked(unsafe { GetAce(acl, u32::from(index), &mut ace) }, path)?;
        // SAFETY: inspect common ACE_HEADER before reading ACCESS_ALLOWED_ACE.
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || (header.AceSize as usize) < size_of::<ACCESS_ALLOWED_ACE>()
        {
            return Err(security_error(path));
        }
        // SAFETY: type and size were checked above. The variable-length
        // inline SID starts at SidStart, immediately after the access mask.
        let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
        let (trustee, mask) = unsafe { (addr_of!((*allowed).SidStart), (*allowed).Mask) };
        let trustee = sid_string(trustee.cast_mut().cast())?;
        if object_owner != owner {
            profile.push((trustee, u32::from(header.AceFlags), mask));
            continue;
        }
        if trustee != owner && (private || !matches!(trustee.as_str(), "S-1-5-18" | "S-1-5-32-544"))
        {
            return Err(security_error(path));
        }
    }
    if object_owner != owner
        && !system_profile_acl(
            path,
            owner,
            &object_owner,
            directory,
            private,
            control & SE_DACL_PROTECTED != 0,
            &profile,
        )
    {
        return Err(security_error(path));
    }
    Ok(identity)
}

/// Verify that `path` currently resolves (without following reparse points) to
/// the exact same NTFS object as `held`, and still satisfies ACL policy.
pub(crate) fn require_same_open(
    path: &Path,
    held: &File,
    owner: &str,
    directory: bool,
    private: bool,
) -> Result<FileIdentity, InstallError> {
    let expected = verify_handle(held, path, owner, directory, private)?;
    let current = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|error| InstallError::io(path, error))?;
    let actual = verify_handle(&current, path, owner, directory, private)?;
    if !expected.same_incarnation(&actual) {
        return Err(security_error(path));
    }
    Ok(actual)
}

pub(crate) fn require_ordinary_disk_path(
    path: &Path,
    directory: bool,
) -> Result<PathBuf, InstallError> {
    let drive = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => return Err(security_error(path)),
        },
        _ => return Err(security_error(path)),
    };
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(security_error(path));
    }
    let drive_root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: fixed NUL-terminated drive-root path.
    if unsafe { GetDriveTypeW(drive_root.as_ptr()) } != DRIVE_FIXED {
        return Err(security_error(path));
    }
    for (index, member) in path.ancestors().enumerate() {
        if member.parent().is_none() {
            break;
        }
        let info = fs::symlink_metadata(member).map_err(|error| InstallError::io(member, error))?;
        use std::os::windows::fs::MetadataExt;
        if (directory || index > 0) != info.is_dir()
            || (!directory && index == 0 && !info.is_file())
            || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(security_error(member));
        }
    }
    path.canonicalize()
        .map_err(|error| InstallError::io(path, error))
}

pub(crate) fn open_dir_handle(
    path: &Path,
    owner: &str,
    private: bool,
) -> Result<(File, FileIdentity), InstallError> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| InstallError::io(path, error))?;
    let identity = verify_handle(&file, path, owner, true, private)?;
    Ok((file, identity))
}

pub(crate) fn create_private_dir(path: &Path) -> Result<(File, FileIdentity), InstallError> {
    let owner = owner_sid()?;
    let descriptor = security_descriptor(&owner, true)?;
    let attrs = security_attributes(&descriptor);
    // SAFETY: wide path and security attributes remain live across the call.
    let ok = unsafe { CreateDirectoryW(wide_path(path).as_ptr(), &attrs) };
    if ok == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(InstallError::io(path, error));
        }
    }
    open_dir_handle(path, &owner, true)
}

pub(crate) fn create_private_dir_new(path: &Path) -> Result<(File, FileIdentity), InstallError> {
    let owner = owner_sid()?;
    let descriptor = security_descriptor(&owner, true)?;
    let attrs = security_attributes(&descriptor);
    // SAFETY: exclusive CreateDirectoryW never adopts an existing directory.
    if unsafe { CreateDirectoryW(wide_path(path).as_ptr(), &attrs) } == 0 {
        return Err(InstallError::io(path, io::Error::last_os_error()));
    }
    open_dir_handle(path, &owner, true)
}

/// Stable sibling lock namespace beside `root` (e.g. `~/.svode-locks` for
/// `~/.svode`). Keeping locks outside `root` allows ordinary removal to delete
/// `root` completely while still holding both exclusive locks and without ever
/// deleting live lock files under Windows no-delete sharing.
pub(crate) fn lock_directory(root: &Path) -> Result<PathBuf, InstallError> {
    let parent = root.parent().ok_or_else(|| security_error(root))?;
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| security_error(root))?;
    Ok(parent.join(format!("{name}-locks")))
}

#[derive(Clone, Copy)]
pub(crate) enum LockMode {
    ExclusiveBlocking,
    ExclusiveTry,
    SharedBlocking,
    SharedTry,
}

fn lock_range(file: &File, path: &Path, mode: LockMode) -> Result<bool, InstallError> {
    let flags = match mode {
        LockMode::ExclusiveBlocking => LOCKFILE_EXCLUSIVE_LOCK,
        LockMode::ExclusiveTry => LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
        LockMode::SharedBlocking => 0,
        LockMode::SharedTry => LOCKFILE_FAIL_IMMEDIATELY,
    };
    // SAFETY: OVERLAPPED is a plain Win32 POD struct; zero offset locks byte 0.
    let mut overlapped: OVERLAPPED = unsafe { zeroed() };
    // SAFETY: valid file handle and initialized OVERLAPPED struct.
    let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut overlapped) };
    if ok != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if matches!(mode, LockMode::ExclusiveTry | LockMode::SharedTry)
        && error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32)
    {
        return Ok(false);
    }
    Err(InstallError::io(path, error))
}

fn unlock_range(file: &File, path: &Path) -> Result<(), InstallError> {
    // SAFETY: OVERLAPPED is a plain Win32 POD struct; zero offset matches lock_range.
    let mut overlapped: OVERLAPPED = unsafe { zeroed() };
    // SAFETY: valid file handle and initialized OVERLAPPED struct.
    checked(
        unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut overlapped) },
        path,
    )
}

/// Native Windows private file lock using `LockFileEx` on an owner-only DACL
/// file opened without `FILE_SHARE_DELETE` or reparse-point traversal.
#[derive(Debug)]
pub(crate) struct PrivateFileLock {
    file: File,
    path: PathBuf,
    owner: String,
    identity: FileIdentity,
    locked: bool,
}

impl PrivateFileLock {
    pub(crate) fn acquire(
        root: &Path,
        file_name: &str,
        mode: LockMode,
        create: bool,
    ) -> Result<Option<Self>, InstallError> {
        let dir = lock_directory(root)?;
        let owner = owner_sid()?;
        if create {
            create_private_dir(&dir)?;
        } else {
            match fs::symlink_metadata(&dir) {
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(InstallError::io(&dir, error)),
                Ok(_) => {
                    open_dir_handle(&dir, &owner, true)?;
                }
            }
        }
        let path = dir.join(file_name);
        let descriptor = security_descriptor(&owner, false)?;
        let attrs = security_attributes(&descriptor);
        // SAFETY: wide path and security attributes stay live across CreateFileW.
        // No FILE_SHARE_DELETE: competing processes cannot delete or rename the
        // lock file while any live owner holds a handle.
        let handle = unsafe {
            CreateFileW(
                wide_path(&path).as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &attrs,
                if create { OPEN_ALWAYS } else { OPEN_EXISTING },
                FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            if !create
                && matches!(
                    error.raw_os_error(),
                    Some(code)
                        if code == ERROR_FILE_NOT_FOUND as i32
                            || code == ERROR_PATH_NOT_FOUND as i32
                )
            {
                return Ok(None);
            }
            return Err(InstallError::io(&path, error));
        }
        // SAFETY: newly created owned Win32 handle.
        let file = unsafe { File::from_raw_handle(handle) };
        let identity = require_same_open(&path, &file, &owner, false, true)?;
        if !lock_range(&file, &path, mode)? {
            return Ok(None);
        }
        let mut guard = Self {
            file,
            path,
            owner,
            identity,
            locked: true,
        };
        let after = require_same_open(&guard.path, &guard.file, &guard.owner, false, true)?;
        if !guard.identity.same_incarnation(&after) {
            let _ = guard.unlock_now();
            return Err(security_error(&guard.path));
        }
        guard.identity = after;
        Ok(Some(guard))
    }

    fn unlock_now(&mut self) -> Result<(), InstallError> {
        if self.locked {
            unlock_range(&self.file, &self.path)?;
            self.locked = false;
        }
        Ok(())
    }

    pub(crate) fn verify(&self) -> Result<(), InstallError> {
        let actual = require_same_open(&self.path, &self.file, &self.owner, false, true)?;
        if !self.identity.same_incarnation(&actual) {
            return Err(security_error(&self.path));
        }
        Ok(())
    }

    /// Convert an exclusive lock to shared (blocking). Caller must serialize
    /// this with the enclosing installation transaction lock when required.
    pub(crate) fn downgrade_to_shared(&mut self) -> Result<(), InstallError> {
        self.unlock_now()?;
        lock_range(&self.file, &self.path, LockMode::SharedBlocking)?;
        self.locked = true;
        self.verify()
    }

    /// Non-blocking conversion from exclusive to shared (for ordinary removal).
    pub(crate) fn try_downgrade_to_shared(&mut self) -> Result<bool, InstallError> {
        self.unlock_now()?;
        if !lock_range(&self.file, &self.path, LockMode::SharedTry)? {
            return Ok(false);
        }
        self.locked = true;
        self.verify()?;
        Ok(true)
    }

    /// Non-blocking conversion from shared to exclusive (for ordinary removal).
    pub(crate) fn try_upgrade_to_exclusive(&mut self) -> Result<bool, InstallError> {
        self.unlock_now()?;
        if !lock_range(&self.file, &self.path, LockMode::ExclusiveTry)? {
            return Ok(false);
        }
        self.locked = true;
        self.verify()?;
        Ok(true)
    }

    /// Read-only shared try-lock: returns `Ok(None)` when the lock directory or
    /// lock file does not exist yet, `Err(INSTALL_UPDATE_IN_PROGRESS)` when a
    /// competing writer holds an exclusive lock, and `Ok(Some(lock))` otherwise.
    pub(crate) fn acquire_existing_shared_try(
        root: &Path,
        file_name: &str,
    ) -> Result<Option<Self>, InstallError> {
        let dir = lock_directory(root)?;
        let owner = owner_sid()?;
        match fs::symlink_metadata(&dir) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(InstallError::io(&dir, error)),
            Ok(_) => {
                open_dir_handle(&dir, &owner, true)?;
            }
        }
        let path = dir.join(file_name);
        // SAFETY: OPEN_EXISTING read-only shared observation with no delete sharing.
        let handle = unsafe {
            CreateFileW(
                wide_path(&path).as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(code)
                    if code == ERROR_FILE_NOT_FOUND as i32
                        || code == ERROR_PATH_NOT_FOUND as i32
            ) {
                return Ok(None);
            }
            return Err(InstallError::io(&path, error));
        }
        // SAFETY: newly opened owned Win32 handle.
        let file = unsafe { File::from_raw_handle(handle) };
        let identity = require_same_open(&path, &file, &owner, false, true)?;
        if !lock_range(&file, &path, LockMode::SharedTry)? {
            return Err(crate::host_inspection::update_in_progress());
        }
        let mut guard = Self {
            file,
            path,
            owner,
            identity,
            locked: true,
        };
        let after = require_same_open(&guard.path, &guard.file, &guard.owner, false, true)?;
        if !guard.identity.same_incarnation(&after) {
            let _ = guard.unlock_now();
            return Err(security_error(&guard.path));
        }
        guard.identity = after;
        Ok(Some(guard))
    }

    pub(crate) fn release(mut self) -> Result<(), InstallError> {
        self.unlock_now()
    }
}

impl Drop for PrivateFileLock {
    fn drop(&mut self) {
        let _ = self.unlock_now();
    }
}

/// Atomically write a private owner-only file via temp file + FlushFileBuffers
/// + MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH).
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    publish_private_file(path, bytes, false)
}

pub(crate) fn replace_launcher(path: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    publish_private_file(path, bytes, true)
}

fn publish_private_file(path: &Path, bytes: &[u8], launcher: bool) -> Result<(), InstallError> {
    let parent = path.parent().ok_or_else(|| security_error(path))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| security_error(path))?;
    let owner = owner_sid()?;
    let descriptor = security_descriptor(&owner, false)?;
    let attrs = security_attributes(&descriptor);
    let temp = parent.join(format!(".{name}.{}", crate::layout::unique()));
    // SAFETY: exclusive CREATE_NEW private file without reparse following.
    let handle = unsafe {
        CreateFileW(
            wide_path(&temp).as_ptr(),
            GENERIC_READ
                | GENERIC_WRITE
                | if launcher {
                    windows_sys::Win32::Storage::FileSystem::DELETE
                } else {
                    0
                },
            0,
            &attrs,
            CREATE_NEW,
            FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(InstallError::io(&temp, io::Error::last_os_error()));
    }
    // SAFETY: newly created owned Win32 handle.
    let mut file = unsafe { File::from_raw_handle(handle) };
    let identity = match file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| InstallError::io(&temp, error))
        .and_then(|()| verify_handle(&file, &temp, &owner, false, true))
    {
        Ok(identity) => identity,
        Err(error) => {
            drop(file);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
    };
    // NTFS can replace a mapped image without unmapping it. Keep the
    // verified source handle through publication. Never unlink the old file.
    if launcher && rename_mapped_image(&file, path) {
        return Ok(());
    }
    // Close our handle before MoveFileExW (source was opened with share=0).
    drop(file);
    // SAFETY: both paths are NUL-terminated UTF-16 paths in the same directory.
    let moved = unsafe {
        MoveFileExW(
            wide_path(&temp).as_ptr(),
            wide_path(path).as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        let error = io::Error::last_os_error();
        if let Ok(check) = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&temp)
            && verify_handle(&check, &temp, &owner, false, true)
                .is_ok_and(|actual| actual.same_incarnation(&identity))
        {
            drop(check);
            let _ = fs::remove_file(&temp);
        }
        return Err(InstallError::io(path, error));
    }
    Ok(())
}

fn rename_mapped_image(file: &File, path: &Path) -> bool {
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_RENAME_INFO, FileRenameInfoEx, SetFileInformationByHandle},
        System::WindowsProgramming::{
            FILE_RENAME_FLAG_POSIX_SEMANTICS, FILE_RENAME_FLAG_REPLACE_IF_EXISTS,
        },
    };

    let name = wide_path(path);
    let bytes = size_of_val(&name[..name.len() - 1]);
    let length = size_of::<FILE_RENAME_INFO>() + bytes;
    let Ok(buffer_size) = u32::try_from(length) else {
        return false;
    };
    let mut buffer = vec![0usize; length.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: pointer-sized alignment, zeroed RootDirectory, and enough
    // trailing storage for the UTF-16 name including its terminator.
    unsafe {
        (*info).Anonymous.Flags =
            FILE_RENAME_FLAG_POSIX_SEMANTICS | FILE_RENAME_FLAG_REPLACE_IF_EXISTS;
        (*info).FileNameLength = bytes as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName).cast(),
            name.len(),
        );
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfoEx,
            info.cast(),
            buffer_size,
        ) != 0
    }
}

/// Bounded read of a regular single-link non-reparse file, verified before and
/// after reading. Returns `Ok(None)` if the file does not exist.
pub(crate) fn read_verified_file(
    path: &Path,
    limit: usize,
    private: bool,
) -> Result<Option<(Vec<u8>, FileIdentity)>, InstallError> {
    let owner = owner_sid()?;
    let mut file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(InstallError::io(path, error)),
    };
    let before = require_same_open(path, &file, &owner, false, private)?;
    if before.size > limit as u64 {
        return Err(security_error(path));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| InstallError::io(path, error))?;
    if bytes.len() > limit {
        return Err(security_error(path));
    }
    let after = require_same_open(path, &file, &owner, false, private)?;
    if before != after {
        return Err(security_error(path));
    }
    Ok(Some((bytes, before)))
}

/// Held physical application config directory on Windows, parallel to the Unix
/// `OwnedAppConfigDirectory` owner.
pub struct OwnedAppConfigDirectory {
    path: PathBuf,
    owner: String,
    parent: File,
    parent_identity: FileIdentity,
    directory: File,
    directory_identity: FileIdentity,
    private: bool,
}

impl OwnedAppConfigDirectory {
    pub fn open(path: &Path) -> Result<Self, InstallError> {
        Self::open_or_create(path, false)
    }

    pub fn create_new(path: &Path) -> Result<Self, InstallError> {
        Self::open_or_create(path, true)
    }

    fn open_or_create(path: &Path, create: bool) -> Result<Self, InstallError> {
        let config_changed = || {
            InstallError::new(
                "INSTALL_LEGACY_CONFIG_UNVERIFIED",
                "The exact same-account application configuration or safe parent is unknown or changed",
            )
        };
        if !path.is_absolute()
            || path.file_name().and_then(|name| name.to_str()) != Some("app.svode.desktop")
            || path.components().any(|c| matches!(c, Component::ParentDir))
        {
            return Err(config_changed());
        }
        let parent_path = path.parent().ok_or_else(config_changed)?;
        let parent_canonical =
            require_ordinary_disk_path(parent_path, true).map_err(|_| config_changed())?;
        let owner = owner_sid()?;
        let (parent, parent_identity) = open_dir_handle(&parent_canonical, &owner, false)?;
        let target = parent_canonical.join("app.svode.desktop");
        let (directory, directory_identity) = if create {
            create_private_dir_new(&target)?
        } else {
            let canonical =
                require_ordinary_disk_path(&target, true).map_err(|_| config_changed())?;
            if canonical != target {
                return Err(config_changed());
            }
            open_dir_handle(&target, &owner, false)?
        };
        if directory_identity.volume != parent_identity.volume {
            return Err(config_changed());
        }
        let result = Self {
            path: target,
            owner,
            parent,
            parent_identity,
            directory,
            directory_identity,
            private: create,
        };
        result.verify()?;
        Ok(result)
    }

    pub fn verify(&self) -> Result<u32, InstallError> {
        let config_changed = || {
            InstallError::new(
                "INSTALL_LEGACY_CONFIG_UNVERIFIED",
                "The exact same-account application configuration or safe parent is unknown or changed",
            )
        };
        let parent_path = self.path.parent().ok_or_else(config_changed)?;
        let parent_actual = require_same_open(parent_path, &self.parent, &self.owner, true, false)?;
        let dir_actual =
            require_same_open(&self.path, &self.directory, &self.owner, true, self.private)?;
        if !parent_actual.same_incarnation(&self.parent_identity)
            || !dir_actual.same_incarnation(&self.directory_identity)
            || dir_actual.volume != parent_actual.volume
            || require_ordinary_disk_path(&self.path, true).map_err(|_| config_changed())?
                != self.path
        {
            return Err(config_changed());
        }
        Ok(0o700)
    }

    pub fn normalize_controlled_legacy(&self) -> Result<(), InstallError> {
        // Windows NTFS user-profile ACLs are already validated on open/verify;
        // no POSIX umask permission adjustment is needed or performed.
        self.verify()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_profile_is_exact_and_never_extends_to_a_child_or_private_object() {
        use windows_sys::Win32::Storage::FileSystem::{FILE_ADD_FILE, FILE_LIST_DIRECTORY};

        let root = effective_profile_dir().unwrap();
        let user = owner_sid().unwrap();
        let system = "S-1-5-18";
        let inherit = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
        let entries = [
            (system.to_owned(), inherit, FILE_ALL_ACCESS),
            ("S-1-5-32-544".to_owned(), inherit, FILE_ALL_ACCESS),
            (user.clone(), inherit, FILE_ALL_ACCESS),
            (
                PROFILE_TRAVERSE_SID.to_owned(),
                0,
                SYNCHRONIZE | FILE_TRAVERSE,
            ),
        ];
        let matches = |entries: &[(String, u32, u32)]| {
            system_profile_acl(&root, &user, system, true, false, true, entries)
        };
        assert!(matches(&entries));
        for path in [
            root.join(".svode"),
            root.join("AppData/Roaming"),
            root.parent().unwrap().to_owned(),
        ] {
            assert!(!system_profile_acl(
                &path, &user, system, true, false, true, &entries
            ));
        }
        assert!(!system_profile_acl(
            &root, &user, system, false, false, true, &entries
        ));
        assert!(!system_profile_acl(
            &root, &user, system, true, true, true, &entries
        ));
        assert!(!system_profile_acl(
            &root, &user, system, true, false, false, &entries
        ));
        assert!(!system_profile_acl(
            &root,
            &user,
            "S-1-5-32-544",
            true,
            false,
            true,
            &entries
        ));
        assert!(!matches(&entries[..3]));
        for extra in [FILE_ADD_FILE, FILE_LIST_DIRECTORY, READ_CONTROL] {
            let mut changed = entries.clone();
            changed[3].2 |= extra;
            assert!(!matches(&changed));
        }
        for flags in [CONTAINER_INHERIT_ACE, OBJECT_INHERIT_ACE] {
            let mut changed = entries.clone();
            changed[3].1 = flags;
            assert!(!matches(&changed));
        }
        for index in 0..entries.len() {
            let mut changed = entries.clone();
            changed[index].0.push_str("-1");
            assert!(!matches(&changed));
        }
    }

    #[test]
    fn private_file_lock_enforces_exclusive_shared_and_no_delete_share() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join(".svode");
        let mut first =
            PrivateFileLock::acquire(&root, INSTALL_LOCK_FILE, LockMode::ExclusiveTry, true)
                .unwrap()
                .expect("initial exclusive lock");

        // Second independent handle fails immediately with ERROR_LOCK_VIOLATION -> None.
        assert!(
            PrivateFileLock::acquire(&root, INSTALL_LOCK_FILE, LockMode::ExclusiveTry, false)
                .unwrap()
                .is_none()
        );
        // Existing read-only shared try-lock reports INSTALL_UPDATE_IN_PROGRESS.
        assert_eq!(
            PrivateFileLock::acquire_existing_shared_try(&root, INSTALL_LOCK_FILE)
                .unwrap_err()
                .code,
            "INSTALL_UPDATE_IN_PROGRESS"
        );
        // No FILE_SHARE_DELETE: competing removal of lock file fails while held.
        let lock_path = lock_directory(&root).unwrap().join(INSTALL_LOCK_FILE);
        assert!(fs::remove_file(&lock_path).is_err());

        // Downgrade to shared allows concurrent shared observer, blocks exclusive.
        assert!(first.try_downgrade_to_shared().unwrap());
        let shared = PrivateFileLock::acquire_existing_shared_try(&root, INSTALL_LOCK_FILE)
            .unwrap()
            .expect("concurrent shared lock");
        assert!(
            PrivateFileLock::acquire(&root, INSTALL_LOCK_FILE, LockMode::ExclusiveTry, false)
                .unwrap()
                .is_none()
        );
        assert!(!first.try_upgrade_to_exclusive().unwrap());
        shared.release().unwrap();
        assert!(first.try_upgrade_to_exclusive().unwrap());
        first.release().unwrap();
    }
}
