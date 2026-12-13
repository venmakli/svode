//! Shared native installation identity and permission observations.
use crate::InstallError;
use std::{
    fs::{self, File, Metadata},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
};
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedIdentity {
    pub device: u64,
    pub inode: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub links: u64,
    pub size: u64,
    pub modified: (i64, i64),
    pub changed: (i64, i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PhysicalDirectory {
    pub device: u64,
    pub inode: u64,
    pub uid: u32,
    pub gid: u32,
}

impl ObservedIdentity {
    pub(crate) fn from(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode(),
            links: metadata.nlink(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

pub(crate) fn observable_mode(meta: &Metadata) -> bool {
    // SAFETY: geteuid/getegid take no arguments and cannot fail.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    if meta.uid() != uid || meta.gid() != gid {
        return false;
    }
    if meta.is_symlink() {
        return meta.nlink() == 1;
    }
    let mode = meta.mode();
    (meta.is_dir() || (meta.is_file() && meta.nlink() == 1))
        && mode & 0o7002 == 0
        && (mode & 0o020 == 0 || mode & 0o200 != 0)
}

fn metadata(path: &Path) -> Result<Metadata, InstallError> {
    fs::symlink_metadata(path).map_err(|e| InstallError::io(path, e))
}

/// Physical no-follow descriptor/readback comparison, independent of the
/// caller's ownership policy.
pub(crate) fn require_same_open(path: &Path, file: &File) -> Result<Metadata, InstallError> {
    let opened = file.metadata().map_err(|e| InstallError::io(path, e))?;
    let actual = metadata(path)?;
    if actual.is_symlink() || ObservedIdentity::from(&opened) != ObservedIdentity::from(&actual) {
        return Err(changed());
    }
    Ok(opened)
}

/// A successful POSIX ACL xattr query on a remote/emulated ACL filesystem
/// is not proof of its full permission model. Limit the observation
/// to recognized local Unix filesystems; unknown semantics fail closed.
#[cfg(target_os = "linux")]
pub(crate) fn require_plain_mode_filesystem(path: &Path, file: &File) -> Result<(), InstallError> {
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: valid verified file descriptor, kernel initializes statfs
    // only on a successful return.
    if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(ambiguous_acl(path));
    }
    let info = unsafe { info.assume_init() };
    if !matches!(
        info.f_type,
        libc::EXT4_SUPER_MAGIC
            | libc::XFS_SUPER_MAGIC
            | libc::BTRFS_SUPER_MAGIC
            | libc::TMPFS_MAGIC
    ) {
        return Err(ambiguous_acl(path));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn require_plain_mode_filesystem(path: &Path, file: &File) -> Result<(), InstallError> {
    let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: verified descriptor; successful fstatfs initialized info.
    if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(ambiguous_acl(path));
    }
    let info = unsafe { info.assume_init() };
    let name = info.f_fstypename.map(|byte| byte as u8);
    let name = &name[..name
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(name.len())];
    if info.f_flags & libc::MNT_LOCAL as u32 == 0 || !matches!(name, b"apfs" | b"hfs") {
        return Err(ambiguous_acl(path));
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn require_plain_mode_filesystem(path: &Path, _: &File) -> Result<(), InstallError> {
    Err(ambiguous_acl(path))
}

#[cfg(target_os = "linux")]
pub(crate) fn no_acl(path: &Path, file: &File) -> Result<(), InstallError> {
    for name in [c"system.posix_acl_access", c"system.posix_acl_default"] {
        // SAFETY: descriptor and C-string valid; zero-length query reads
        // attribute presence only, never changes ACLs.
        let result =
            unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if result >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ENODATA) {
            return Err(ambiguous_acl(path));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod macos_acl;

#[cfg(target_os = "macos")]
pub(crate) fn no_acl(path: &Path, file: &File) -> Result<(), InstallError> {
    // SAFETY: verified open descriptor; ACL_TYPE_EXTENDED is the native
    // read-only descriptor query for extended ACLs.
    let acl = unsafe { macos_acl::acl_get_fd_np(file.as_raw_fd(), macos_acl::ACL_TYPE_EXTENDED) };
    require_no_macos_acl(path, acl)
}

#[cfg(target_os = "macos")]
fn require_no_macos_acl(path: &Path, acl: *mut std::ffi::c_void) -> Result<(), InstallError> {
    // Native observation of valid no-ACL objects yields NULL/ENOENT.
    // An ACL object (even an empty/ambiguous one) or any other error is
    // not evidence that changing POSIX mode preserves effective rights.
    if acl.is_null() {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
    } else {
        // SAFETY: this pointer is the owned result of acl_get_*_np.
        unsafe { macos_acl::acl_free(acl) };
    }
    Err(ambiguous_acl(path))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn no_acl(path: &Path, _: &File) -> Result<(), InstallError> {
    Err(ambiguous_acl(path))
}

fn ambiguous_acl(path: &Path) -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_PERMISSIONS_UNVERIFIED",
        format!(
            "A plain permission mode cannot be established for {}",
            path.display()
        ),
    )
}

pub(crate) fn changed() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_PERMISSIONS_UNVERIFIED",
        "The installation descriptor or its path is unknown or changed",
    )
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod owned_config {
    use super::*;
    use std::{
        fs::OpenOptions,
        os::unix::fs::OpenOptionsExt,
        path::{Component, PathBuf},
    };
    /// Read-only mode observation for an existing exact installed app config.
    /// The caller must resolve the supported native target independently.
    /// Not an authorization to change permissions or admit a writer.
    pub fn observe_owned_app_config(path: &Path) -> Result<u32, InstallError> {
        let directory = OwnedAppConfigDirectory::open(path)?;
        Ok(directory.observe()?.directory.mode & 0o7777)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct OwnedAppConfigObservation {
        path: PathBuf,
        parent: ObservedIdentity,
        directory: ObservedIdentity,
    }

    /// The held physical app configuration scope, shared by read-only
    /// observation and the qualified native first-opening owner.
    pub struct OwnedAppConfigDirectory {
        path: PathBuf,
        parent: File,
        directory: File,
    }

    impl OwnedAppConfigDirectory {
        /// Check the held parent before creating a missing native configuration.
        /// Only this scope can use the standard macOS directory delete guard.
        #[cfg(target_os = "macos")]
        pub fn verify_macos_config_ancestor(
            config: &Path,
            ancestor: &Path,
            file: &File,
        ) -> Result<(), InstallError> {
            macos_acl::verify_config_ancestor(config, ancestor, file, crate::effective_home)
        }

        pub fn open(path: &Path) -> Result<Self, InstallError> {
            Self::open_or_create(path, false)
        }

        /// Positive, exclusive creation of this native configuration leaf.
        /// An existing directory (even an empty one) is never fresh.
        pub fn create_new(path: &Path) -> Result<Self, InstallError> {
            Self::open_or_create(path, true)
        }

        fn open_or_create(path: &Path, create: bool) -> Result<Self, InstallError> {
            // Only the exact installation-specific product config, selected
            // by the trusted native resolver, never a dev ID or arbitrary leaf.
            if !path.is_absolute()
                || path.file_name().and_then(|name| name.to_str()) != Some("app.svode.desktop")
                || path.components().any(|c| matches!(c, Component::ParentDir))
                || (!create
                    && fs::canonicalize(path).map_err(|e| InstallError::io(path, e))? != path)
            {
                return Err(config_changed());
            }
            let parent_path = path.parent().ok_or_else(config_changed)?;
            let parent = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(parent_path)
                .map_err(|e| InstallError::io(parent_path, e))?;
            safe_owned_parent(path, &parent)?;
            if create {
                // SAFETY: exact fixed native leaf name under the verified
                // open parent; mkdirat never adopts an existing leaf.
                if unsafe {
                    libc::mkdirat(parent.as_raw_fd(), c"app.svode.desktop".as_ptr(), 0o700)
                } != 0
                {
                    return Err(InstallError::io(path, std::io::Error::last_os_error()));
                }
            }
            let directory = crate::update::open_at(
                &parent,
                c"app.svode.desktop",
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_DIRECTORY,
                0,
            )
            .map_err(|error| InstallError::io(path, error))?;
            let result = Self {
                path: path.to_owned(),
                parent,
                directory,
            };
            let mode = result.verify()?;
            if create {
                if mode != 0o700 {
                    return Err(config_changed());
                }
                result
                    .parent
                    .sync_all()
                    .map_err(|e| InstallError::io(parent_path, e))?;
            }
            Ok(result)
        }

        pub fn verify(&self) -> Result<u32, InstallError> {
            Ok(self.observe()?.directory.mode & 0o7777)
        }

        /// Only the documented controlled transition may correct the
        /// demonstrated legacy mode; no recursive or guessed permission
        /// repair. The original physical descriptor remains held.
        pub fn normalize_controlled_legacy(&self) -> Result<(), InstallError> {
            let before = self.observe()?;
            let mode = before.directory.mode & 0o7777;
            if mode == 0o775 {
                use std::os::unix::fs::PermissionsExt;
                self.directory
                    .set_permissions(fs::Permissions::from_mode(0o755))
                    .map_err(|e| InstallError::io(&self.path, e))?;
                let after = self.observe()?;
                if after.directory.device != before.directory.device
                    || after.directory.inode != before.directory.inode
                    || after.directory.uid != before.directory.uid
                    || after.directory.gid != before.directory.gid
                    || after.directory.mode & 0o7777 != 0o755
                {
                    return Err(config_changed());
                }
            }
            Ok(())
        }

        fn observe(&self) -> Result<OwnedAppConfigObservation, InstallError> {
            if fs::canonicalize(&self.path).map_err(|e| InstallError::io(&self.path, e))?
                != self.path
            {
                return Err(config_changed());
            }
            let parent = safe_owned_parent(&self.path, &self.parent)?;
            let directory = require_open(&self.path, &self.directory)?;
            if !directory.is_dir()
                || directory.dev() != parent.device
                || !app_config_mode(directory.mode())
            {
                return Err(config_changed());
            }
            require_plain_mode_filesystem(&self.path, &self.directory)?;
            no_acl(&self.path, &self.directory)?;
            let observed = OwnedAppConfigObservation {
                path: self.path.clone(),
                parent,
                directory: ObservedIdentity::from(&directory),
            };
            // Bind the path to both held physical descriptors again, without
            // traversing any child in the application's data directory.
            if safe_owned_parent(&self.path, &self.parent)? != observed.parent
                || ObservedIdentity::from(&require_open(&self.path, &self.directory)?)
                    != observed.directory
                || fs::canonicalize(&self.path).map_err(|e| InstallError::io(&self.path, e))?
                    != self.path
            {
                return Err(config_changed());
            }
            Ok(observed)
        }
    }
    fn app_config_mode(mode: u32) -> bool {
        let mode = mode & 0o7777;
        // The actual demonstrated legacy mode is 0775. Refuse any other
        // writable/shared/special mode rather than broadening the repair.
        mode == 0o775 || mode & 0o7022 == 0
    }

    fn config_changed() -> InstallError {
        InstallError::new(
            "INSTALL_LEGACY_CONFIG_UNVERIFIED",
            "The exact same-account application configuration or safe parent is unknown or changed",
        )
    }

    fn safe_owned_parent(config: &Path, file: &File) -> Result<ObservedIdentity, InstallError> {
        let path = config.parent().ok_or_else(config_changed)?;
        let info = require_open(path, file)?;
        if !info.is_dir() || info.mode() & 0o022 != 0 {
            return Err(changed());
        }
        #[cfg(target_os = "macos")]
        OwnedAppConfigDirectory::verify_macos_config_ancestor(config, path, file)?;
        #[cfg(target_os = "linux")]
        crate::require_plain_unix_descriptor_permissions(path, file)?;
        Ok(ObservedIdentity::from(&info))
    }

    fn require_open(path: &Path, file: &File) -> Result<Metadata, InstallError> {
        let opened = require_same_open(path, file)?;
        if !observable_mode(&opened) {
            return Err(changed());
        }
        Ok(opened)
    }
}
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use owned_config::{OwnedAppConfigDirectory, observe_owned_app_config};

#[cfg(target_os = "linux")]
pub(crate) fn no_link_acl(path: &Path) -> Result<(), InstallError> {
    let path_name =
        std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| changed())?;
    for name in [c"system.posix_acl_access", c"system.posix_acl_default"] {
        // SAFETY: the fixed attribute and path strings are valid;
        // lgetxattr does not follow the final symlink.
        let result =
            unsafe { libc::lgetxattr(path_name.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        // Ordinary Linux symlinks have no effective POSIX access or
        // default ACL of their own. On the verified local filesystem
        // their ACL xattr query can therefore report EOPNOTSUPP rather
        // than ENODATA. The link is never chmod'ed or followed.
        if result >= 0
            || !matches!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ENODATA | libc::EOPNOTSUPP)
            )
        {
            return Err(ambiguous_acl(path));
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn no_link_acl(path: &Path) -> Result<(), InstallError> {
    let name =
        std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| changed())?;
    // SAFETY: valid C-string, native query does not follow the symlink.
    let acl = unsafe { macos_acl::acl_get_link_np(name.as_ptr(), macos_acl::ACL_TYPE_EXTENDED) };
    require_no_macos_acl(path, acl)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn no_link_acl(path: &Path) -> Result<(), InstallError> {
    Err(ambiguous_acl(path))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn owned_app_config_observation_is_read_only_and_exact() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let config = root.join("app.svode.desktop");
        fs::create_dir(&config).unwrap();
        fs::write(config.join("marker"), "data").unwrap();
        for mode in [0o700, 0o755, 0o775] {
            fs::set_permissions(&config, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(observe_owned_app_config(&config).unwrap(), mode);
            assert_eq!(fs::metadata(&config).unwrap().mode() & 0o7777, mode);
        }
        fs::set_permissions(&config, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(observe_owned_app_config(&config).is_err());
        assert_eq!(fs::metadata(&config).unwrap().mode() & 0o7777, 0o777);
        assert_eq!(fs::read(config.join("marker")).unwrap(), b"data");
        let moved = root.join("other");
        fs::rename(&config, &moved).unwrap();
        symlink(&moved, &config).unwrap();
        assert!(observe_owned_app_config(&config).is_err());
    }

    #[test]
    fn first_open_config_is_exclusive_and_retains_the_native_directory() {
        let root = tempfile::tempdir().unwrap();
        let config = root
            .path()
            .canonicalize()
            .unwrap()
            .join("app.svode.desktop");
        let directory = OwnedAppConfigDirectory::create_new(&config).unwrap();
        assert_eq!(directory.verify().unwrap(), 0o700);
        assert!(OwnedAppConfigDirectory::create_new(&config).is_err());
        let prior = config.with_extension("prior");
        fs::rename(&config, &prior).unwrap();
        fs::create_dir(&config).unwrap();
        assert!(directory.verify().is_err());
        assert!(OwnedAppConfigDirectory::create_new(&config).is_err());
    }

    #[test]
    fn controlled_config_normalization_preserves_existing_contents() {
        let root = tempfile::tempdir().unwrap();
        let config = root
            .path()
            .canonicalize()
            .unwrap()
            .join("app.svode.desktop");
        fs::create_dir(&config).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o775)).unwrap();
        fs::write(config.join("data"), b"original").unwrap();
        let directory = OwnedAppConfigDirectory::open(&config).unwrap();
        directory.normalize_controlled_legacy().unwrap();
        assert_eq!(directory.verify().unwrap(), 0o755);
        assert_eq!(fs::read(config.join("data")).unwrap(), b"original");
    }
}
