//! The stable location on disk: paths, runtime directories and the atomic
//! switches of its links and launchers.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::InstallError;
use crate::{LAUNCHERS, LEGACY_SERVER_BINARY, PAYLOAD, RuntimeKind, RuntimeRecord, SERVER_BINARY};

pub(crate) const CURRENT: &str = "current";
pub(crate) const STANDALONE: &str = "standalone";
pub(crate) const RUNTIMES: &str = "runtimes";
pub(crate) const RECORD: &str = "runtime.json";
const STAGING: &str = ".staging-";

/// One runtime directory under `runtimes/`.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub dir: PathBuf,
    pub record: RuntimeRecord,
    pub(crate) image_sha256: Option<String>,
}

/// The public inspection record remains unchanged. Older readers ignore the
/// extra content identity; legacy link-only and standalone records lack it.
#[derive(Serialize, Deserialize)]
struct StoredRuntime {
    #[serde(flatten)]
    record: RuntimeRecord,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "imageSha256"
    )]
    image_sha256: Option<String>,
}

impl Runtime {
    pub fn binary(&self, name: &str) -> PathBuf {
        self.dir.join("bin").join(name)
    }

    /// Whether `name` of this runtime can be started. A linked Desktop
    /// generation loses its executables if its app is removed or moved.
    pub fn runs(&self, name: &str) -> bool {
        is_executable(&self.binary(name))
    }

    /// Select the installed server, including a legacy-only bundle.
    pub fn server_binary(&self) -> PathBuf {
        select_server(&self.dir.join("bin"))
    }

    pub fn runs_server(&self) -> bool {
        is_executable(&self.server_binary())
    }

    pub(crate) fn has_canonical_server(&self) -> bool {
        self.runs(SERVER_BINARY)
            && fs::read_link(self.binary(LEGACY_SERVER_BINARY))
                .is_ok_and(|target| target == Path::new(SERVER_BINARY))
    }

    pub(crate) fn verify_image(&self) -> Result<(), InstallError> {
        if let Some(expected) = &self.image_sha256
            && (!self.has_canonical_server()
                || crate::image::digest(&self.dir.join("bin"), &self.dir.join(PAYLOAD))?
                    != *expected)
        {
            return Err(InstallError::new(
                "INSTALL_IMAGE_CHANGED",
                format!(
                    "The prepared runtime image is incomplete or changed: {}",
                    self.dir.display()
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn has_payload(&self) -> bool {
        self.dir
            .join(PAYLOAD)
            .join(".claude-plugin/plugin.json")
            .is_file()
    }
}

/// Only legacy candidate staging needs the private journal's directory
/// policy. The ordinary installer's creation behavior is unchanged.
#[derive(Clone, Copy)]
pub(crate) enum RuntimeDirectoryMode {
    Ordinary,
    Owned,
}

impl RuntimeDirectoryMode {
    fn create_all(self, path: &Path) -> Result<(), InstallError> {
        match self {
            Self::Ordinary => create_dir(path),
            Self::Owned => fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(path)
                .map_err(|error| InstallError::io(path, error)),
        }
    }

    fn write_record(self, path: &Path, bytes: &[u8]) -> Result<(), InstallError> {
        match self {
            Self::Ordinary => write(path, bytes),
            Self::Owned => {
                use std::io::Write;
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(path)
                    .and_then(|mut file| file.write_all(bytes))
                    .map_err(|error| InstallError::io(path, error))
            }
        }
    }
}

/// Which launchers an installation step writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Launchers {
    /// The owner of the active installation: every launcher is its own.
    Owner,
    /// Another installation is active: only launchers that do not exist.
    Missing,
}

/// The stable location of one user.
#[derive(Debug, Clone)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    /// `~/.svode` of the user running the process.
    pub fn user() -> Result<Self, InstallError> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or_else(|| {
                InstallError::new("HOME_UNAVAILABLE", "HOME is not set to an absolute path")
            })?;
        Ok(Self::at(home.join(".svode")))
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Launcher `name` that client configs and skills refer to.
    pub fn launcher(&self, name: &str) -> PathBuf {
        self.root.join("bin").join(name)
    }

    /// Binary `name` of the active runtime, addressed through `current`.
    pub fn active_binary(&self, name: &str) -> PathBuf {
        self.root.join(CURRENT).join("bin").join(name)
    }

    /// The active installed server through the stable current link.
    pub fn active_server_binary(&self) -> PathBuf {
        select_server(&self.root.join(CURRENT).join("bin"))
    }

    /// Stable address of the plugin payload of the active runtime.
    pub fn payload(&self) -> PathBuf {
        self.root.join(CURRENT).join(PAYLOAD)
    }

    pub fn active(&self) -> Option<Runtime> {
        self.runtime_behind(CURRENT)
    }

    pub fn standalone(&self) -> Option<Runtime> {
        self.runtime_behind(STANDALONE)
    }

    fn runtime_behind(&self, link: &str) -> Option<Runtime> {
        let target = fs::read_link(self.root.join(link)).ok()?;
        let dir = self.root.join(target);
        self.read_runtime(dir)
    }

    pub(crate) fn read_runtime(&self, dir: PathBuf) -> Option<Runtime> {
        self.read_runtime_record(dir).ok()
    }

    pub(crate) fn read_runtime_record(&self, dir: PathBuf) -> Result<Runtime, InstallError> {
        let path = dir.join(RECORD);
        let bytes = fs::read(&path).map_err(|error| InstallError::io(&path, error))?;
        decode_runtime_record(dir, &bytes)
    }

    pub(crate) fn runtime_dir(&self, id: &str) -> PathBuf {
        self.root.join(RUNTIMES).join(id)
    }

    /// The stable location must never sit inside a Svode project: when the
    /// home directory already is one, `~/.svode` is its metadata folder.
    pub(crate) fn check_not_project(&self) -> Result<(), InstallError> {
        let config = self.root.join("config.json");
        if config.exists() {
            return Err(InstallError::new(
                "STABLE_LOCATION_IS_PROJECT",
                format!(
                    "{} exists: the home directory is a Svode project, so {} cannot hold the Svode runtime",
                    config.display(),
                    self.root.display()
                ),
            ));
        }
        Ok(())
    }

    /// Builds a runtime directory aside and publishes it under its final
    /// name only when complete, so a link never points to a partial one.
    pub(crate) fn create_runtime(
        &self,
        record: &RuntimeRecord,
        image_sha256: Option<&str>,
        directories: RuntimeDirectoryMode,
        fill: impl FnOnce(&Path) -> Result<(), InstallError>,
    ) -> Result<Runtime, InstallError> {
        if !record
            .version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        {
            return Err(InstallError::new(
                "INVALID_RUNTIME",
                format!("unexpected runtime version {:?}", record.version),
            ));
        }
        let runtimes = self.root.join(RUNTIMES);
        let kind = match record.kind {
            RuntimeKind::Desktop => "desktop",
            RuntimeKind::Standalone => "standalone",
        };
        let id = format!("{kind}-{}-{}", record.version, unique());
        let staging = runtimes.join(format!("{STAGING}{id}"));
        if matches!(directories, RuntimeDirectoryMode::Owned) {
            // Never take ownership of an existing interrupted directory.
            fs::DirBuilder::new()
                .mode(0o755)
                .create(&staging)
                .map_err(|error| InstallError::io(&staging, error))?;
        }
        let built = (|| {
            directories.create_all(&staging.join("bin"))?;
            fill(&staging)?;
            directories.write_record(
                &staging.join(RECORD),
                &runtime_record_bytes(record, image_sha256)?,
            )
        })();
        if let Err(error) = built {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
        let dir = runtimes.join(&id);
        if matches!(directories, RuntimeDirectoryMode::Owned)
            && !fs::symlink_metadata(&dir)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(InstallError::new(
                "INSTALL_IMAGE_CHANGED",
                "The unpublished generation name is already occupied",
            ));
        }
        fs::rename(&staging, &dir).map_err(|error| InstallError::io(&dir, error))?;
        Ok(Runtime {
            dir,
            record: record.clone(),
            image_sha256: image_sha256.map(str::to_owned),
        })
    }

    pub(crate) fn activate(&self, runtime: &Runtime) -> Result<(), InstallError> {
        self.switch(CURRENT, runtime)
    }

    pub(crate) fn set_standalone(&self, runtime: &Runtime) -> Result<(), InstallError> {
        self.switch(STANDALONE, runtime)
    }

    /// Points `link` at `runtime` with one rename(2) over the old link, so a
    /// reader sees either the old or the new runtime.
    fn switch(&self, link: &str, runtime: &Runtime) -> Result<(), InstallError> {
        let target = runtime
            .dir
            .strip_prefix(&self.root)
            .unwrap_or(&runtime.dir)
            .to_path_buf();
        let path = self.root.join(link);
        let temporary = self.root.join(format!(".{link}.{}", unique()));
        symlink(&target, &temporary).map_err(|error| InstallError::io(&temporary, error))?;
        fs::rename(&temporary, &path).map_err(|error| {
            let _ = fs::remove_file(&temporary);
            InstallError::io(&path, error)
        })
    }

    pub(crate) fn remove_standalone_link(&self) -> Result<(), InstallError> {
        remove_file(&self.root.join(STANDALONE))
    }

    pub(crate) fn remove_active_link(&self) -> Result<(), InstallError> {
        remove_file(&self.root.join(CURRENT))
    }

    /// Writes the launchers as copies of `source`, each replaced by rename
    /// so a launcher that is starting keeps working.
    pub(crate) fn install_launchers(
        &self,
        source: &Path,
        which: Launchers,
    ) -> Result<(), InstallError> {
        let bin = self.root.join("bin");
        create_dir(&bin)?;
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
            let temporary = bin.join(format!(".{name}.{}", unique()));
            write(&temporary, &content)?;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o755))
                .and_then(|()| fs::rename(&temporary, &path))
                .map_err(|error| {
                    let _ = fs::remove_file(&temporary);
                    InstallError::io(&path, error)
                })?;
        }
        Ok(())
    }

    /// Removes runtime directories that neither link points to, including
    /// staging left by an interrupted step. A process started from a removed
    /// runtime keeps running.
    pub(crate) fn collect_garbage(&self) -> Result<(), InstallError> {
        let runtimes = self.root.join(RUNTIMES);
        let Ok(entries) = fs::read_dir(&runtimes) else {
            return Ok(());
        };
        let mut keep = [self.active(), self.standalone()]
            .into_iter()
            .flatten()
            .map(|runtime| runtime.dir)
            .collect::<HashSet<_>>();
        keep.extend(self.pending_directories()?);
        for entry in entries.flatten() {
            let path = entry.path();
            if !keep.contains(&path) {
                fs::remove_dir_all(&path).map_err(|error| InstallError::io(&path, error))?;
            }
        }
        Ok(())
    }

    /// Removes everything the stable location holds: launchers, links and
    /// runtimes. Unknown files stay, and so does a directory holding them.
    pub(crate) fn remove_all(&self) -> Result<(), InstallError> {
        self.remove_pending()?;
        for name in LAUNCHERS {
            remove_file(&self.launcher(name))?;
        }
        remove_file(&self.root.join(CURRENT))?;
        remove_file(&self.root.join(STANDALONE))?;
        let runtimes = self.root.join(RUNTIMES);
        if runtimes.exists() {
            fs::remove_dir_all(&runtimes).map_err(|error| InstallError::io(&runtimes, error))?;
        }
        for dir in [self.root.join("bin"), self.root.clone()] {
            let _ = fs::remove_dir(dir);
        }
        Ok(())
    }
}

/// Fills a generation in `dir`: linked binaries for the legacy Desktop
/// caller or files for a copied generation, and a copy of the payload.
pub(crate) fn fill_runtime(
    dir: &Path,
    binaries: &Path,
    payload: &Path,
    link_binaries: bool,
    directories: RuntimeDirectoryMode,
) -> Result<(), InstallError> {
    for name in crate::RUNTIME_BINARIES {
        let (source, target) = (binaries.join(name), dir.join("bin").join(name));
        if link_binaries {
            symlink(&source, &target).map_err(|error| InstallError::io(&target, error))?;
        } else {
            fs::copy(&source, &target).map_err(|error| InstallError::io(&source, error))?;
        }
    }
    // Existing supervisors, SSH clients and the old serving updater still
    // execute this path. Publish it with the new directory, not by changing
    // an older serving directory. Both names reach the same executable.
    let alias = dir.join("bin").join(LEGACY_SERVER_BINARY);
    symlink(SERVER_BINARY, &alias).map_err(|error| InstallError::io(&alias, error))?;
    copy_tree(payload, &dir.join(PAYLOAD), directories)
}

/// A complete runtime source: every binary and the payload of the version.
pub(crate) fn check_source(binaries: &Path, payload: &Path) -> Result<(), InstallError> {
    check_bundle(binaries, payload, binaries.join(SERVER_BINARY))
}

/// Read back the exact unpublished immutable record as well as its
/// files; an ordinary linked generation cannot be substituted here.
pub(crate) fn verify_unpublished_image(
    runtime: &Runtime,
    expected_record: &RuntimeRecord,
    image_sha256: &str,
) -> Result<(), InstallError> {
    let path = runtime.dir.join(RECORD);
    if runtime.record != *expected_record
        || runtime.image_sha256.as_deref() != Some(image_sha256)
        || fs::read(&path).map_err(|error| InstallError::io(&path, error))?
            != runtime_record_bytes(expected_record, Some(image_sha256))?
    {
        return Err(InstallError::new(
            "INSTALL_IMAGE_CHANGED",
            "The prepared legacy candidate record changed",
        ));
    }
    check_installed(runtime)?;
    Ok(())
}

pub(crate) fn check_installed(runtime: &Runtime) -> Result<(), InstallError> {
    check_bundle(
        &runtime.dir.join("bin"),
        &runtime.dir.join(PAYLOAD),
        runtime.server_binary(),
    )?;
    runtime.verify_image()
}

fn check_bundle(binaries: &Path, payload: &Path, server: PathBuf) -> Result<(), InstallError> {
    for name in crate::RUNTIME_BINARIES {
        let path = if name == SERVER_BINARY {
            server.clone()
        } else {
            binaries.join(name)
        };
        if !is_executable(&path) {
            return Err(InstallError::new(
                "INVALID_RUNTIME",
                format!("{} is missing or not executable", path.display()),
            ));
        }
    }
    let manifest = payload.join(".claude-plugin/plugin.json");
    if !manifest.is_file() {
        return Err(InstallError::new(
            "INVALID_RUNTIME",
            format!(
                "the plugin payload is incomplete: {} is missing",
                manifest.display()
            ),
        ));
    }
    Ok(())
}

fn select_server(binaries: &Path) -> PathBuf {
    let canonical = binaries.join(SERVER_BINARY);
    let legacy = binaries.join(LEGACY_SERVER_BINARY);
    // symlink_metadata sees even a broken canonical symlink; do not hide
    // such damage by executing a different name.
    if fs::symlink_metadata(&canonical)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        && fs::symlink_metadata(&legacy).is_ok()
    {
        legacy
    } else {
        canonical
    }
}

pub(crate) fn is_owned_executable(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

pub(crate) fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn copy_tree(
    source: &Path,
    target: &Path,
    directories: RuntimeDirectoryMode,
) -> Result<(), InstallError> {
    directories.create_all(target)?;
    let entries = fs::read_dir(source).map_err(|error| InstallError::io(source, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| InstallError::io(source, error))?;
        let (from, to) = (entry.path(), target.join(entry.file_name()));
        let kind = entry
            .file_type()
            .map_err(|error| InstallError::io(&from, error))?;
        if kind.is_dir() {
            copy_tree(&from, &to, directories)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(&from).map_err(|error| InstallError::io(&from, error))?;
            symlink(link, &to).map_err(|error| InstallError::io(&to, error))?;
        } else {
            fs::copy(&from, &to).map_err(|error| InstallError::io(&from, error))?;
        }
    }
    Ok(())
}

pub(crate) fn decode_runtime_record(dir: PathBuf, bytes: &[u8]) -> Result<Runtime, InstallError> {
    let path = dir.join(RECORD);
    let stored: StoredRuntime = serde_json::from_slice(bytes).map_err(|error| {
        InstallError::new("INVALID_RUNTIME", format!("{}: {error}", path.display()))
    })?;
    Ok(Runtime {
        dir,
        record: stored.record,
        image_sha256: stored.image_sha256,
    })
}

pub(crate) fn runtime_record_bytes(
    record: &RuntimeRecord,
    image_sha256: Option<&str>,
) -> Result<Vec<u8>, InstallError> {
    serde_json::to_vec_pretty(&StoredRuntime {
        record: record.clone(),
        image_sha256: image_sha256.map(str::to_owned),
    })
    .map_err(|error| InstallError::new("INSTALL_IO_ERROR", error.to_string()))
}

fn create_dir(path: &Path) -> Result<(), InstallError> {
    fs::create_dir_all(path).map_err(|error| InstallError::io(path, error))
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    fs::write(path, bytes).map_err(|error| InstallError::io(path, error))
}

fn remove_file(path: &Path) -> Result<(), InstallError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(InstallError::io(path, error))
        }
        _ => Ok(()),
    }
}

/// Name suffix no other step of this or another process uses.
pub(crate) fn unique() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{nanos:x}{:x}", std::process::id())
}
