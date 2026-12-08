use super::*;
use crate::ObservedIdentity;
use crate::update::open_at;
use std::ffi::{CStr, CString, OsStr};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;

struct StagedStableLeaf<'a> {
    directory: &'a File,
    directory_path: &'a Path,
    temporary: &'a CStr,
    destination: &'a CStr,
    file: Option<&'a File>,
    identity: ObservedIdentity,
}

impl StagedStableLeaf<'_> {
    fn path(&self, name: &CStr) -> PathBuf {
        self.directory_path.join(OsStr::from_bytes(name.to_bytes()))
    }

    fn owns_temporary(&self) -> bool {
        // Native publication cannot clean a symlink whose held
        // identity could not be established. On other Unix platforms the
        // ordinary writer retains the existing path-bound behavior.
        let held = self.file.map_or(
            !cfg!(any(target_os = "macos", target_os = "linux")),
            |file| {
                file.metadata()
                    .is_ok_and(|meta| ObservedIdentity::from(&meta) == self.identity)
            },
        );
        held && crate::descriptor::require_same_open(self.directory_path, self.directory).is_ok()
            && fs::symlink_metadata(self.path(self.temporary)).is_ok_and(|meta| {
                ObservedIdentity::from(&meta) == self.identity
                    && (!meta.is_symlink()
                        || crate::descriptor::no_link_acl(&self.path(self.temporary)).is_ok())
            })
    }
}

impl Layout {
    pub(crate) fn write_launchers_at(
        &self,
        root: &File,
        source: &Path,
        which: Launchers,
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
                    if owns_partial_file(&bin, &directory, &temporary, &file, &content) {
                        let _ = unlink_owned(&directory, &temporary);
                    }
                    return Err(InstallError::io(&temporary_path, error));
                }
            };
            rename_leaf(&StagedStableLeaf {
                directory: &directory,
                directory_path: &bin,
                temporary: &temporary,
                destination: &destination,
                file: Some(&file),
                identity: ObservedIdentity::from(&metadata),
            })?;
        }
        Ok(())
    }

    pub(crate) fn switch_at(
        &self,
        root: &File,
        link: &str,
        runtime: &Runtime,
    ) -> Result<(), InstallError> {
        let target = runtime.dir.strip_prefix(&self.root).unwrap_or(&runtime.dir);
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
            return Err(InstallError::io(&temporary_path, error));
        }
        // Keep the actual native symlink descriptor open across publication.
        // Other Unix platforms retain the existing path-bound cleanup.
        let file = open_link(root, &temporary);
        let metadata = fs::symlink_metadata(&temporary_path)
            .map_err(|error| InstallError::io(&temporary_path, error))?;
        rename_leaf(&StagedStableLeaf {
            directory: root,
            directory_path: &self.root,
            temporary: &temporary,
            destination: &destination,
            file: file.as_ref(),
            identity: ObservedIdentity::from(&metadata),
        })
    }

    pub(crate) fn restore_selector_at(
        &self,
        root: &File,
        link: &str,
        runtime: Option<&Runtime>,
    ) -> Result<(), InstallError> {
        if let Some(runtime) = runtime {
            return self.switch_at(root, link, runtime);
        }
        let path = self.root.join(link);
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
        let directory_identity =
            ObservedIdentity::from(&crate::descriptor::require_same_open(path, directory)?);
        let file_path = path.join(OsStr::from_bytes(name.to_bytes()));
        let metadata = crate::descriptor::require_same_open(&file_path, written)?;
        let identity = ObservedIdentity::from(&metadata);
        if !metadata.is_file()
            || !crate::descriptor::observable_mode(&metadata)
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
                ObservedIdentity::from(&crate::descriptor::require_same_open(&file_path, file)?)
                    == identity,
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
            || ObservedIdentity::from(&crate::descriptor::require_same_open(path, directory)?)
                != directory_identity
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

fn rename_leaf(leaf: &StagedStableLeaf<'_>) -> Result<(), InstallError> {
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
        if leaf.owns_temporary() {
            let _ = unlink_owned(leaf.directory, leaf.temporary);
        }
        return Err(InstallError::io(&destination, error));
    }
    Ok(())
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
