//! Retire the old stable installation namespace within the existing install
//! transaction. Moving a link-only generation preserves its manifest and
//! link targets, not the original bytes of the installed Desktop package.

use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::layout::{CURRENT, RUNTIMES, STANDALONE};
use crate::legacy_transition::{LegacyRetiredInventory, StableRetirement, StableRetirementEntry};
use crate::{InstallError, LAUNCHERS, Layout, RuntimeKind};

const BACKUP: &str = ".legacy-retired";
const ORIGINAL_BINARIES: &[&str] = &["svode", "svode-mcp", "svode-lfs", "svode-launcher"];

/// Inspect the exact supported link-only stable layout. This does not infer
/// the pre-replacement installed package's content from its existing links.
pub(crate) fn inspect(
    layout: &Layout,
    binaries: &Path,
    candidate: Option<&str>,
) -> Result<StableRetirement, InstallError> {
    let root = layout.root();
    absent(&root.join(BACKUP))?;
    let active = selected(layout, CURRENT)?;
    let standby = selected_if_present(layout, STANDALONE)?;
    if standby.as_ref() == Some(&active) {
        return Err(changed());
    }
    inspect_runtime(layout, &active, Some(binaries))?;
    if let Some(standby) = &standby {
        inspect_runtime(layout, standby, None)?;
    }

    let mut runtime_names = vec![active.as_str()];
    if let Some(standby) = &standby {
        runtime_names.push(standby);
    }
    if let Some(candidate) = candidate {
        runtime_names.push(candidate);
    }
    exact_children(&root.join(RUNTIMES), &runtime_names)?;

    exact_children(&root.join("bin"), &LAUNCHERS)?;
    for launcher in LAUNCHERS {
        let path = layout.launcher(launcher);
        if !owned(&metadata(&path)?) || !crate::layout::is_owned_executable(&path) {
            return Err(changed());
        }
    }

    let mut paths = Vec::new();
    // Eliminate the old launcher's fallback before retiring its active
    // target. Links and stable launcher copies are separate entrypoints.
    if let Some(standby) = &standby {
        paths.push(Path::new(RUNTIMES).join(standby));
    }
    paths.push(Path::new(RUNTIMES).join(&active));
    paths.push(PathBuf::from(CURRENT));
    if standby.is_some() {
        paths.push(PathBuf::from(STANDALONE));
    }
    paths.push(PathBuf::from("bin"));

    let entries = paths
        .into_iter()
        .map(|path| {
            let digest = fingerprint(&root.join(&path), true)?;
            Ok(StableRetirementEntry { path, digest })
        })
        .collect::<Result<Vec<_>, InstallError>>()?;
    let result = StableRetirement { entries };
    result.validate()?;
    Ok(result)
}

pub(crate) fn inventory(plan: &StableRetirement) -> Result<LegacyRetiredInventory, InstallError> {
    plan.validate()?;
    let mut topology = Sha256::new();
    let mut rollback = Sha256::new();
    for entry in &plan.entries {
        field(&mut topology, entry.path.as_os_str().as_encoded_bytes());
        field(&mut topology, entry.backup_name()?.as_bytes());
        field(&mut rollback, entry.path.as_os_str().as_encoded_bytes());
        field(&mut rollback, entry.digest.as_bytes());
    }
    Ok(LegacyRetiredInventory {
        topology_sha256: format!("{:x}", topology.finalize()),
        rollback_sha256: format!("{:x}", rollback.finalize()),
    })
}

/// Resume only the recorded exact plan. Validate every location before
/// moving anything, so an interrupted transaction cannot adopt an unknown
/// target or discard a reappeared original.
pub(crate) fn retire(
    layout: &Layout,
    root_lease: &File,
    plan: &StableRetirement,
    candidate: &str,
    verify_source: &mut impl FnMut() -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let root = layout.root();
    let path = root.join(BACKUP);
    verify_source()?;
    require_directory(root, root_lease)?;
    if !exists(&path)? {
        let name = CString::new(BACKUP).expect("constant");
        // SAFETY: the directory descriptor is the locked root and the
        // destination is one constant leaf. Never create through an
        // independently substituted path.
        if unsafe { libc::mkdirat(root_lease.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            return Err(InstallError::io(&path, std::io::Error::last_os_error()));
        }
        root_lease
            .sync_all()
            .map_err(|e| InstallError::io(root, e))?;
    }
    require_directory(root, root_lease)?;
    let backup = open_directory(&path)?;
    if metadata(&path)?.mode() & 0o077 != 0 {
        return Err(changed());
    }
    let runtimes = open_directory(&root.join(RUNTIMES))?;
    verify_locations(layout, plan, candidate, false)?;

    for entry in &plan.entries {
        verify_source()?;
        require_directory(&root.join(RUNTIMES), &runtimes)?;
        require_directory(&path, &backup)?;
        require_directory(root, root_lease)?;
        let source = root.join(&entry.path);
        let target = path.join(entry.backup_name()?);
        if exists(&source)? {
            absent(&target)?;
            if fingerprint(&source, true)? != entry.digest {
                return Err(changed());
            }
            let parent = if entry.path.starts_with(RUNTIMES) {
                &runtimes
            } else {
                root_lease
            };
            let name = entry.path.file_name().ok_or_else(changed)?;
            let old = CString::new(name.as_encoded_bytes()).map_err(|_| changed())?;
            let new = CString::new(entry.backup_name()?).map_err(|_| changed())?;
            rename_exclusive(parent, &old, &backup, &new)
                .map_err(|e| InstallError::io(&source, e))?;
            parent
                .sync_all()
                .map_err(|e| InstallError::io(&source, e))?;
            backup
                .sync_all()
                .map_err(|e| InstallError::io(&target, e))?;
        }
        absent(&source)?;
        if fingerprint(&target, true)? != entry.digest {
            return Err(changed());
        }
    }
    verify_source()?;
    verify_locations(layout, plan, candidate, true)?;
    runtimes
        .sync_all()
        .map_err(|e| InstallError::io(&root.join(RUNTIMES), e))?;
    backup.sync_all().map_err(|e| InstallError::io(&path, e))?;
    root_lease
        .sync_all()
        .map_err(|e| InstallError::io(root, e))?;
    require_directory(root, root_lease)?;
    require_directory(&path, &backup)?;
    require_directory(&root.join(RUNTIMES), &runtimes)?;
    Ok(())
}

/// Re-observe rather than relying on the durable progress enum. A topology
/// receipt, including one written in this boot, is not cessation evidence.
pub(crate) fn verify_locations(
    layout: &Layout,
    plan: &StableRetirement,
    candidate: &str,
    retired_only: bool,
) -> Result<(), InstallError> {
    plan.validate()?;
    let root = layout.root();
    let backup = root.join(BACKUP);
    let _directory = open_directory(&backup)?;
    if metadata(&backup)?.mode() & 0o077 != 0 {
        return Err(changed());
    }
    let mut runtime_names = vec![candidate.to_owned()];
    let mut backup_names = Vec::new();
    for entry in &plan.entries {
        let source = root.join(&entry.path);
        let target = backup.join(entry.backup_name()?);
        let present = exists(&source)?;
        let moved = exists(&target)?;
        if present == moved || (retired_only && present) {
            return Err(changed());
        }
        let actual = if present { &source } else { &target };
        if fingerprint(actual, false)? != entry.digest {
            return Err(changed());
        }
        if present && entry.path.starts_with(RUNTIMES) {
            runtime_names.push(
                entry
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(changed)?
                    .into(),
            );
        }
        if moved {
            backup_names.push(entry.backup_name()?);
        }
    }
    if !plan
        .entries
        .iter()
        .any(|entry| entry.path == Path::new(STANDALONE))
    {
        absent(&root.join(STANDALONE))?;
    }
    let names = backup_names.iter().map(String::as_str).collect::<Vec<_>>();
    exact_children(&backup, &names)?;
    let names = runtime_names.iter().map(String::as_str).collect::<Vec<_>>();
    exact_children(&root.join(RUNTIMES), &names)
}

fn inspect_runtime(layout: &Layout, id: &str, binaries: Option<&Path>) -> Result<(), InstallError> {
    let dir = layout.runtime_dir(id);
    exact_children(&dir, &["bin", "plugins", "runtime.json"])?;
    exact_children(&dir.join("bin"), ORIGINAL_BINARIES)?;
    exact_children(&dir.join("plugins"), &["svode"])?;
    let payload = dir.join(crate::PAYLOAD);
    open_directory(&payload)?;
    open_directory(&payload.join(".claude-plugin"))?;
    if !metadata(&dir.join("runtime.json"))?.is_file() {
        return Err(changed());
    }
    let runtime = layout.read_runtime_record(dir.clone())?;
    if runtime.image_sha256.is_some()
        || runtime.record.ssh_bridge
        || runtime.record.version != "0.0.11"
        || runtime.record.binaries.as_deref() != binaries
        || runtime.record.kind
            != if binaries.is_some() {
                RuntimeKind::Desktop
            } else {
                RuntimeKind::Standalone
            }
        || !metadata(&dir.join(crate::PAYLOAD).join(".claude-plugin/plugin.json"))?.is_file()
        || !id.starts_with(if binaries.is_some() {
            "desktop-0.0.11-"
        } else {
            "standalone-0.0.11-"
        })
    {
        return Err(changed());
    }
    for name in ORIGINAL_BINARIES {
        let path = dir.join("bin").join(name);
        if let Some(binaries) = binaries {
            // Verify the historical origin link itself, not the bytes now
            // reached through the newly installed package.
            if fs::read_link(&path).map_err(|e| InstallError::io(&path, e))? != binaries.join(name)
            {
                return Err(changed());
            }
        } else if !crate::layout::is_owned_executable(&path) {
            return Err(changed());
        }
    }
    Ok(())
}

fn selected(layout: &Layout, link: &str) -> Result<String, InstallError> {
    let path = layout.root().join(link);
    let target = fs::read_link(&path).map_err(|e| InstallError::io(&path, e))?;
    let id = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(changed)?;
    if target != Path::new(RUNTIMES).join(id) || !crate::legacy_transition::safe_runtime_id(id) {
        return Err(changed());
    }
    Ok(id.to_owned())
}

fn selected_if_present(layout: &Layout, link: &str) -> Result<Option<String>, InstallError> {
    if exists(&layout.root().join(link))? {
        selected(layout, link).map(Some)
    } else {
        Ok(None)
    }
}

fn exists(path: &Path) -> Result<bool, InstallError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(InstallError::io(path, e)),
    }
}

fn absent(path: &Path) -> Result<(), InstallError> {
    if exists(path)? {
        Err(changed())
    } else {
        Ok(())
    }
}

fn exact_children(path: &Path, expected: &[&str]) -> Result<(), InstallError> {
    let directory = open_directory(path)?;
    let mut names = fs::read_dir(path)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| InstallError::io(path, e))?;
    names.sort();
    if names.len() != expected.len()
        || expected
            .iter()
            .any(|name| !names.iter().any(|actual| actual == *name))
    {
        return Err(changed());
    }
    require_directory(path, &directory)
}

fn open_directory(path: &Path) -> Result<File, InstallError> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| InstallError::io(path, e))?;
    require_directory(path, &dir)?;
    Ok(dir)
}

fn require_directory(path: &Path, file: &File) -> Result<(), InstallError> {
    let before = metadata(path)?;
    let opened = file.metadata().map_err(|e| InstallError::io(path, e))?;
    if !before.is_dir() || !owned(&before) || identity(&before) != identity(&opened) {
        return Err(changed());
    }
    Ok(())
}

fn metadata(path: &Path) -> Result<Metadata, InstallError> {
    fs::symlink_metadata(path).map_err(|e| InstallError::io(path, e))
}

fn owned(meta: &Metadata) -> bool {
    // SAFETY: geteuid has no arguments.
    meta.uid() == unsafe { libc::geteuid() } && (meta.is_symlink() || meta.mode() & 0o022 == 0)
}

fn identity(meta: &Metadata) -> (u64, u64, u32, u32, u32) {
    (meta.dev(), meta.ino(), meta.uid(), meta.gid(), meta.mode())
}

fn unchanged(a: &Metadata, b: &Metadata) -> bool {
    identity(a) == identity(b)
        && (
            a.size(),
            a.nlink(),
            a.mtime(),
            a.mtime_nsec(),
            a.ctime(),
            a.ctime_nsec(),
        ) == (
            b.size(),
            b.nlink(),
            b.mtime(),
            b.mtime_nsec(),
            b.ctime(),
            b.ctime_nsec(),
        )
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn fingerprint(path: &Path, sync: bool) -> Result<String, InstallError> {
    let mut hash = Sha256::new();
    hash_tree(path, Path::new(""), &mut hash, sync)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn hash_tree(path: &Path, name: &Path, hash: &mut Sha256, sync: bool) -> Result<(), InstallError> {
    let before = metadata(path)?;
    if !owned(&before) {
        return Err(changed());
    }
    field(hash, name.as_os_str().as_encoded_bytes());
    field(hash, &before.dev().to_le_bytes());
    field(hash, &before.ino().to_le_bytes());
    field(hash, &before.uid().to_le_bytes());
    field(hash, &before.gid().to_le_bytes());
    field(hash, &before.mode().to_le_bytes());
    // Renaming updates the entry's ctime, not its mtime. Include mtime
    // and link count to distinguish a recreated entry even if an inode was
    // recycled after unlinking it.
    field(hash, &before.mtime().to_le_bytes());
    field(hash, &before.mtime_nsec().to_le_bytes());
    field(hash, &before.nlink().to_le_bytes());
    if before.is_symlink() {
        if before.nlink() != 1 {
            return Err(changed());
        }
        let target = fs::read_link(path).map_err(|e| InstallError::io(path, e))?;
        field(hash, target.as_os_str().as_encoded_bytes());
    } else {
        let mut file = if before.is_dir() {
            open_directory(path)?
        } else if before.is_file() && before.nlink() == 1 {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .map_err(|e| InstallError::io(path, e))?
        } else {
            return Err(changed());
        };
        if !unchanged(
            &before,
            &file.metadata().map_err(|e| InstallError::io(path, e))?,
        ) {
            return Err(changed());
        }
        if before.is_dir() {
            let mut children = fs::read_dir(path)
                .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
                .map_err(|e| InstallError::io(path, e))?;
            children.sort_by_key(|child| child.file_name());
            for child in children {
                hash_tree(&child.path(), &name.join(child.file_name()), hash, sync)?;
            }
        } else {
            let mut content = Sha256::new();
            let mut buf = [0; 64 * 1024];
            loop {
                let count = file.read(&mut buf).map_err(|e| InstallError::io(path, e))?;
                if count == 0 {
                    break;
                }
                content.update(&buf[..count]);
            }
            field(hash, &content.finalize());
        }
        if sync {
            file.sync_all().map_err(|e| InstallError::io(path, e))?;
        }
        if !unchanged(
            &before,
            &file.metadata().map_err(|e| InstallError::io(path, e))?,
        ) {
            return Err(changed());
        }
    }
    if !unchanged(&before, &metadata(path)?) {
        return Err(changed());
    }
    Ok(())
}

fn rename_exclusive(
    src: &File,
    src_name: &CString,
    dst: &File,
    dst_name: &CString,
) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    // SAFETY: both directories and C strings are valid; no existing target
    // is ever replaced by a retirement retry.
    let status = unsafe {
        libc::renameatx_np(
            src.as_raw_fd(),
            src_name.as_ptr(),
            dst.as_raw_fd(),
            dst_name.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(target_os = "linux")]
    // SAFETY: as above; unsupported filesystems return an error.
    let status = unsafe {
        libc::renameat2(
            src.as_raw_fd(),
            src_name.as_ptr(),
            dst.as_raw_fd(),
            dst_name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let status = -1;
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn changed() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_TRANSITION_CHANGED",
        "The exact legacy stable namespace or retained material changed",
    )
}
