//! Windows atomic replacement of stable selectors (`current`, `standalone`)
//! and launchers (`bin/svode.exe`, `bin/svode-mcp.exe`) without requiring
//! symlink privileges.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::Path;

use crate::InstallError;
use crate::LAUNCHERS;
use crate::host_inspection::is_runtime_id;
use crate::layout::{Launchers, Layout, Runtime, exe_name};
use crate::windows_native::{read_verified_file, write_private_atomic};

pub(crate) const MAX_SELECTOR_BYTES: usize = 512;

/// A mapped executable can still be hashed and its parent renamed. If we
/// delete its siblings first, the incomplete image no longer matches its
/// digest and cannot be safely collected on the next pass. Test for write
/// and delete access without changing any bytes or marking it for deletion.
pub(super) fn can_retire_binary(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_WRITE_DATA,
    };

    crate::image::metadata(path).is_ok_and(|meta| meta.is_file())
        && fs::OpenOptions::new()
            .access_mode(DELETE | FILE_WRITE_DATA)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .is_ok()
}

/// Read a local Windows selector file (`current` or `standalone`) containing
/// `runtimes/<id>`. Refuses reparse points, hard links, oversized files or
/// anything outside `runtimes/<valid-runtime-id>`.
pub(crate) fn read_selector_id(root: &Path, link: &str) -> Result<Option<String>, InstallError> {
    let path = root.join(link);
    let Some((bytes, _)) = read_verified_file(&path, MAX_SELECTOR_BYTES, false)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes)
        .map(str::trim)
        .map_err(|_| InstallError::new("INVALID_RUNTIME", "Invalid runtime selector encoding"))?;
    let id = text
        .strip_prefix("runtimes/")
        .filter(|id| is_runtime_id(id))
        .ok_or_else(|| InstallError::new("INVALID_RUNTIME", "Invalid runtime selector target"))?;
    Ok(Some(id.to_owned()))
}

impl Layout {
    pub(crate) fn write_launchers_at(
        &self,
        _root: &File,
        source: &Path,
        which: Launchers,
    ) -> Result<(), InstallError> {
        let bin = self.root.join("bin");
        fs::create_dir_all(&bin).map_err(|error| InstallError::io(&bin, error))?;
        let content = fs::read(source).map_err(|error| InstallError::io(source, error))?;
        for name in LAUNCHERS {
            let path = bin.join(exe_name(name));
            let current = fs::read(&path).ok();
            let skip = match which {
                Launchers::Missing => current.is_some(),
                Launchers::Owner => current.as_deref() == Some(content.as_slice()),
            };
            if skip {
                continue;
            }
            crate::windows_native::replace_launcher(&path, &content)?;
        }
        Ok(())
    }

    pub(crate) fn switch_at(
        &self,
        _root: &File,
        link: &str,
        runtime: &Runtime,
    ) -> Result<(), InstallError> {
        let id = runtime
            .dir
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|id| is_runtime_id(id))
            .ok_or_else(|| InstallError::new("INVALID_RUNTIME", "Invalid runtime identifier"))?;
        let target = format!("runtimes/{id}");
        write_private_atomic(&self.root.join(link), target.as_bytes())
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
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Ok(meta) => {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || meta.is_dir() {
                    return Err(InstallError::new(
                        "INVALID_RUNTIME",
                        "Refused to remove non-regular installation selector",
                    ));
                }
            }
            Err(error) => return Err(InstallError::io(&path, error)),
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(InstallError::io(&path, error)),
        }
    }
}
