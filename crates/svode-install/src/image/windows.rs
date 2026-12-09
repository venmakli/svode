//! Windows descriptor observations for the shared runtime image fingerprint.

use super::{InstallError, changed, not_regular};
use std::{
    fs::{File, OpenOptions},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FileBasicInfo, FileIdInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Metadata {
    volume: u64,
    id: [u8; 16],
    attributes: u32,
    size: u64,
    created: i64,
    written: i64,
    changed: i64,
}

impl Metadata {
    pub(super) fn is_dir(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }
    pub(super) fn is_file(&self) -> bool {
        !self.is_dir()
    }
}

fn checked(result: i32, path: &Path) -> Result<(), InstallError> {
    if result == 0 {
        return Err(InstallError::io(path, std::io::Error::last_os_error()));
    }
    Ok(())
}

pub(super) fn observed_file(path: &Path, file: &File) -> Result<Metadata, InstallError> {
    let handle = file.as_raw_handle();
    let mut identity = FILE_ID_INFO::default();
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: the file handle is live; all output records are initialized
    // native types with the exact sizes supplied below.
    unsafe {
        checked(GetFileInformationByHandle(handle, &mut information), path)?;
        checked(
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&mut identity as *mut FILE_ID_INFO).cast(),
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
    if identity.FileId.Identifier == [0; 16] {
        return Err(changed(path));
    }
    if information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (information.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
            && information.nNumberOfLinks != 1)
    {
        return Err(not_regular(path));
    }
    Ok(Metadata {
        volume: identity.VolumeSerialNumber,
        id: identity.FileId.Identifier,
        attributes: information.dwFileAttributes,
        size: (u64::from(information.nFileSizeHigh) << 32) | u64::from(information.nFileSizeLow),
        created: basic.CreationTime,
        written: basic.LastWriteTime,
        changed: basic.ChangeTime,
    })
}

pub(crate) fn metadata(path: &Path) -> Result<Metadata, InstallError> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| InstallError::io(path, error))?;
    observed_file(path, &file)
}

pub(crate) fn open_file(path: &Path) -> Result<File, InstallError> {
    OpenOptions::new()
        .read(true)
        // Keep the observed file immutable while hashing it. No reparse
        // point is followed; the single-link handle is checked before read.
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| InstallError::io(path, error))
}

// The POSIX execution mode in the Unix image encoding has no Windows
// counterpart. Windows descriptor attributes are checked for identity and
// link/referral safety; do not hash volatile generated attributes.
pub(super) fn image_mode(_metadata: &Metadata) -> u32 {
    0
}
