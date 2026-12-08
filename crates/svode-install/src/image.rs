//! Content identity of a copied Desktop runtime generation, independent of
//! the mutable bundle path. Source and copy must describe the same image.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::{InstallError, LEGACY_SERVER_BINARY, PAYLOAD, RUNTIME_BINARIES, SERVER_BINARY, layout};

pub(crate) fn digest(binaries: &Path, payload: &Path) -> Result<String, InstallError> {
    let bin = directory(binaries)?;
    let mut digest = Sha256::new();
    for name in RUNTIME_BINARIES {
        hash_file(
            &mut digest,
            &binaries.join(name),
            &Path::new("bin").join(name),
        )?;
    }
    require_same(binaries, &bin, &metadata(binaries)?)?;
    hash_tree(&mut digest, payload, Path::new(PAYLOAD))?;
    Ok(format!("{:x}", digest.finalize()))
}

/// Build only inside the existing generation staging directory. Neither a
/// partial copy nor a source changed since observation can be published.
pub(crate) fn fill(
    target: &Path,
    binaries: &Path,
    payload: &Path,
    expected: &str,
    directories: layout::RuntimeDirectoryMode,
) -> Result<(), InstallError> {
    layout::fill_runtime(target, binaries, payload, false, directories)?;
    layout::check_source(&target.join("bin"), &target.join(PAYLOAD))?;
    if digest(&target.join("bin"), &target.join(PAYLOAD))? != expected
        || digest(binaries, payload)? != expected
    {
        return Err(changed(binaries));
    }
    Ok(())
}

/// Complete the durability barrier for a legacy candidate before the
/// journal can name it. Verify the builder's exact namespace and never
/// follow a symlink (only the generated server alias is expected).
pub(crate) fn sync_unpublished_candidate(dir: &Path) -> Result<(), InstallError> {
    inspect_unpublished_candidate(dir, true)
}

/// Re-observe the already durable generation with the same namespace and
/// ownership checks, without repeatedly syncing all its files.
pub(crate) fn verify_unpublished_candidate(dir: &Path) -> Result<(), InstallError> {
    inspect_unpublished_candidate(dir, false)
}

/// Re-observe only an interrupted pre-record owned stage, never an image.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn verify_incomplete_candidate(dir: &Path) -> Result<(), InstallError> {
    require_entry_subset(dir, &["bin", "plugins"])?;
    let bin = dir.join("bin");
    let plugins = dir.join("plugins");
    let mut binary_names = RUNTIME_BINARIES.to_vec();
    binary_names.push(LEGACY_SERVER_BINARY);
    for (path, names) in [(&bin, binary_names.as_slice()), (&plugins, &["svode"][..])] {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => require_entry_subset(path, names)?,
            Err(error) => return Err(InstallError::io(path, error)),
        }
    }
    inspect_candidate_tree(dir, &bin.join(LEGACY_SERVER_BINARY), false)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn require_entry_subset(dir: &Path, allowed: &[&str]) -> Result<(), InstallError> {
    directory(dir)?;
    for entry in fs::read_dir(dir).map_err(|error| InstallError::io(dir, error))? {
        let entry = entry.map_err(|error| InstallError::io(dir, error))?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| allowed.contains(&name))
        {
            return Err(changed(dir));
        }
    }
    Ok(())
}

fn inspect_unpublished_candidate(dir: &Path, sync: bool) -> Result<(), InstallError> {
    require_entries(dir, &["bin", "plugins", "runtime.json"])?;
    let mut bin_names = RUNTIME_BINARIES.to_vec();
    bin_names.push(LEGACY_SERVER_BINARY);
    require_entries(&dir.join("bin"), &bin_names)?;
    require_entries(&dir.join("plugins"), &["svode"])?;
    inspect_candidate_tree(dir, &dir.join("bin").join(LEGACY_SERVER_BINARY), sync)
}

fn require_entries(dir: &Path, expected: &[&str]) -> Result<(), InstallError> {
    directory(dir)?;
    let entries = fs::read_dir(dir)
        .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
        .map_err(|error| InstallError::io(dir, error))?;
    if entries.len() != expected.len()
        || entries.iter().any(|entry| {
            !entry
                .file_name()
                .to_str()
                .is_some_and(|name| expected.contains(&name))
        })
    {
        return Err(changed(dir));
    }
    Ok(())
}

fn inspect_candidate_tree(path: &Path, alias: &Path, sync: bool) -> Result<(), InstallError> {
    let before = metadata(path)?;
    if before.is_symlink() {
        if path != alias
            || fs::read_link(path).map_err(|error| InstallError::io(path, error))?
                != Path::new(SERVER_BINARY)
        {
            return Err(changed(path));
        }
        return require_same(path, &before, &metadata(path)?);
    }
    // SAFETY: geteuid takes no arguments and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if before.uid() != uid || before.mode() & 0o022 != 0 {
        return Err(changed(path));
    }
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(if before.is_dir() {
            flags | libc::O_DIRECTORY
        } else if before.is_file() && before.nlink() == 1 {
            flags
        } else {
            return Err(not_regular(path));
        })
        .open(path)
        .map_err(|error| InstallError::io(path, error))?;
    require_same(
        path,
        &before,
        &file
            .metadata()
            .map_err(|error| InstallError::io(path, error))?,
    )?;
    if before.is_dir() {
        for entry in fs::read_dir(path).map_err(|error| InstallError::io(path, error))? {
            let entry = entry.map_err(|error| InstallError::io(path, error))?;
            inspect_candidate_tree(&entry.path(), alias, sync)?;
        }
    }
    if sync {
        file.sync_all()
            .map_err(|error| InstallError::io(path, error))?;
    }
    require_same(
        path,
        &before,
        &file
            .metadata()
            .map_err(|error| InstallError::io(path, error))?,
    )?;
    require_same(path, &before, &metadata(path)?)
}

fn hash_tree(digest: &mut Sha256, path: &Path, name: &Path) -> Result<(), InstallError> {
    let before = directory(path)?;
    field(digest, b"directory");
    field(digest, name.as_os_str().as_encoded_bytes());
    let mut entries = fs::read_dir(path)
        .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
        .map_err(|error| InstallError::io(path, error))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let name = name.join(entry.file_name());
        let meta = metadata(&path)?;
        if meta.is_dir() {
            hash_tree(digest, &path, &name)?;
        } else {
            hash_file(digest, &path, &name)?;
        }
    }
    require_same(path, &before, &metadata(path)?)
}

fn hash_file(digest: &mut Sha256, path: &Path, name: &Path) -> Result<(), InstallError> {
    let before = metadata(path)?;
    if !before.is_file() {
        return Err(not_regular(path));
    }
    let mut file = File::open(path).map_err(|error| InstallError::io(path, error))?;
    require_same(
        path,
        &before,
        &file
            .metadata()
            .map_err(|error| InstallError::io(path, error))?,
    )?;
    let mut content = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let size = file
            .read(&mut buffer)
            .map_err(|error| InstallError::io(path, error))?;
        if size == 0 {
            break;
        }
        content.update(&buffer[..size]);
    }
    require_same(
        path,
        &before,
        &file
            .metadata()
            .map_err(|error| InstallError::io(path, error))?,
    )?;
    require_same(path, &before, &metadata(path)?)?;
    field(digest, b"file");
    field(digest, name.as_os_str().as_encoded_bytes());
    field(digest, &(before.mode() & 0o7777).to_le_bytes());
    field(digest, &content.finalize());
    Ok(())
}

fn field(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_le_bytes());
    digest.update(value);
}

fn metadata(path: &Path) -> Result<Metadata, InstallError> {
    fs::symlink_metadata(path).map_err(|error| InstallError::io(path, error))
}

fn directory(path: &Path) -> Result<Metadata, InstallError> {
    let meta = metadata(path)?;
    if !meta.is_dir() {
        return Err(not_regular(path));
    }
    Ok(meta)
}

fn require_same(path: &Path, before: &Metadata, after: &Metadata) -> Result<(), InstallError> {
    if (
        before.dev(),
        before.ino(),
        before.mode(),
        before.size(),
        before.mtime(),
        before.mtime_nsec(),
        before.ctime(),
        before.ctime_nsec(),
    ) != (
        after.dev(),
        after.ino(),
        after.mode(),
        after.size(),
        after.mtime(),
        after.mtime_nsec(),
        after.ctime(),
        after.ctime_nsec(),
    ) {
        return Err(changed(path));
    }
    Ok(())
}

fn not_regular(path: &Path) -> InstallError {
    InstallError::new(
        "INVALID_RUNTIME",
        format!(
            "The runtime image requires regular files and directories: {}",
            path.display()
        ),
    )
}

fn changed(path: &Path) -> InstallError {
    InstallError::new(
        "INSTALL_IMAGE_CHANGED",
        format!(
            "The runtime image changed during preparation or verification: {}",
            path.display()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_source_cannot_publish_the_observed_generation() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("source/bin");
        let payload = temp.path().join("source/payload");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(payload.join(".claude-plugin")).unwrap();
        for name in RUNTIME_BINARIES {
            svode_testkit::write_executable(bin.join(name), b"before").unwrap();
        }
        fs::write(payload.join(".claude-plugin/plugin.json"), "{}").unwrap();
        let observed = digest(&bin, &payload).unwrap();
        // The installer replaced a companion after the image was observed,
        // before the generation finished copying it.
        svode_testkit::write_executable(bin.join("svode-mcp"), b"after").unwrap();
        let layout = crate::Layout::at(temp.path().join(".svode"));
        let record = crate::RuntimeRecord {
            kind: crate::RuntimeKind::Desktop,
            version: "1.0.0".to_owned(),
            binaries: Some(bin.clone()),
            ssh_bridge: true,
            legacy_lineage_sha256: None,
        };
        let result = layout.create_runtime(
            &record,
            Some(&observed),
            layout::RuntimeDirectoryMode::Ordinary,
            |staging| {
                fill(
                    staging,
                    &bin,
                    &payload,
                    &observed,
                    layout::RuntimeDirectoryMode::Ordinary,
                )
            },
        );
        assert_eq!(result.unwrap_err().code, "INSTALL_IMAGE_CHANGED");
        assert!(layout.active().is_none());
        assert_eq!(
            fs::read_dir(layout.root().join("runtimes"))
                .unwrap()
                .count(),
            0
        );
        assert!(!layout.root().join("pending-install.json").exists());
    }
}
