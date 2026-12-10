//! Windows I/O for the same common marker/anchor owner (prepared fixtures).
//! Never turn a textual path, an absent name or a partial scan into evidence.

use super::*;
use crate::local::{LocalError, platform::discovery};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        io::AsRawHandle,
    },
    path::{Component, Prefix},
    ptr::null_mut,
};

use windows_sys::Win32::{
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_BASIC_INFO, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_TYPE_DISK, FileBasicInfo, FileDispositionInfoEx, GetDriveTypeW,
        GetFileInformationByHandleEx, GetFileType, GetFinalPathNameByHandleW,
        GetVolumeInformationByHandleW, SetFileInformationByHandle,
    },
    System::WindowsProgramming::DRIVE_FIXED,
};

pub(in crate::local::owner::routine_discovery) type Principal = String;

pub(in crate::local::owner::routine_discovery) fn state_principal(dir: &StateDir) -> Principal {
    dir.discovery_principal().to_owned()
}

#[derive(PartialEq, Eq)]
pub(in crate::local::owner::routine_discovery) struct Snapshot {
    volume: u64,
    file_id: [u8; 16],
    created: u64,
    written: i64,
    changed: i64,
    attributes: u32,
    len: u64,
    links: u32,
}

impl Snapshot {
    fn is_dir(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    pub(in crate::local::owner::routine_discovery) fn len(&self) -> u64 {
        self.len
    }

    pub(in crate::local::owner::routine_discovery) fn nlink(&self) -> u32 {
        self.links
    }

    fn same_physical_file(&self, other: &Self) -> bool {
        self.volume == other.volume
            && self.file_id == other.file_id
            && self.created == other.created
    }
}

pub(in crate::local::owner::routine_discovery) fn snapshot(
    file: &File,
) -> Result<Snapshot, RoutineDiscoveryError> {
    let handle = file.as_raw_handle();
    // SAFETY: the descriptor is live for the duration of these queries.
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(RoutineDiscoveryError::Unverified);
    }
    let info = discovery::attributes(file)?;
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE) != 0 {
        return Err(RoutineDiscoveryError::Unverified);
    }
    let (volume, file_id) = discovery::identity(file, Path::new("discovery descriptor"))?;
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: FileBasicInfo writes the initialized output of exactly this type.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&mut basic as *mut FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    let created = (u64::from(info.ftCreationTime.dwHighDateTime) << 32)
        | u64::from(info.ftCreationTime.dwLowDateTime);
    if volume == 0
        || created == 0
        || u64::try_from(basic.CreationTime).ok() != Some(created)
        || info.dwFileAttributes != basic.FileAttributes
    {
        return Err(RoutineDiscoveryError::Unverified);
    }
    Ok(Snapshot {
        volume,
        file_id: file_id.to_le_bytes(),
        created,
        written: basic.LastWriteTime,
        changed: basic.ChangeTime,
        attributes: info.dwFileAttributes,
        len: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
        links: info.nNumberOfLinks,
    })
}

pub(in crate::local::owner::routine_discovery) fn same_snapshot(
    left: &Snapshot,
    right: &Snapshot,
) -> bool {
    left == right
}

// Distinct native Windows file incarnation, never a synthetic POSIX
// device/inode. The full FILE_ID_INFO identity and creation time are stable
// across writes; mutable change/write times are only snapshot evidence.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::local::owner::routine_discovery) struct MarkerFile {
    windows_volume: u64,
    windows_file_id: [u8; 16],
    windows_created: u64,
}

impl MarkerFile {
    pub(in crate::local::owner::routine_discovery) fn inspect(
        observed: &Snapshot,
        _principal: &Principal,
    ) -> Result<Self, RoutineDiscoveryError> {
        // The caller independently verifies the native owner-only ACL.
        if observed.is_dir() || observed.links != 1 {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(Self {
            windows_volume: observed.volume,
            windows_file_id: observed.file_id,
            windows_created: observed.created,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::local::owner::routine_discovery) struct DirectoryIdentity {
    // LocalOwner's existing p-<volume>-<full file ID> native Folder key.
    folder: String,
    windows_created: u64,
}

/// Hold every native component without following a reparse point or allowing
/// deletion. The root and private .rt additionally use a writable directory
/// handle for durable FlushFileBuffers. Never infer the original path by
/// canonicalizing a possibly substituted junction.
struct HeldAncestor {
    path: PathBuf,
    file: File,
    original: Snapshot,
}

pub(in crate::local::owner::routine_discovery) struct DiscoveryDirectory {
    path: PathBuf,
    held: File,
    ancestors: Vec<HeldAncestor>,
    folder: Folder,
    pub(in crate::local::owner::routine_discovery) principal: Principal,
    private: bool,
    pub(in crate::local::owner::routine_discovery) identity: DirectoryIdentity,
}

fn open_directory(path: &Path, writable: bool) -> Result<File, RoutineDiscoveryError> {
    let mut options = OpenOptions::new();
    if writable {
        options.read(true).write(true);
    } else {
        options.access_mode(FILE_READ_ATTRIBUTES);
    }
    Ok(options
        // Renaming/deleting an observed ancestor or directory would need
        // delete sharing; no such sharing is granted by these handles.
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?)
}

fn verify_ntfs(file: &File) -> Result<(), RoutineDiscoveryError> {
    let mut fs_name = [0u16; 64];
    // SAFETY: the live handle and initialized writable filesystem buffer
    // remain valid. Unneeded outputs are null (documented optional outputs).
    if unsafe {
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
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    if fs_name[..5] != [b'N' as u16, b'T' as u16, b'F' as u16, b'S' as u16, 0] {
        return Err(RoutineDiscoveryError::Unverified);
    }
    Ok(())
}

fn observe_dir(file: &File, path: &Path) -> Result<Snapshot, RoutineDiscoveryError> {
    let observed = snapshot(file)?;
    if !observed.is_dir() {
        return Err(LocalError::UnsafePath(path.to_path_buf()).into());
    }
    Ok(observed)
}

impl DiscoveryDirectory {
    pub(in crate::local::owner::routine_discovery) fn open(
        path: &Path,
        folder: Folder,
        principal: Principal,
        private: bool,
    ) -> Result<Self, RoutineDiscoveryError> {
        let mut components = path.components();
        let drive = match components.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
                _ => return Err(RoutineDiscoveryError::Unverified),
            },
            _ => return Err(RoutineDiscoveryError::Unverified),
        };
        if components.next() != Some(Component::RootDir) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let drive_root = format!("{}:\\", char::from(drive));
        let wide: Vec<u16> = drive_root.encode_utf16().chain([0]).collect();
        // SAFETY: valid NUL-terminated drive root.
        if unsafe { GetDriveTypeW(wide.as_ptr()) } != DRIVE_FIXED {
            return Err(RoutineDiscoveryError::Unverified);
        }
        // Native extended path prevents win32 trailing-dot/space and device
        // name substitutions. Directory components are always verified in
        // sequence, never just the final object reached by the path.
        let mut current = PathBuf::from(format!(r"\\?\{drive_root}"));
        let components = components.collect::<Vec<_>>();
        if components.is_empty() || components.len() > 128 {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let root = open_directory(&current, false)?;
        verify_ntfs(&root)?;
        let original = observe_dir(&root, &current)?;
        let volume = original.volume;
        let mut ancestors = vec![HeldAncestor {
            path: current.clone(),
            file: root,
            original,
        }];
        for (index, component) in components.iter().enumerate() {
            let Component::Normal(name) = component else {
                return Err(RoutineDiscoveryError::Unverified);
            };
            let units = name.encode_wide().collect::<Vec<_>>();
            if units.is_empty()
                || units.iter().any(|unit| *unit == 0 || *unit == b':' as u16)
                || matches!(units.last(), Some(unit) if *unit == b'.' as u16 || *unit == b' ' as u16)
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            current.push(name);
            let last = index + 1 == components.len();
            let file = open_directory(&current, last)?;
            let original = observe_dir(&file, &current)?;
            if original.volume != volume {
                return Err(RoutineDiscoveryError::Unverified);
            }
            if last {
                discovery::verify_directory(&file, &current, &principal, private)?;
                if Folder::from_handle(&file, &current)? != folder {
                    return Err(RoutineDiscoveryError::Unverified);
                }
                let identity = DirectoryIdentity {
                    folder: folder.lock_name(),
                    windows_created: original.created,
                };
                let result = Self {
                    path: current,
                    held: file,
                    ancestors,
                    folder,
                    principal,
                    private,
                    identity,
                };
                result.verify()?;
                return Ok(result);
            }
            ancestors.push(HeldAncestor {
                path: current.clone(),
                file,
                original,
            });
        }
        Err(RoutineDiscoveryError::Unverified)
    }

    pub(in crate::local::owner::routine_discovery) fn verify(
        &self,
    ) -> Result<(), RoutineDiscoveryError> {
        for ancestor in &self.ancestors {
            let current = open_directory(&ancestor.path, false)?;
            if !ancestor
                .original
                .same_physical_file(&observe_dir(&ancestor.file, &ancestor.path)?)
                || !ancestor
                    .original
                    .same_physical_file(&observe_dir(&current, &ancestor.path)?)
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
        }
        let current = open_directory(&self.path, true)?;
        for file in [&self.held, &current] {
            discovery::verify_directory(file, &self.path, &self.principal, self.private)?;
            if Folder::from_handle(file, &self.path)? != self.folder
                || observe_dir(file, &self.path)?.created != self.identity.windows_created
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
        }
        Ok(())
    }

    fn entry_path(&self, name: &CStr) -> Result<PathBuf, RoutineDiscoveryError> {
        // Only the exact canonical reserved names from the common owner can
        // reach this primitive, never a caller-supplied pathname.
        let name = name
            .to_str()
            .map_err(|_| RoutineDiscoveryError::Unverified)?;
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(self.path.join(name))
    }

    fn require_exact_name(&self, file: &File, name: &CStr) -> Result<(), RoutineDiscoveryError> {
        let mut buffer = vec![0u16; 32768];
        // SAFETY: live descriptor and writable buffer. A native normalized
        // path reports the actual filesystem name (not the caller's case).
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        if len == 0 || len >= buffer.len() {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let path = PathBuf::from(OsString::from_wide(&buffer[..len]));
        if path.file_name()
            != Some(OsStr::new(
                name.to_str()
                    .map_err(|_| RoutineDiscoveryError::Unverified)?,
            ))
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    fn open_native_entry(
        &self,
        name: &CStr,
        create: bool,
        delete: bool,
    ) -> Result<File, RoutineDiscoveryError> {
        self.verify()?;
        let path = self.entry_path(name)?;
        if !self.private {
            // The installation root has one reserved anchor, not a marker
            // inventory. Reject case aliases and other reserved lookalikes
            // before creation even on a case-sensitive NTFS directory.
            let expected = name.to_bytes();
            for entry in fs::read_dir(&self.path)? {
                let name = entry?.file_name();
                let bytes = name.as_encoded_bytes();
                let prefix = b"routine-discovery-";
                if bytes
                    .get(..prefix.len())
                    .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
                    && bytes != expected
                {
                    return Err(RoutineDiscoveryError::Unverified);
                }
            }
            self.verify()?;
        }
        // Windows verification later flushes an already matching anchor;
        // even an observation opens with write capability for that flush.
        let file = discovery::open_private_entry(&path, &self.principal, create, delete).map_err(
            |error| match error {
                LocalError::Io(error) => RoutineDiscoveryError::Io(error),
                other => other.into(),
            },
        )?;
        self.require_exact_name(&file, name)?;
        self.verify()?;
        Ok(file)
    }

    pub(in crate::local::owner::routine_discovery) fn open_entry(
        &self,
        name: &CStr,
        access: EntryAccess,
    ) -> Result<File, RoutineDiscoveryError> {
        self.open_native_entry(name, matches!(access, EntryAccess::Create), false)
    }

    pub(in crate::local::owner::routine_discovery) fn require_private_file(
        &self,
        file: &File,
    ) -> Result<(), RoutineDiscoveryError> {
        self.verify()?;
        discovery::verify_private_file(file, &self.path, &self.principal)?;
        Ok(())
    }

    pub(in crate::local::owner::routine_discovery) fn require_observed_file(
        file: &File,
        principal: &Principal,
    ) -> Result<MarkerFile, RoutineDiscoveryError> {
        discovery::verify_private_file(file, Path::new("discovery observer"), principal)?;
        MarkerFile::inspect(&snapshot(file)?, principal)
    }

    pub(in crate::local::owner::routine_discovery) fn snapshot(
        &self,
    ) -> Result<Snapshot, RoutineDiscoveryError> {
        self.verify()?;
        observe_dir(&self.held, &self.path)
    }

    pub(in crate::local::owner::routine_discovery) fn sync(
        &self,
    ) -> Result<(), RoutineDiscoveryError> {
        self.verify()?;
        self.held.sync_all()?;
        self.verify()
    }

    pub(in crate::local::owner::routine_discovery) fn names(
        &self,
    ) -> Result<BTreeSet<CString>, RoutineDiscoveryError> {
        self.verify()?;
        let mut result = BTreeSet::new();
        // No ancestor/observed directory may be replaced while its handle
        // is held. The common collection checks the directory snapshot on
        // both sides of this complete iterator + all verified file reads.
        for entry in fs::read_dir(&self.path)? {
            collect_reserved_name(entry?.file_name().as_encoded_bytes(), &mut result)?;
        }
        self.verify()?;
        Ok(result)
    }

    pub(in crate::local::owner::routine_discovery) fn unlink_exact(
        &self,
        name: &CStr,
        observed: &File,
        before: &Snapshot,
    ) -> Result<(), RoutineDiscoveryError> {
        let target = self.open_native_entry(name, false, true)?;
        self.require_private_file(observed)?;
        self.require_exact_name(observed, name)?;
        if !same_snapshot(before, &snapshot(observed)?)
            || !same_snapshot(before, &snapshot(&target)?)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        let mut disposition = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        };
        // SAFETY: exact independently verified DELETE handle and correctly
        // sized native disposition structure. No textual-path removal.
        if unsafe {
            SetFileInformationByHandle(
                target.as_raw_handle(),
                FileDispositionInfoEx,
                (&mut disposition as *mut FILE_DISPOSITION_INFO_EX).cast(),
                size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        drop(target);
        let after = snapshot(observed)?;
        if after.links != 0
            || !before.same_physical_file(&after)
            || !matches!(self.open_entry(name, EntryAccess::Observe), Err(RoutineDiscoveryError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        self.verify()
    }
}
