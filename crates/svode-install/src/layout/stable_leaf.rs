//! One stable leaf writer for the ordinary publisher, rollback and the
//! descriptor-bound prepared historical owner. The latter supplies its
//! exact observation at each effect; ordinary publication policy is unchanged.

use super::*;
use crate::ObservedIdentity;
use crate::update::open_at;
use std::ffi::{CStr, CString, OsStr};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;

#[derive(Clone, Copy)]
pub(crate) enum StableLeafContents<'a> {
    Launcher(&'a [u8]),
    Selector(&'a Path),
}

/// Actual evidence from the writer, not a caller-named temporary path.
#[allow(
    dead_code,
    reason = "native prepared publication observes the staged descriptor"
)]
pub(crate) struct StagedStableLeaf<'a> {
    directory: &'a File,
    directory_path: &'a Path,
    temporary: &'a CStr,
    destination: &'a CStr,
    file: Option<&'a File>,
    contents: StableLeafContents<'a>,
    identity: ObservedIdentity,
}

impl StagedStableLeaf<'_> {
    pub(crate) fn temporary(&self) -> &CStr {
        self.temporary
    }
    pub(crate) fn destination(&self) -> &CStr {
        self.destination
    }
    pub(crate) fn contents(&self) -> StableLeafContents<'_> {
        self.contents
    }
    pub(crate) fn directory_path(&self) -> &Path {
        self.directory_path
    }
    pub(crate) fn directory(&self) -> &File {
        self.directory
    }
    pub(crate) fn identity(&self) -> &ObservedIdentity {
        &self.identity
    }

    fn path(&self, name: &CStr) -> PathBuf {
        self.directory_path.join(OsStr::from_bytes(name.to_bytes()))
    }

    fn owns_temporary(&self) -> bool {
        // Native prepared publication cannot clean a symlink whose held
        // identity could not be established. On other Unix platforms the
        // ordinary writer retains the existing path-bound behavior.
        let held = self.file.map_or(
            !cfg!(any(target_os = "macos", target_os = "linux")),
            |file| {
                file.metadata()
                    .is_ok_and(|meta| ObservedIdentity::from(&meta) == self.identity)
            },
        );
        held && crate::legacy_permissions::require_same_open(self.directory_path, self.directory)
            .is_ok()
            && fs::symlink_metadata(self.path(self.temporary))
                .is_ok_and(|meta| ObservedIdentity::from(&meta) == self.identity)
    }
}

/// Renaming a private native leaf may change ctime, but not the actual
/// file/link identity, mtime, mode, owner, link count or size.
pub(crate) fn same_renamed_leaf(before: &ObservedIdentity, after: &ObservedIdentity) -> bool {
    before.device == after.device
        && before.inode == after.inode
        && before.uid == after.uid
        && before.gid == after.gid
        && before.mode == after.mode
        && before.links == after.links
        && before.size == after.size
        && before.modified == after.modified
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl StagedStableLeaf<'_> {
    pub(crate) fn sync_staged(&self) -> Result<(), InstallError> {
        if matches!(self.contents, StableLeafContents::Launcher(_)) {
            self.file
                .ok_or_else(unverified)?
                .sync_all()
                .map_err(|error| InstallError::io(&self.path(self.temporary), error))?;
        }
        Ok(())
    }

    pub(crate) fn sync_directory(&self) -> Result<(), InstallError> {
        self.directory
            .sync_all()
            .map_err(|error| InstallError::io(self.directory_path, error))
    }

    pub(crate) fn observe_temporary(&self) -> Result<ObservedIdentity, InstallError> {
        self.observe(self.temporary, false)
    }

    pub(crate) fn observe_installed(&self) -> Result<ObservedIdentity, InstallError> {
        self.observe(self.destination, true)
    }

    fn observe(&self, name: &CStr, renamed: bool) -> Result<ObservedIdentity, InstallError> {
        use std::os::unix::fs::MetadataExt;
        let directory =
            crate::legacy_permissions::require_same_open(self.directory_path, self.directory)?;
        crate::require_plain_unix_descriptor_permissions(self.directory_path, self.directory)?;
        let path = self.path(name);
        let file = self.file.ok_or_else(unverified)?;
        let metadata = fs::symlink_metadata(&path).map_err(|_| unverified())?;
        let identity = ObservedIdentity::from(&metadata);
        if !crate::legacy_permissions::observable_mode(&metadata)
            || metadata.dev() != directory.dev()
            || ObservedIdentity::from(&file.metadata().map_err(|_| unverified())?) != identity
            || !(if renamed {
                same_renamed_leaf(&self.identity, &identity)
            } else {
                self.identity == identity
            })
        {
            return Err(unverified());
        }
        match self.contents {
            StableLeafContents::Launcher(expected) => {
                if !metadata.is_file()
                    || metadata.mode() & 0o7777 != 0o755
                    || identity.size != expected.len() as u64
                {
                    return Err(unverified());
                }
                let mut reader = open_at(
                    self.directory,
                    name,
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                    0,
                )
                .map_err(|_| unverified())?;
                crate::require_plain_unix_descriptor_permissions(&path, &reader)?;
                if ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
                    &path, &reader,
                )?) != identity
                {
                    return Err(unverified());
                }
                let mut bytes = Vec::new();
                (&mut reader)
                    .take(expected.len() as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| unverified())?;
                if bytes != expected
                    || ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
                        &path, &reader,
                    )?) != identity
                {
                    return Err(unverified());
                }
            }
            StableLeafContents::Selector(expected) => {
                if !metadata.is_symlink() {
                    return Err(unverified());
                }
                crate::legacy_permissions::no_link_acl(&path)?;
                let expected = expected.as_os_str().as_bytes();
                let mut bytes = vec![0u8; expected.len() + 1];
                // SAFETY: valid held directory, NUL-terminated leaf, bounded
                // output buffer. Never follows the symlink.
                let count = unsafe {
                    libc::readlinkat(
                        self.directory.as_raw_fd(),
                        name.as_ptr(),
                        bytes.as_mut_ptr().cast(),
                        bytes.len(),
                    )
                };
                if count < 0
                    || count as usize != expected.len()
                    || &bytes[..expected.len()] != expected
                {
                    return Err(unverified());
                }
            }
        }
        if ObservedIdentity::from(&file.metadata().map_err(|_| unverified())?) != identity
            || ObservedIdentity::from(&fs::symlink_metadata(&path).map_err(|_| unverified())?)
                != identity
            || ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
                self.directory_path,
                self.directory,
            )?) != ObservedIdentity::from(&directory)
        {
            return Err(unverified());
        }
        Ok(identity)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn unverified() -> InstallError {
    crate::host_inspection::legacy_completion_unverified()
}

/// Hooks are invoked by the one actual writer immediately before staging,
/// before the rename with the real private leaf, and after that rename.
/// They are not a second publisher and cannot choose a leaf or target.
/// Evidence from an actual failed native write before any destination
/// rename. A failed observer or a post-rename error never emits this.
#[derive(Clone, Copy)]
pub(crate) enum StableWriteFailure {
    NoPrivateLeaf,
    RemovedOwnPrivateLeaf,
}

pub(crate) trait StableLeafObserver {
    fn selector_already_correct(
        &mut self,
        _root: &File,
        _link: &str,
        _runtime: Option<&Runtime>,
    ) -> Result<bool, InstallError> {
        Ok(false)
    }

    /// The actual adjustment owner may have durably bound this exact
    /// private leaf to its existing journal before the rename. It must
    /// retain that leaf on a subsequent refusal for exact recovery.
    fn retain_private_leaf_on_error(&self) -> bool {
        false
    }

    fn write_failed(
        &mut self,
        _directory: &File,
        _destination: &Path,
        _evidence: StableWriteFailure,
    ) {
    }

    fn before_stage(&mut self, _directory: &File, _destination: &Path) -> Result<(), InstallError> {
        Ok(())
    }
    fn before_rename(&mut self, _leaf: &StagedStableLeaf<'_>) -> Result<(), InstallError> {
        Ok(())
    }
    fn after_rename(&mut self, _leaf: &StagedStableLeaf<'_>) -> Result<(), InstallError> {
        Ok(())
    }
}

pub(crate) struct OrdinaryStableObserver;
impl StableLeafObserver for OrdinaryStableObserver {}

impl Layout {
    pub(crate) fn install_launchers_observed(
        &self,
        root: &File,
        source: &Path,
        which: Launchers,
        observer: &mut impl StableLeafObserver,
    ) -> Result<(), InstallError> {
        let bin = self.root.join("bin");
        let directory = open_at(root, c"bin", libc::O_RDONLY | libc::O_DIRECTORY, 0)
            .map_err(|error| InstallError::io(&bin, error))?;
        let content = fs::read(source).map_err(|error| InstallError::io(source, error))?;
        for name in LAUNCHERS {
            let path = bin.join(name);
            let current = fs::read(&path).ok();
            let skip = match which {
                Launchers::Missing => current.is_some(),
                Launchers::Owner => current.as_deref() == Some(content.as_slice()),
            };
            if skip {
                continue;
            }
            observer.before_stage(&directory, &path)?;
            let destination = CString::new(name).expect("constant");
            let temporary = private_leaf(name)?;
            let temporary_path = bin.join(OsStr::from_bytes(temporary.to_bytes()));
            let mut file = match open_at(
                &directory,
                &temporary,
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
                0o600,
            ) {
                Ok(file) => file,
                Err(error) => {
                    observer.write_failed(&directory, &path, StableWriteFailure::NoPrivateLeaf);
                    return Err(InstallError::io(&temporary_path, error));
                }
            };
            let written = file
                .write_all(&content)
                .and_then(|()| file.set_permissions(fs::Permissions::from_mode(0o755)))
                .and_then(|()| file.metadata());
            let metadata = match written {
                Ok(metadata) => metadata,
                Err(error) => {
                    if owns_partial_file(&bin, &directory, &temporary, &file, &content)
                        && unlink_owned(&directory, &temporary)
                    {
                        observer.write_failed(
                            &directory,
                            &path,
                            StableWriteFailure::RemovedOwnPrivateLeaf,
                        );
                    }
                    return Err(InstallError::io(&temporary_path, error));
                }
            };
            rename_leaf(
                &StagedStableLeaf {
                    directory: &directory,
                    directory_path: &bin,
                    temporary: &temporary,
                    destination: &destination,
                    file: Some(&file),
                    contents: StableLeafContents::Launcher(&content),
                    identity: ObservedIdentity::from(&metadata),
                },
                observer,
                true,
            )?;
        }
        Ok(())
    }

    pub(crate) fn switch_observed(
        &self,
        root: &File,
        link: &str,
        runtime: &Runtime,
        observer: &mut impl StableLeafObserver,
    ) -> Result<(), InstallError> {
        if observer.selector_already_correct(root, link, Some(runtime))? {
            return Ok(());
        }
        let target = runtime.dir.strip_prefix(&self.root).unwrap_or(&runtime.dir);
        let path = self.root.join(link);
        observer.before_stage(root, &path)?;
        let destination = CString::new(link).expect("constant");
        let temporary = private_leaf(link)?;
        let target_name = CString::new(target.as_os_str().as_bytes())
            .map_err(|_| InstallError::new("INVALID_RUNTIME", "Invalid runtime link target"))?;
        let temporary_path = self.root.join(OsStr::from_bytes(temporary.to_bytes()));
        // SAFETY: held directory and NUL-terminated link names. symlinkat
        // never traverses the target or replaces an existing leaf.
        if unsafe { libc::symlinkat(target_name.as_ptr(), root.as_raw_fd(), temporary.as_ptr()) }
            != 0
        {
            let error = std::io::Error::last_os_error();
            observer.write_failed(root, &path, StableWriteFailure::NoPrivateLeaf);
            return Err(InstallError::io(&temporary_path, error));
        }
        // Keep the actual native symlink descriptor open across publication.
        // The ordinary writer retains prior behavior on other filesystems;
        // prepared native observation requires this descriptor.
        let file = open_link(root, &temporary);
        let metadata = fs::symlink_metadata(&temporary_path)
            .map_err(|error| InstallError::io(&temporary_path, error))?;
        rename_leaf(
            &StagedStableLeaf {
                directory: root,
                directory_path: &self.root,
                temporary: &temporary,
                destination: &destination,
                file: file.as_ref(),
                contents: StableLeafContents::Selector(target),
                identity: ObservedIdentity::from(&metadata),
            },
            observer,
            true,
        )
    }

    /// Recovery may resume only the exact persisted, verified private
    /// Standalone selector. Reopen its actual native symlink descriptor
    /// and use the one existing rename owner; never create another leaf.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn resume_standby_switch_observed(
        &self,
        root: &File,
        runtime: &Runtime,
        temporary: &str,
        expected: &ObservedIdentity,
        observer: &mut impl StableLeafObserver,
    ) -> Result<(), InstallError> {
        let suffix = temporary
            .strip_prefix(".standalone.")
            .ok_or_else(unverified)?;
        if suffix.is_empty()
            || suffix.len() > 64
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(unverified());
        }
        let temporary = CString::new(temporary).map_err(|_| unverified())?;
        let destination = c"standalone";
        let target = runtime
            .dir
            .strip_prefix(&self.root)
            .map_err(|_| unverified())?;
        let file = open_link(root, &temporary).ok_or_else(unverified)?;
        let leaf = StagedStableLeaf {
            directory: root,
            directory_path: &self.root,
            temporary: &temporary,
            destination,
            file: Some(&file),
            contents: StableLeafContents::Selector(target),
            identity: expected.clone(),
        };
        leaf.observe_temporary()?;
        // A recovery refusal must not remove an already durable stage
        // whose wider transaction cut may have changed.
        rename_leaf(&leaf, observer, false)
    }

    pub(crate) fn restore_selector_observed(
        &self,
        root: &File,
        link: &str,
        runtime: Option<&Runtime>,
        observer: &mut impl StableLeafObserver,
    ) -> Result<(), InstallError> {
        if let Some(runtime) = runtime {
            return self.switch_observed(root, link, runtime, observer);
        }
        // Prepared history proves exact prior absence, rather than
        // deleting an unexpected selector. Ordinary removal stays as before.
        if observer.selector_already_correct(root, link, None)? {
            return Ok(());
        }
        let path = self.root.join(link);
        observer.before_stage(root, &path)?;
        let name = CString::new(link).expect("constant");
        // SAFETY: held root descriptor and the existing constant selector.
        if unsafe { libc::unlinkat(root.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(InstallError::io(&path, error));
            }
        }
        Ok(())
    }
}

// A failed write may leave its own incomplete prefix, but never clean an
// arbitrary/torn same-inode leaf based only on its temporary name.
fn owns_partial_file(
    path: &Path,
    directory: &File,
    name: &CStr,
    written: &File,
    expected: &[u8],
) -> bool {
    let observe = || -> Result<(), InstallError> {
        let directory_identity = ObservedIdentity::from(
            &crate::legacy_permissions::require_same_open(path, directory)?,
        );
        let file_path = path.join(OsStr::from_bytes(name.to_bytes()));
        let metadata = crate::legacy_permissions::require_same_open(&file_path, written)?;
        let identity = ObservedIdentity::from(&metadata);
        if !metadata.is_file()
            || !crate::legacy_permissions::observable_mode(&metadata)
            || !matches!(identity.mode & 0o7777, 0o600 | 0o755)
            || identity.links != 1
            || identity.device != directory_identity.device
            || identity.size > expected.len() as u64
        {
            return Err(InstallError::new(
                "INSTALL_UPDATE_CHANGED",
                "Unknown partial stable leaf",
            ));
        }
        let mut reader = open_at(
            directory,
            name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
        .map_err(|error| InstallError::io(&file_path, error))?;
        let same = |file: &File| -> Result<bool, InstallError> {
            Ok(
                ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
                    &file_path, file,
                )?) == identity,
            )
        };
        if !same(&reader)? {
            return Err(InstallError::new(
                "INSTALL_UPDATE_CHANGED",
                "Unknown partial stable leaf",
            ));
        }
        let mut bytes = Vec::new();
        (&mut reader)
            .take(identity.size + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| InstallError::io(&file_path, error))?;
        if bytes.len() as u64 != identity.size
            || !expected.starts_with(&bytes)
            || !same(&reader)?
            || !same(written)?
            || ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
                path, directory,
            )?) != directory_identity
        {
            return Err(InstallError::new(
                "INSTALL_UPDATE_CHANGED",
                "Unknown partial stable leaf",
            ));
        }
        Ok(())
    };
    observe().is_ok()
}

fn private_leaf(name: &str) -> Result<CString, InstallError> {
    CString::new(format!(".{name}.{}", unique()))
        .map_err(|_| InstallError::new("INVALID_RUNTIME", "Invalid temporary stable leaf"))
}

fn open_link(directory: &File, name: &CStr) -> Option<File> {
    #[cfg(target_os = "macos")]
    return open_at(directory, name, libc::O_RDONLY | libc::O_SYMLINK, 0).ok();
    #[cfg(target_os = "linux")]
    return open_at(directory, name, libc::O_PATH | libc::O_NOFOLLOW, 0).ok();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (directory, name);
        None
    }
}

fn rename_leaf(
    leaf: &StagedStableLeaf<'_>,
    observer: &mut impl StableLeafObserver,
    cleanup_new_leaf: bool,
) -> Result<(), InstallError> {
    if let Err(error) = observer.before_rename(leaf) {
        if cleanup_new_leaf && !observer.retain_private_leaf_on_error() && leaf.owns_temporary() {
            let _ = unlink_owned(leaf.directory, leaf.temporary);
        }
        return Err(error);
    }
    // SAFETY: same held directory and NUL-terminated private/target leaves.
    if unsafe {
        libc::renameat(
            leaf.directory.as_raw_fd(),
            leaf.temporary.as_ptr(),
            leaf.directory.as_raw_fd(),
            leaf.destination.as_ptr(),
        )
    } != 0
    {
        let error = std::io::Error::last_os_error();
        let destination = leaf.path(leaf.destination);
        // A native rename error leaves no destination effect; only an
        // exact still-owned temporary may be cleaned and reported as such.
        if cleanup_new_leaf
            && !observer.retain_private_leaf_on_error()
            && leaf.owns_temporary()
            && unlink_owned(leaf.directory, leaf.temporary)
        {
            observer.write_failed(
                leaf.directory,
                &destination,
                StableWriteFailure::RemovedOwnPrivateLeaf,
            );
        }
        return Err(InstallError::io(&destination, error));
    }
    // Unknown post-rename results are never known failures, even if the
    // next read happens to recognize a partial/complete publication.
    observer.after_rename(leaf)
}

fn unlink_owned(directory: &File, name: &CStr) -> bool {
    // SAFETY: caller has checked the exact own leaf in the same directory.
    (unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) }) == 0
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn stable_partial_leaf_requires_exact_owned_writer_prefix() {
        let fixture = tempfile::tempdir().unwrap();
        let directory = File::open(fixture.path()).unwrap();
        let path = fixture.path().join(".launcher-private");
        let mut writer = open_at(
            &directory,
            c".launcher-private",
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o600,
        )
        .unwrap();
        writer
            .set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        writer.write_all(b"launcher").unwrap();
        let exact = |writer: &File| {
            owns_partial_file(
                fixture.path(),
                &directory,
                c".launcher-private",
                writer,
                b"launcher bytes",
            )
        };
        assert!(exact(&writer));
        fs::write(&path, b"unknown torn").unwrap();
        assert!(!exact(&writer));
        fs::write(&path, b"launcher").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(!exact(&writer));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"launcher").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!exact(&writer)); // neither substituted inode nor unknown metadata is owned cleanup
    }
}
