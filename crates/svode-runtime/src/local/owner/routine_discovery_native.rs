//! Native descriptor seam for the existing discovery namespace. The common
//! marker/anchor ordering lives in its owner, not in these file primitives.

use super::{Folder, RoutineDiscoveryError, StateDir, collect_reserved_name};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub(in crate::local::owner::routine_discovery) enum EntryAccess {
    Observe,
    Edit,
    Create,
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::fs::{Metadata, OpenOptions};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::time::SystemTime;

    pub(in crate::local::owner::routine_discovery) type Principal = u32;
    pub(in crate::local::owner::routine_discovery) type Snapshot = Metadata;

    pub(in crate::local::owner::routine_discovery) fn state_principal(dir: &StateDir) -> Principal {
        dir.uid
    }

    pub(in crate::local::owner::routine_discovery) fn snapshot(
        file: &File,
    ) -> io::Result<Snapshot> {
        file.metadata()
    }
    /// The marker itself is bound to its original private file incarnation. A
    /// copied/recreated pathname cannot retain a previously written marker.
    #[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub(in crate::local::owner::routine_discovery) struct MarkerFile {
        device: u64,
        inode: u64,
        created: SystemTime,
    }

    impl MarkerFile {
        pub(in crate::local::owner::routine_discovery) fn inspect(
            metadata: &Metadata,
            uid: &Principal,
        ) -> Result<Self, RoutineDiscoveryError> {
            if !metadata.is_file()
                || metadata.uid() != *uid
                || metadata.mode() & 0o7777 != 0o600
                || metadata.nlink() != 1
                || metadata.ino() == 0
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            let created = metadata.created()?;
            if created.duration_since(SystemTime::UNIX_EPOCH).is_err() {
                return Err(RoutineDiscoveryError::Unverified);
            }
            Ok(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
                created,
            })
        }
    }

    pub(in crate::local::owner::routine_discovery) fn same_snapshot(
        left: &Metadata,
        right: &Metadata,
    ) -> bool {
        (
            left.dev(),
            left.ino(),
            left.mode(),
            left.uid(),
            left.nlink(),
            left.size(),
        ) == (
            right.dev(),
            right.ino(),
            right.mode(),
            right.uid(),
            right.nlink(),
            right.size(),
        ) && (
            left.mtime(),
            left.mtime_nsec(),
            left.ctime(),
            left.ctime_nsec(),
        ) == (
            right.mtime(),
            right.mtime_nsec(),
            right.ctime(),
            right.ctime_nsec(),
        )
    }

    #[test]
    fn discovery_storage_preserves_unix_native_identity_bytes() {
        let file_bytes =
            br#"{"device":1,"inode":2,"created":{"secs_since_epoch":3,"nanos_since_epoch":4}}"#;
        let file: MarkerFile = serde_json::from_slice(file_bytes).unwrap();
        assert_eq!(serde_json::to_vec(&file).unwrap(), file_bytes);
        let dir_bytes =
            br#"{"folder":"p-1-2","created":{"secs_since_epoch":3,"nanos_since_epoch":4}}"#;
        let dir: DirectoryIdentity = serde_json::from_slice(dir_bytes).unwrap();
        assert_eq!(serde_json::to_vec(&dir).unwrap(), dir_bytes);
    }

    /// Stable physical directory incarnation, not mutable timestamps or a
    /// logical path. Unsupported creation evidence is an explicit refusal.
    #[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub(in crate::local::owner::routine_discovery) struct DirectoryIdentity {
        folder: String,
        created: SystemTime,
    }

    impl DirectoryIdentity {
        fn observe(
            file: &File,
            expected: Folder,
            uid: u32,
            private: bool,
            path: &Path,
        ) -> Result<Self, RoutineDiscoveryError> {
            let metadata = file.metadata()?;
            if Folder::from_metadata(&metadata) != Some(expected)
                || metadata.uid() != uid
                || metadata.ino() == 0
                || metadata.mode() & (if private { 0o7077 } else { 0o7022 }) != 0
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            svode_install::require_plain_unix_descriptor_permissions(path, file)
                .map_err(|_| RoutineDiscoveryError::Unverified)?;
            let created = metadata.created()?;
            if created.duration_since(SystemTime::UNIX_EPOCH).is_err() {
                return Err(RoutineDiscoveryError::Unverified);
            }
            Ok(Self {
                folder: expected.lock_name(),
                created,
            })
        }
    }

    pub(in crate::local::owner::routine_discovery) struct DiscoveryDirectory {
        path: PathBuf,
        held: File,
        folder: Folder,
        pub(in crate::local::owner::routine_discovery) principal: Principal,
        private: bool,
        pub(in crate::local::owner::routine_discovery) identity: DirectoryIdentity,
    }

    impl DiscoveryDirectory {
        fn open_directory(path: &Path) -> io::Result<File> {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
        }

        pub(in crate::local::owner::routine_discovery) fn open(
            path: &Path,
            folder: Folder,
            principal: Principal,
            private: bool,
        ) -> Result<Self, RoutineDiscoveryError> {
            let held = Self::open_directory(path)?;
            let identity = DirectoryIdentity::observe(&held, folder, principal, private, path)?;
            let result = Self {
                path: path.to_path_buf(),
                held,
                folder,
                principal,
                private,
                identity,
            };
            result.verify()?;
            Ok(result)
        }

        pub(in crate::local::owner::routine_discovery) fn verify(
            &self,
        ) -> Result<(), RoutineDiscoveryError> {
            let current = Self::open_directory(&self.path)?;
            if DirectoryIdentity::observe(
                &self.held,
                self.folder,
                self.principal,
                self.private,
                &self.path,
            )? != self.identity
                || DirectoryIdentity::observe(
                    &current,
                    self.folder,
                    self.principal,
                    self.private,
                    &self.path,
                )? != self.identity
            {
                return Err(RoutineDiscoveryError::Unverified);
            }
            Ok(())
        }

        pub(in crate::local::owner::routine_discovery) fn open_entry(
            &self,
            name: &CStr,
            access: EntryAccess,
        ) -> Result<File, RoutineDiscoveryError> {
            let flags = match access {
                EntryAccess::Observe => libc::O_RDONLY,
                EntryAccess::Edit => libc::O_RDWR,
                EntryAccess::Create => libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            };
            Ok(open_at(
                &self.held,
                name,
                flags | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                0o600,
            )?)
        }

        pub(in crate::local::owner::routine_discovery) fn require_private_file(
            &self,
            file: &File,
        ) -> Result<(), RoutineDiscoveryError> {
            svode_install::require_plain_unix_descriptor_permissions(&self.path, file)
                .map_err(|_| RoutineDiscoveryError::Unverified)
        }

        pub(in crate::local::owner::routine_discovery) fn require_observed_file(
            file: &File,
            principal: &Principal,
        ) -> Result<MarkerFile, RoutineDiscoveryError> {
            MarkerFile::inspect(&snapshot(file)?, principal)
        }

        pub(in crate::local::owner::routine_discovery) fn snapshot(
            &self,
        ) -> Result<Snapshot, RoutineDiscoveryError> {
            Ok(self.held.metadata()?)
        }

        pub(in crate::local::owner::routine_discovery) fn sync(
            &self,
        ) -> Result<(), RoutineDiscoveryError> {
            Ok(self.held.sync_all()?)
        }

        pub(in crate::local::owner::routine_discovery) fn names(
            &self,
        ) -> Result<BTreeSet<CString>, RoutineDiscoveryError> {
            names_in(&self.held)
        }

        pub(in crate::local::owner::routine_discovery) fn unlink_exact(
            &self,
            name: &CStr,
            _observed: &File,
            _before: &Snapshot,
        ) -> Result<(), RoutineDiscoveryError> {
            // The same verified namespace transaction serializes canonical
            // name removal; the caller still holds the checked observation.
            // SAFETY: the held descriptor and canonical name remain live.
            if unsafe { libc::unlinkat(self.held.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        }
    }
    fn open_at(
        directory: &File,
        name: &CStr,
        flags: libc::c_int,
        mode: libc::mode_t,
    ) -> io::Result<File> {
        // SAFETY: the descriptor is live, the CStr is NUL terminated, and we
        // own any descriptor returned by the native openat call.
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    struct DirectoryStream(*mut libc::DIR);
    impl Drop for DirectoryStream {
        fn drop(&mut self) {
            // SAFETY: this stream owns the descriptor passed to fdopendir.
            unsafe { libc::closedir(self.0) };
        }
    }

    #[cfg(target_os = "macos")]
    fn errno_address() -> *mut libc::c_int {
        // SAFETY: native thread-local errno.
        unsafe { libc::__error() }
    }
    #[cfg(target_os = "linux")]
    fn errno_address() -> *mut libc::c_int {
        // SAFETY: native thread-local errno.
        unsafe { libc::__errno_location() }
    }

    fn names_in(directory: &File) -> Result<BTreeSet<CString>, RoutineDiscoveryError> {
        let names = open_at(
            directory,
            c".",
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )?;
        // SAFETY: fdopendir takes descriptor ownership only on success.
        let stream = unsafe { libc::fdopendir(names.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        std::mem::forget(names);
        let stream = DirectoryStream(stream);
        let mut result = BTreeSet::new();
        loop {
            let errno = errno_address();
            // SAFETY: readdir reports errors via errno. The returned entry is
            // valid until the next call on this exclusively owned stream.
            let entry = unsafe {
                *errno = 0;
                libc::readdir(stream.0)
            };
            if entry.is_null() {
                if unsafe { *errno } != 0 {
                    return Err(io::Error::last_os_error().into());
                }
                break;
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            collect_reserved_name(name.to_bytes(), &mut result)?;
        }
        Ok(result)
    }
}

#[cfg(windows)]
#[path = "routine_discovery_windows_native.rs"]
mod platform;

pub(super) use platform::{
    DirectoryIdentity, DiscoveryDirectory, MarkerFile, Principal, Snapshot, same_snapshot,
    snapshot, state_principal,
};
