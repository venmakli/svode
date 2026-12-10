//! Windows filesystem primitives for the same LocalOwner algorithm as Unix.
use std::fs::{self, File, OpenOptions};
use std::mem::size_of;
use std::os::windows::{
    ffi::OsStrExt,
    fs::OpenOptionsExt,
    io::{AsRawHandle, FromRawHandle},
};
use std::path::{Path, PathBuf};
use std::ptr::{addr_of, null_mut};
use std::sync::Arc;

use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
    Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl,
        OWNER_SECURITY_INFORMATION, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, OPEN_ALWAYS,
        OPEN_EXISTING, READ_CONTROL,
    },
    System::SystemServices::ACCESS_ALLOWED_ACE_TYPE,
};

use super::{LocalAllocation, LocalError, checked, owner_sid, sid_string};

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn security_descriptor(owner: &str, directory: bool) -> Result<LocalAllocation, LocalError> {
    let flags = if directory { "OICI" } else { "" };
    let sddl: Vec<u16> = format!("O:{owner}D:P(A;{flags};GA;;;{owner})")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = null_mut();
    // SAFETY: NUL-terminated SDDL and valid descriptor output pointer. The
    // returned allocation is owned by LocalAllocation.
    checked(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    })?;
    Ok(LocalAllocation(descriptor))
}

fn security_attributes(descriptor: &LocalAllocation) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    }
}

fn metadata(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION, LocalError> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: live file handle and writable, initialized output.
    checked(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    Ok(info)
}

/// Validate the ACL on the opened object, not on a path before opening it.
/// Unexpected directories, links or shared ACLs must never count as evidence.
fn verify(file: &File, path: &Path, owner: &str, directory: bool) -> Result<(), LocalError> {
    verify_with_policy(file, path, owner, directory, true)
}

fn verify_with_policy(
    file: &File,
    path: &Path,
    owner: &str,
    directory: bool,
    private: bool,
) -> Result<(), LocalError> {
    let info = metadata(file)?;
    let unsafe_path = || LocalError::UnsafePath(path.to_owned());
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Err(unsafe_path());
    }

    let mut sid = null_mut();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: GetSecurityInfo allocates the descriptor; sid and acl point
    // into that allocation for as long as its guard lives.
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
        return Err(std::io::Error::from_raw_os_error(result as i32).into());
    }
    let _descriptor = LocalAllocation(descriptor);
    if sid_string(sid)? != owner || acl.is_null() {
        return Err(unsafe_path());
    }

    let mut control = 0;
    let mut revision = 0;
    // SAFETY: the descriptor is live and output pointers are initialized.
    checked(unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) })?;
    // SAFETY: acl is non-null and provided by GetSecurityInfo.
    let count = unsafe { (*acl).AceCount };
    if private && (control & SE_DACL_PROTECTED == 0 || count != 1) {
        return Err(unsafe_path());
    }
    if count == 0 {
        return Err(unsafe_path());
    }
    for index in 0..count {
        let mut ace = null_mut();
        // SAFETY: index is inside this allocated ACL.
        checked(unsafe { GetAce(acl, u32::from(index), &mut ace) })?;
        // SAFETY: inspect the common ACE header before interpreting the SID.
        let header = unsafe { &*ace.cast::<ACE_HEADER>() };
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || (header.AceSize as usize) < size_of::<ACCESS_ALLOWED_ACE>()
        {
            return Err(unsafe_path());
        }
        // SAFETY: a Windows ACCESS_ALLOWED_ACE includes its valid SID inline.
        let trustee = unsafe { addr_of!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart) };
        let trustee = sid_string(trustee.cast_mut().cast())?;
        if trustee != owner && (private || !matches!(trustee.as_str(), "S-1-5-18" | "S-1-5-32-544"))
        {
            return Err(unsafe_path());
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(in crate::local) struct StateDir {
    path: PathBuf,
    owner: String,
    // Deny replacement while this instance is using the directory.
    _directory: Arc<File>,
}

impl StateDir {
    pub(in crate::local) fn open(config: &Path) -> Result<Self, LocalError> {
        fs::create_dir_all(config)?;
        let path = config.canonicalize()?.join(".rt");
        let owner = owner_sid()?;
        let descriptor = security_descriptor(&owner, true)?;
        let attrs = security_attributes(&descriptor);
        // SAFETY: path and security attributes stay live across the call.
        if let Err(error) = checked(unsafe { CreateDirectoryW(wide_path(&path).as_ptr(), &attrs) })
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(error.into());
        }
        Self::from_existing_path(path, owner)
    }

    pub(in crate::local) fn existing(config: &Path) -> Result<Self, LocalError> {
        let path = config.canonicalize()?.join(".rt");
        Self::from_existing_path(path, owner_sid()?)
    }

    pub(in crate::local) fn discovery_principal(&self) -> &str {
        &self.owner
    }

    pub(in crate::local) fn directory(&self) -> &Path {
        &self.path
    }

    pub(in crate::local) fn physical_folder(&self) -> Result<Folder, LocalError> {
        // The retained handle identifies the actual private directory, not
        // whatever might later be at the canonicalized path.
        verify(&self._directory, &self.path, &self.owner, true)?;
        Folder::from_handle(&self._directory, &self.path)
    }

    pub(in crate::local) fn matches_lock(
        &self,
        name: &str,
        held: &File,
    ) -> Result<bool, LocalError> {
        let path = self.path.join(name);
        // Attribute and security-descriptor reads do not access bytes of the
        // locked range. Reopen existing only, preserving the same ACL and
        // no-follow/single-link checks used by the actual ownership locks.
        let current = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)?;
        verify(&current, &path, &self.owner, false)?;
        Ok(file_identity(held, &path)? == file_identity(&current, &path)?)
    }

    fn from_existing_path(path: PathBuf, owner: String) -> Result<Self, LocalError> {
        let directory = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        verify(&directory, &path, &owner, true)?;
        Ok(Self {
            path,
            owner,
            _directory: Arc::new(directory),
        })
    }

    pub(in crate::local) fn lock_file(&self, name: &str, create: bool) -> Result<File, LocalError> {
        let path = self.path.join(name);
        let descriptor = security_descriptor(&self.owner, false)?;
        let attrs = security_attributes(&descriptor);
        // SAFETY: input path and security descriptor stay live across the
        // call. OPEN_ALWAYS never truncates an existing evidence file.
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
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: this owns the new file handle and will close it on failure.
        let file = unsafe { File::from_raw_handle(handle) };
        verify(&file, &path, &self.owner, false)?;
        Ok(file)
    }

    pub(in crate::local) fn owner_record(
        &self,
        _file: &File,
        name: &str,
        create: bool,
    ) -> Result<File, LocalError> {
        // Windows byte-range locks are mandatory. Reading the locked file
        // through a different handle is not permitted, so publish/read the
        // private sibling record under the same ownership transaction.
        self.lock_file(&format!("{name}.owner"), create)
    }
}

/// The native volume and file identity of a live handle.
fn file_identity(file: &File, path: &Path) -> Result<(u64, u128), LocalError> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: valid live file handle and correctly sized output.
    checked(unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    })?;
    if info.FileId.Identifier == [0; 16] {
        return Err(LocalError::UnknownOwner(path.to_owned()));
    }
    Ok((
        info.VolumeSerialNumber,
        u128::from_le_bytes(info.FileId.Identifier),
    ))
}

/// The volume and persistent directory file ID, not its textual path.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(in crate::local) struct Folder {
    volume: u64,
    file_id: u128,
}

impl Folder {
    pub(in crate::local) fn read(project: &Path) -> Result<Self, LocalError> {
        // Follow aliases/junctions. A metadata-only handle is sufficient and
        // does not prevent rename/delete of the user's project.
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(project)?;
        Self::from_handle(&file, project)
    }

    pub(in crate::local) fn from_handle(file: &File, project: &Path) -> Result<Self, LocalError> {
        if metadata(file)?.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(LocalError::UnknownOwner(project.to_owned()));
        }
        let (volume, file_id) = file_identity(file, project)?;
        Ok(Self { volume, file_id })
    }

    pub(in crate::local) fn lock_name(self) -> String {
        format!("p-{:x}-{:x}", self.volume, self.file_id)
    }
}

pub(in crate::local) mod discovery {
    use super::*;
    use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, DELETE};

    pub(in crate::local) fn attributes(
        file: &File,
    ) -> Result<BY_HANDLE_FILE_INFORMATION, LocalError> {
        metadata(file)
    }

    pub(in crate::local) fn identity(file: &File, path: &Path) -> Result<(u64, u128), LocalError> {
        file_identity(file, path)
    }

    pub(in crate::local) fn verify_directory(
        file: &File,
        path: &Path,
        owner: &str,
        private: bool,
    ) -> Result<(), LocalError> {
        verify_with_policy(file, path, owner, true, private)
    }

    pub(in crate::local) fn verify_private_file(
        file: &File,
        path: &Path,
        owner: &str,
    ) -> Result<(), LocalError> {
        verify(file, path, owner, false)
    }

    pub(in crate::local) fn verify_profile_file(
        file: &File,
        path: &Path,
        owner: &str,
    ) -> Result<(), LocalError> {
        verify_with_policy(file, path, owner, false, false)
    }

    pub(in crate::local) fn current_owner_sid() -> Result<String, LocalError> {
        owner_sid().map_err(LocalError::from)
    }

    pub(in crate::local) fn open_private_entry(
        path: &Path,
        owner: &str,
        create: bool,
        delete: bool,
    ) -> Result<File, LocalError> {
        let descriptor = security_descriptor(owner, false)?;
        let attrs = security_attributes(&descriptor);
        // SAFETY: same explicit owner-only security descriptor as LocalOwner.
        // Existing entries are never truncated/adopted; all observation
        // handles allow exact later disposition via a separate DELETE handle.
        let handle = unsafe {
            CreateFileW(
                wide_path(path).as_ptr(),
                GENERIC_READ | GENERIC_WRITE | if delete { DELETE } else { 0 },
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &attrs,
                if create { CREATE_NEW } else { OPEN_EXISTING },
                FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: this owns the successfully opened native handle.
        let file = unsafe { File::from_raw_handle(handle) };
        verify(&file, path, owner, false)?;
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_windows_state_refuses_inherited_acl_and_hard_linked_evidence() {
        let root = tempfile::tempdir().unwrap();
        let insecure = root.path().join("insecure");
        fs::create_dir_all(insecure.join(".rt")).unwrap();
        assert!(StateDir::open(&insecure).is_err());

        let state = StateDir::open(&root.path().join("private")).unwrap();
        fs::write(state.path.join("inherited"), b"not owner evidence").unwrap();
        assert!(state.lock_file("inherited", false).is_err());

        drop(state.lock_file("original", true).unwrap());
        fs::hard_link(state.path.join("original"), state.path.join("alias")).unwrap();
        assert!(matches!(
            state.lock_file("original", false),
            Err(LocalError::UnsafePath(_))
        ));
        assert!(matches!(
            state.lock_file("alias", false),
            Err(LocalError::UnsafePath(_))
        ));
    }
}
