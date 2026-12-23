//! Content identity of a copied runtime generation, independent of
//! the mutable bundle path. Source and copy must describe the same image.

use std::fs;
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::fs::Metadata;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use sha2::{Digest, Sha256};

#[cfg(any(unix, windows))]
use crate::layout;
use crate::{InstallError, PAYLOAD, RUNTIME_BINARIES};

#[cfg(windows)]
#[path = "image/windows.rs"]
mod platform;
#[cfg(windows)]
pub(crate) use platform::{Metadata, metadata, open_file};
#[cfg(windows)]
use platform::{image_mode, observed_file};

pub(crate) fn digest(binaries: &Path, payload: &Path) -> Result<String, InstallError> {
    observed_digest(binaries, payload).map(|(digest, _)| digest)
}

/// Short-lived evidence for one native check across a handshake. Record
/// the identities seen by the hash reader, including directory changes.
#[derive(Debug)]
#[cfg_attr(windows, derive(PartialEq, Eq))]
pub(crate) struct Observation(Vec<(std::path::PathBuf, Metadata)>);

impl Observation {
    pub(crate) fn recheck(&self) -> Result<(), InstallError> {
        for (path, before) in &self.0 {
            require_same(path, before, &metadata(path)?)?;
        }
        Ok(())
    }
}

pub(crate) fn observed_digest(
    binaries: &Path,
    payload: &Path,
) -> Result<(String, Observation), InstallError> {
    let mut observation = Observation(Vec::new());
    let bin = directory(binaries)?;
    let mut digest = Sha256::new();
    for name in RUNTIME_BINARIES {
        #[cfg(windows)]
        let name = format!("{name}.exe");
        #[cfg(unix)]
        let name = Path::new(name);
        #[cfg(windows)]
        let name = Path::new(&name);
        hash_file(
            &mut observation,
            &mut digest,
            &binaries.join(name),
            &Path::new("bin").join(name),
        )?;
    }
    require_same(binaries, &bin, &metadata(binaries)?)?;
    observation.0.push((binaries.into(), bin));
    hash_tree(&mut observation, &mut digest, payload, Path::new(PAYLOAD))?;
    Ok((format!("{:x}", digest.finalize()), observation))
}

/// Build only inside the existing generation staging directory. Neither a
/// partial copy nor a source changed since observation can be published.
#[cfg(any(unix, windows))]
pub(crate) fn fill(
    target: &Path,
    binaries: &Path,
    payload: &Path,
    expected: &str,
) -> Result<(), InstallError> {
    layout::fill_runtime(target, binaries, payload, false)?;
    layout::check_source(&target.join("bin"), &target.join(PAYLOAD))?;
    if digest(&target.join("bin"), &target.join(PAYLOAD))? != expected
        || digest(binaries, payload)? != expected
    {
        return Err(changed(binaries));
    }
    Ok(())
}

fn hash_tree(
    observation: &mut Observation,
    digest: &mut Sha256,
    path: &Path,
    name: &Path,
) -> Result<(), InstallError> {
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
            hash_tree(observation, digest, &path, &name)?;
        } else {
            hash_file(observation, digest, &path, &name)?;
        }
    }
    require_same(path, &before, &metadata(path)?)?;
    observation.0.push((path.into(), before));
    Ok(())
}

fn hash_file(
    observation: &mut Observation,
    digest: &mut Sha256,
    path: &Path,
    name: &Path,
) -> Result<(), InstallError> {
    let (meta, content) = hash_contents(path)?;
    field(digest, b"file");
    field(digest, name.as_os_str().as_encoded_bytes());
    field(digest, &image_mode(&meta).to_le_bytes());
    field(digest, &content);
    observation.0.push((path.into(), meta));
    Ok(())
}

// Publication writes a stable launcher with its own name and mode. Compare
// its bytes to the selected launcher using the same bounded file read.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn launcher_digest(path: &Path) -> Result<[u8; 32], InstallError> {
    let (meta, digest) = hash_contents(path)?;
    if !crate::descriptor::observable_mode(&meta) || image_mode(&meta) & 0o100 == 0 {
        return Err(changed(path));
    }
    Ok(digest)
}

fn hash_contents(path: &Path) -> Result<(Metadata, [u8; 32]), InstallError> {
    let before = metadata(path)?;
    if !before.is_file() {
        return Err(not_regular(path));
    }
    let mut file = open_file(path)?;
    require_same(path, &before, &observed_file(path, &file)?)?;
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
    require_same(path, &before, &observed_file(path, &file)?)?;
    require_same(path, &before, &metadata(path)?)?;
    Ok((before, content.finalize().into()))
}

fn field(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_le_bytes());
    digest.update(value);
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(windows)]
fn require_same(path: &Path, before: &Metadata, after: &Metadata) -> Result<(), InstallError> {
    if before != after {
        return Err(changed(path));
    }
    Ok(())
}

#[cfg(unix)]
fn open_file(path: &Path) -> Result<File, InstallError> {
    File::open(path).map_err(|error| InstallError::io(path, error))
}

#[cfg(unix)]
fn observed_file(path: &Path, file: &File) -> Result<Metadata, InstallError> {
    file.metadata()
        .map_err(|error| InstallError::io(path, error))
}

#[cfg(unix)]
fn image_mode(meta: &Metadata) -> u32 {
    meta.mode() & 0o7777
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn handshake_rechecks_every_hashed_member_without_rereading_contents() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        let payload = temp.path().join("payload");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&payload).unwrap();
        for name in RUNTIME_BINARIES {
            svode_testkit::write_executable(bin.join(name), b"before").unwrap();
        }
        let manifest = payload.join("manifest");
        fs::write(&manifest, b"before").unwrap();
        let (_, image) = observed_digest(&bin, &payload).unwrap();
        assert_eq!(image.0.len(), RUNTIME_BINARIES.len() + 3);
        image.recheck().unwrap();
        fs::rename(&manifest, temp.path().join("old")).unwrap();
        fs::write(&manifest, b"before").unwrap();
        assert!(image.recheck().is_err());
    }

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
        };
        let result = layout.create_runtime(&record, Some(&observed), |staging| {
            fill(staging, &bin, &payload, &observed)
        });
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
