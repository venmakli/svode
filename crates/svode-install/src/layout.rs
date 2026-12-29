//! The stable location on disk: paths, runtime directories and the atomic
//! switches of its links and launchers.

use std::collections::HashSet;
use std::fs::{self, File};
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use crate::LEGACY_SERVER_BINARY;
use crate::error::InstallError;
use crate::host_inspection::StoredRuntime;
use crate::{LAUNCHERS, PAYLOAD, RuntimeKind, RuntimeRecord, SERVER_BINARY};

pub(crate) const CURRENT: &str = "current";
pub(crate) const STANDALONE: &str = "standalone";
pub(crate) const RUNTIMES: &str = "runtimes";
pub(crate) const RECORD: &str = "runtime.json";
const STAGING: &str = ".staging-";
const COPYING: &str = ".copying-";

#[cfg(unix)]
mod stable_leaf;
#[cfg(windows)]
pub(crate) mod windows_leaf;

#[cfg(windows)]
pub(crate) fn exe_name(name: &str) -> String {
    if name.ends_with(".exe") {
        name.to_owned()
    } else {
        format!("{name}.exe")
    }
}
/// One runtime directory under `runtimes/`.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub dir: PathBuf,
    pub record: RuntimeRecord,
    pub(crate) image_sha256: Option<String>,
    pub(crate) local_observation: bool,
}

impl Runtime {
    /// Only the pre-cutover Desktop points back into its mutable app bundle.
    /// Standalone and immutable Desktop generations carry their own binaries.
    pub fn is_linked_desktop(&self) -> bool {
        self.record.kind == RuntimeKind::Desktop && self.image_sha256.is_none()
    }

    /// A copied image remains runnable after its Desktop package is gone.
    /// Only complete removal, not a transient unreadable or partial update,
    /// allows the idle launcher to fall back to a checked standalone.
    pub(crate) fn desktop_removed(&self) -> bool {
        self.record.kind == RuntimeKind::Desktop
            && self.image_sha256.is_some()
            && self.record.binaries.as_ref().is_some_and(|origin| {
                crate::RUNTIME_BINARIES.into_iter().all(|name| {
                    #[cfg(windows)]
                    let name = exe_name(name);
                    fs::symlink_metadata(origin.join(name))
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                })
            })
    }

    pub fn binary(&self, name: &str) -> PathBuf {
        #[cfg(unix)]
        {
            self.dir.join("bin").join(name)
        }
        #[cfg(windows)]
        {
            self.dir.join("bin").join(exe_name(name))
        }
    }

    /// Whether `name` of this runtime can be started. A linked Desktop
    /// generation loses its executables if its app is removed or moved.
    pub fn runs(&self, name: &str) -> bool {
        is_executable(&self.binary(name))
    }

    /// Select the installed server, including a legacy-only bundle.
    pub fn server_binary(&self) -> PathBuf {
        #[cfg(unix)]
        {
            select_server(&self.dir.join("bin"))
        }
        #[cfg(windows)]
        {
            self.binary(SERVER_BINARY)
        }
    }

    pub fn runs_server(&self) -> bool {
        is_executable(&self.server_binary())
    }

    pub(crate) fn has_canonical_server(&self) -> bool {
        #[cfg(unix)]
        {
            self.runs(SERVER_BINARY)
                && fs::read_link(self.binary(LEGACY_SERVER_BINARY))
                    .is_ok_and(|target| target == Path::new(SERVER_BINARY))
        }
        #[cfg(windows)]
        {
            is_owned_executable(&self.binary(SERVER_BINARY))
        }
    }

    pub(crate) fn verify_image(&self) -> Result<(), InstallError> {
        self.observe_image().map(|_| ())
    }

    pub(crate) fn observe_image(&self) -> Result<Option<crate::image::Observation>, InstallError> {
        let Some(expected) = &self.image_sha256 else {
            return Ok(None);
        };
        let changed = || {
            InstallError::new(
                "INSTALL_IMAGE_CHANGED",
                format!(
                    "The prepared runtime image is incomplete or changed: {}",
                    self.dir.display()
                ),
            )
        };
        if !self.has_canonical_server() {
            return Err(changed());
        }
        let (actual, image) =
            crate::image::observed_digest(&self.dir.join("bin"), &self.dir.join(PAYLOAD))?;
        if actual != *expected {
            return Err(changed());
        }
        Ok(Some(image))
    }

    pub(crate) fn has_payload(&self) -> bool {
        self.dir
            .join(PAYLOAD)
            .join(".claude-plugin/plugin.json")
            .is_file()
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn is_published_standalone(&self) -> bool {
        self.dir
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(&format!("standalone-{}-", crate::VERSION)))
            .is_some_and(generation_suffix)
            && known_generation_contents(&self.dir, true, None, None).unwrap_or(false)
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
        #[cfg(unix)]
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or_else(|| {
                InstallError::new("HOME_UNAVAILABLE", "HOME is not set to an absolute path")
            })?;
        #[cfg(windows)]
        let home = {
            let raw = std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .ok_or_else(|| {
                    InstallError::new(
                        "HOME_UNAVAILABLE",
                        "USERPROFILE is not set to an absolute path",
                    )
                })?;
            raw.canonicalize()
                .map(|canonical| crate::windows_native::strip_verbatim_disk(&canonical))
                .unwrap_or(raw)
        };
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
        #[cfg(unix)]
        {
            self.root.join("bin").join(name)
        }
        #[cfg(windows)]
        {
            self.root.join("bin").join(exe_name(name))
        }
    }

    /// Binary `name` of the active runtime, addressed through `current`.
    pub fn active_binary(&self, name: &str) -> PathBuf {
        #[cfg(unix)]
        {
            self.root.join(CURRENT).join("bin").join(name)
        }
        #[cfg(windows)]
        {
            self.active()
                .map(|runtime| runtime.binary(name))
                .unwrap_or_else(|| self.root.join(CURRENT).join("bin").join(exe_name(name)))
        }
    }

    /// The active installed server through the stable current link.
    pub fn active_server_binary(&self) -> PathBuf {
        #[cfg(unix)]
        {
            select_server(&self.root.join(CURRENT).join("bin"))
        }
        #[cfg(windows)]
        {
            self.active()
                .map(|runtime| runtime.server_binary())
                .unwrap_or_else(|| {
                    self.root
                        .join(CURRENT)
                        .join("bin")
                        .join(exe_name(SERVER_BINARY))
                })
        }
    }

    /// Stable address of the plugin payload of the active runtime.
    pub fn payload(&self) -> PathBuf {
        #[cfg(unix)]
        {
            self.root.join(CURRENT).join(PAYLOAD)
        }
        #[cfg(windows)]
        {
            self.active()
                .map(|runtime| runtime.dir.join(PAYLOAD))
                .unwrap_or_else(|| self.root.join(CURRENT).join(PAYLOAD))
        }
    }

    pub fn active(&self) -> Option<Runtime> {
        self.runtime_behind(CURRENT)
    }

    /// Read and validate only the active generation without changing the
    /// selection or recovering an update. A standby is never evidence for
    /// changing the configuration of clients attached to this installation.
    pub fn verified_active_runtime(&self) -> Option<Runtime> {
        self.guard_ordinary_pending().ok()?;
        let active = self.active()?;
        check_installed(&active).ok()?;
        Some(active)
    }

    pub fn standalone(&self) -> Option<Runtime> {
        self.runtime_behind(STANDALONE)
    }

    fn runtime_behind(&self, link: &str) -> Option<Runtime> {
        #[cfg(unix)]
        {
            let target = fs::read_link(self.root.join(link)).ok()?;
            let dir = self.root.join(target);
            self.read_runtime(dir)
        }
        #[cfg(windows)]
        {
            let id = windows_leaf::read_selector_id(&self.root, link).ok()??;
            self.read_runtime(self.runtime_dir(&id))
        }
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
        #[cfg(windows)]
        {
            if let Some(parent) = self.root.parent() {
                create_dir(parent)?;
            }
            crate::windows_native::create_private_dir(&self.root)?;
        }
        let kind = match record.kind {
            RuntimeKind::Desktop => "desktop",
            RuntimeKind::Standalone => "standalone",
        };
        let id = format!("{kind}-{}-{}", record.version, unique());
        let staging = runtimes.join(format!("{STAGING}{id}"));
        create_dir(&runtimes)?;
        fs::create_dir(&staging).map_err(|error| InstallError::io(&staging, error))?;
        let built = (|| {
            create_dir(&staging.join("bin"))?;
            // A crash mid-copy leaves no runtime record. Bind this marker
            // to the exact generation before copying any companion.
            let marker = staging.join(format!("{COPYING}{id}"));
            fs::create_dir(&marker).map_err(|error| InstallError::io(&marker, error))?;
            fill(&staging)?;
            write(
                &staging.join(RECORD),
                &runtime_record_bytes(record, image_sha256)?,
            )?;
            fs::remove_dir(&marker).map_err(|error| InstallError::io(&marker, error))
        })();
        if let Err(error) = built {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
        let dir = runtimes.join(&id);
        fs::rename(&staging, &dir).map_err(|error| InstallError::io(&dir, error))?;
        Ok(Runtime {
            dir,
            record: record.clone(),
            image_sha256: image_sha256.map(str::to_owned),
            local_observation: local_observation(record, image_sha256),
        })
    }

    pub(crate) fn activate(&self, runtime: &Runtime) -> Result<(), InstallError> {
        self.switch(CURRENT, runtime)
    }

    pub(crate) fn set_standalone(&self, runtime: &Runtime) -> Result<(), InstallError> {
        self.switch(STANDALONE, runtime)
    }

    /// Points `link` at `runtime` with one atomic switch over the old selector,
    /// so a reader sees either the old or the new runtime.
    fn switch(&self, link: &str, runtime: &Runtime) -> Result<(), InstallError> {
        let root = open_root_directory(&self.root)?;
        self.switch_at(&root, link, runtime)
    }

    pub(crate) fn remove_standalone_link(&self) -> Result<(), InstallError> {
        self.remove_selector(STANDALONE)
    }

    fn remove_selector(&self, link: &str) -> Result<(), InstallError> {
        match fs::symlink_metadata(&self.root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(InstallError::io(&self.root, error)),
            Ok(_) => {}
        }
        let root = open_root_directory(&self.root)?;
        self.restore_selector_at(&root, link, None)
    }

    /// Writes the launchers as copies of `source`, each replaced atomically
    /// so a launcher that is starting keeps working.
    pub(crate) fn install_launchers(
        &self,
        source: &Path,
        which: Launchers,
    ) -> Result<(), InstallError> {
        let root = self.open_launcher_root()?;
        self.write_launchers_at(&root, source, which)
    }

    pub(crate) fn open_launcher_root(&self) -> Result<File, InstallError> {
        #[cfg(windows)]
        {
            if let Some(parent) = self.root.parent() {
                create_dir(parent)?;
            }
            crate::windows_native::create_private_dir(&self.root)?;
        }
        create_dir(&self.root.join("bin"))?;
        open_root_directory(&self.root)
    }

    /// Remove only generations produced by create_runtime. In particular
    /// a ".staging-" prefix or a copied manifest alone proves no ownership.
    fn owns_generation(&self, path: &Path, source: Option<(&Path, &Path)>) -> bool {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        #[cfg(windows)]
        if crate::image::metadata(path).is_err() {
            return false;
        }
        let stage = name.strip_prefix(STAGING);
        let Some((kind, rest)) = stage.unwrap_or(name).split_once('-') else {
            return false;
        };
        let kind = match kind {
            "desktop" => RuntimeKind::Desktop,
            "standalone" => RuntimeKind::Standalone,
            _ => return false,
        };
        let Some((version, unique)) = rest.rsplit_once('-') else {
            return false;
        };
        if semver::Version::parse(version).is_err() || !generation_suffix(unique) {
            return false;
        }
        let recorded = match self.read_runtime(path.to_owned()) {
            // A stale immutable digest can mean user files appeared inside
            // the variable payload tree. Use the same image check as admission.
            Some(runtime)
                if runtime.record.kind == kind
                    && runtime.record.version == version
                    && runtime.verify_image().is_ok() =>
            {
                true
            }
            None if stage.is_some()
                && fs::symlink_metadata(path.join(RECORD))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                false
            }
            _ => return false,
        };
        let marker = stage.map(|id| format!("{COPYING}{id}")).filter(|name| {
            let marker = path.join(name);
            plain_directory(&marker)
                && fs::read_dir(marker).is_ok_and(|mut entries| entries.next().is_none())
        });
        known_generation_contents(path, recorded, marker.as_deref(), source).unwrap_or(false)
    }

    /// Keep the active, standby, pending and rollback directories pinned.
    pub(crate) fn collect_garbage(&self) -> Result<(), InstallError> {
        self.collect_generations(false, None)
    }

    pub(crate) fn collect_generations(
        &self,
        staging_only: bool,
        source: Option<(&Path, &Path)>,
    ) -> Result<(), InstallError> {
        let runtimes = self.root.join(RUNTIMES);
        if !fs::symlink_metadata(&runtimes).is_ok_and(|meta| meta.is_dir()) {
            return Ok(());
        }
        #[cfg(windows)]
        if crate::image::metadata(&runtimes).is_err() {
            return Ok(());
        }
        let Ok(entries) = fs::read_dir(&runtimes) else {
            return Ok(());
        };
        let mut entries = entries
            .flatten()
            .filter(|entry| {
                !staging_only || entry.file_name().to_string_lossy().starts_with(STAGING)
            })
            .peekable();
        if entries.peek().is_none() {
            return Ok(());
        }
        let pending = self.pending_directories()?;
        let active = self.active();
        let installed = active
            .as_ref()
            .map(|runtime| (runtime.dir.join("bin"), runtime.dir.join(PAYLOAD)));
        let source = source.or_else(|| {
            installed
                .as_ref()
                .map(|(bin, payload)| (bin.as_path(), payload.as_path()))
        });
        let mut keep = [active, self.standalone()]
            .into_iter()
            .flatten()
            .map(|runtime| runtime.dir)
            .collect::<HashSet<_>>();
        keep.extend(pending);
        for entry in entries {
            let path = entry.path();
            if keep.contains(&path)
                || !entry.file_type().is_ok_and(|kind| kind.is_dir())
                || !self.owns_generation(&path, source)
            {
                continue;
            }
            // After checking the image is idle, take it out of the named
            // generations before deleting it. A crash during deletion must
            // not leave a corrupt generation blocking ordinary ingress.
            #[cfg(windows)]
            let path = if !entry.file_name().to_string_lossy().starts_with(STAGING) {
                let stage =
                    runtimes.join(format!("{STAGING}{}", entry.file_name().to_string_lossy()));
                if !fs::symlink_metadata(&stage)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                    || fs::rename(&path, &stage).is_err()
                {
                    // Retry at the next collection after the old image
                    // exits. Never replace another, possibly foreign stage.
                    continue;
                }
                stage
            } else {
                path
            };
            fs::remove_dir_all(&path).map_err(|error| InstallError::io(&path, error))?;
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
        self.collect_garbage()?;
        for dir in [
            self.root.join(RUNTIMES),
            self.root.join("bin"),
            self.root.clone(),
        ] {
            let _ = fs::remove_dir(dir);
        }
        Ok(())
    }
}

fn generation_suffix(value: &str) -> bool {
    (17..=24).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

// Older stages predate the ownership marker. Never infer ownership from
// a companion's name alone. Compare a partial copy to the supplied image.
fn plain_directory(path: &Path) -> bool {
    #[cfg(windows)]
    if crate::image::metadata(path).is_err() {
        return false;
    }
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn copied_tree(path: &Path, source: &Path) -> std::io::Result<bool> {
    if !plain_directory(path) || !plain_directory(source) {
        return Ok(false);
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let original = source.join(entry.file_name());
        let matched = if entry.file_type()?.is_dir() {
            copied_tree(&entry.path(), &original)?
        } else {
            copied_prefix(&entry.path(), &original)?
        };
        if !matched {
            return Ok(false);
        }
    }
    Ok(true)
}

fn copied_prefix(path: &Path, source: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    #[cfg(windows)]
    if !crate::image::metadata(path).is_ok_and(|meta| meta.is_file())
        || !crate::image::metadata(source).is_ok_and(|meta| meta.is_file())
    {
        return Ok(false);
    }
    if !fs::symlink_metadata(path)?.is_file() || !fs::symlink_metadata(source)?.is_file() {
        return Ok(false);
    }
    let mut partial = File::open(path)?;
    let mut original = File::open(source)?;
    let mut actual = [0; 8192];
    let mut expected = [0; 8192];
    loop {
        let n = partial.read(&mut actual)?;
        if n == 0 {
            return Ok(true);
        }
        original.read_exact(&mut expected[..n])?;
        if actual[..n] != expected[..n] {
            return Ok(false);
        }
    }
}

fn known_generation_contents(
    path: &Path,
    recorded: bool,
    marker: Option<&str>,
    source: Option<(&Path, &Path)>,
) -> std::io::Result<bool> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        #[cfg(windows)]
        if crate::image::metadata(&entry.path()).is_err() {
            return Ok(false);
        }
        match entry.file_name().to_str() {
            Some(name) if Some(name) == marker && kind.is_dir() => {}
            Some(RECORD) if recorded && kind.is_file() => {}
            Some("bin") if kind.is_dir() => {
                for binary in fs::read_dir(entry.path())? {
                    let binary = binary?;
                    let kind = binary.file_type()?;
                    let name = binary.file_name();
                    #[cfg(unix)]
                    let known = name == LEGACY_SERVER_BINARY
                        || crate::RUNTIME_BINARIES.iter().any(|file| name == *file);
                    #[cfg(windows)]
                    let known = crate::RUNTIME_BINARIES
                        .iter()
                        .any(|file| name == exe_name(file).as_str());
                    #[cfg(unix)]
                    if !recorded
                        && name == LEGACY_SERVER_BINARY
                        && kind.is_symlink()
                        && fs::read_link(binary.path())? == Path::new(SERVER_BINARY)
                    {
                        continue;
                    }
                    if !known || !(kind.is_file() || recorded && kind.is_symlink()) {
                        return Ok(false);
                    }
                    if !recorded
                        && marker.is_none()
                        && !source.is_some_and(|(source, _)| {
                            plain_directory(source)
                                && copied_prefix(&binary.path(), &source.join(name))
                                    .unwrap_or(false)
                        })
                    {
                        return Ok(false);
                    }
                    #[cfg(windows)]
                    if !windows_leaf::can_retire_binary(&binary.path()) {
                        return Ok(false);
                    }
                }
            }
            Some("plugins") if kind.is_dir() => {
                for plugin in fs::read_dir(entry.path())? {
                    let plugin = plugin?;
                    if plugin.path() != path.join(PAYLOAD)
                        || !plain_directory(&plugin.path())
                        || (!recorded
                            && !source.is_some_and(|(_, payload)| {
                                copied_tree(&plugin.path(), payload).unwrap_or(false)
                            }))
                    {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Fills a generation in `dir`: linked binaries for the legacy Desktop
/// caller or files for a copied generation, and a copy of the payload.
pub(crate) fn fill_runtime(
    dir: &Path,
    binaries: &Path,
    payload: &Path,
    link_binaries: bool,
) -> Result<(), InstallError> {
    #[cfg(windows)]
    if link_binaries {
        return Err(InstallError::new(
            "INVALID_RUNTIME",
            "Windows installations require immutable copied runtime generations",
        ));
    }
    for name in crate::RUNTIME_BINARIES {
        #[cfg(unix)]
        let file_name = name;
        #[cfg(windows)]
        let file_name = exe_name(name);
        let (source, target) = (binaries.join(&file_name), dir.join("bin").join(&file_name));
        #[cfg(unix)]
        if link_binaries {
            symlink(&source, &target).map_err(|error| InstallError::io(&target, error))?;
            continue;
        }
        fs::copy(&source, &target).map_err(|error| InstallError::io(&source, error))?;
    }
    #[cfg(unix)]
    {
        // Existing supervisors, SSH clients and the old serving updater still
        // execute this path. Publish it with the new directory, not by changing
        // an older serving directory. Both names reach the same executable.
        let alias = dir.join("bin").join(LEGACY_SERVER_BINARY);
        symlink(SERVER_BINARY, &alias).map_err(|error| InstallError::io(&alias, error))?;
    }
    copy_tree(payload, &dir.join(PAYLOAD))
}

/// A complete runtime source: every binary and the payload of the version.
pub(crate) fn check_source(binaries: &Path, payload: &Path) -> Result<(), InstallError> {
    #[cfg(unix)]
    let server = binaries.join(SERVER_BINARY);
    #[cfg(windows)]
    let server = binaries.join(exe_name(SERVER_BINARY));
    check_bundle(binaries, payload, server)
}

pub(crate) fn check_installed(runtime: &Runtime) -> Result<(), InstallError> {
    check_installed_files(runtime)?;
    runtime.verify_image()
}

pub(crate) fn check_installed_files(runtime: &Runtime) -> Result<(), InstallError> {
    check_bundle(
        &runtime.dir.join("bin"),
        &runtime.dir.join(PAYLOAD),
        runtime.server_binary(),
    )
}

fn check_bundle(binaries: &Path, payload: &Path, server: PathBuf) -> Result<(), InstallError> {
    for name in crate::RUNTIME_BINARIES {
        let path = if name == SERVER_BINARY {
            server.clone()
        } else {
            #[cfg(unix)]
            {
                binaries.join(name)
            }
            #[cfg(windows)]
            {
                binaries.join(exe_name(name))
            }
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

#[cfg(unix)]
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
    #[cfg(unix)]
    {
        fs::symlink_metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(windows)]
    {
        crate::image::metadata(path).is_ok_and(|meta| meta.is_file())
    }
}

pub(crate) fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(windows)]
    {
        is_owned_executable(path)
    }
}

fn copy_tree(source: &Path, target: &Path) -> Result<(), InstallError> {
    create_dir(target)?;
    let entries = fs::read_dir(source).map_err(|error| InstallError::io(source, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| InstallError::io(source, error))?;
        let (from, to) = (entry.path(), target.join(entry.file_name()));
        let kind = entry
            .file_type()
            .map_err(|error| InstallError::io(&from, error))?;
        if kind.is_dir() {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                let meta =
                    fs::symlink_metadata(&from).map_err(|error| InstallError::io(&from, error))?;
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(InstallError::new(
                        "INVALID_RUNTIME",
                        format!(
                            "Reparse point not allowed in runtime payload: {}",
                            from.display()
                        ),
                    ));
                }
            }
            copy_tree(&from, &to)?;
        } else if kind.is_symlink() {
            #[cfg(unix)]
            {
                let link = fs::read_link(&from).map_err(|error| InstallError::io(&from, error))?;
                symlink(link, &to).map_err(|error| InstallError::io(&to, error))?;
            }
            #[cfg(windows)]
            {
                return Err(InstallError::new(
                    "INVALID_RUNTIME",
                    format!(
                        "Symlink not allowed in Windows runtime payload: {}",
                        from.display()
                    ),
                ));
            }
        } else {
            fs::copy(&from, &to).map_err(|error| InstallError::io(&from, error))?;
        }
    }
    Ok(())
}

pub(crate) fn open_root_directory(path: &Path) -> Result<File, InstallError> {
    #[cfg(unix)]
    {
        File::open(path).map_err(|error| InstallError::io(path, error))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL,
        };
        fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(|error| InstallError::io(path, error))
    }
}

pub(crate) fn decode_runtime_record(dir: PathBuf, bytes: &[u8]) -> Result<Runtime, InstallError> {
    let stored = StoredRuntime::decode(bytes)?;
    Ok(Runtime {
        dir,
        record: stored.record,
        image_sha256: stored.image_sha256,
        local_observation: stored.local_observation,
    })
}

fn local_observation(record: &RuntimeRecord, image: Option<&str>) -> bool {
    cfg!(any(target_os = "macos", target_os = "linux", windows))
        && record.kind == RuntimeKind::Desktop
        && image.is_some()
}

pub(crate) fn runtime_record_bytes(
    record: &RuntimeRecord,
    image_sha256: Option<&str>,
) -> Result<Vec<u8>, InstallError> {
    serde_json::to_vec_pretty(&StoredRuntime {
        record: record.clone(),
        image_sha256: image_sha256.map(str::to_owned),
        local_observation: local_observation(record, image_sha256),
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

#[test]
fn failed_fill_removes_its_own_partial_stage_before_any_later_collection() {
    let temp = tempfile::tempdir().unwrap();
    let layout = Layout::at(temp.path().canonicalize().unwrap().join(".svode"));
    let record = RuntimeRecord {
        kind: RuntimeKind::Standalone,
        version: crate::VERSION.to_owned(),
        binaries: None,
        ssh_bridge: false,
    };
    let error = layout
        .create_runtime(&record, None, |stage| {
            write(&stage.join("bin/partial"), b"unfinished")?;
            Err(InstallError::new("INVALID_RUNTIME", "failed copy"))
        })
        .unwrap_err();
    assert_eq!(error.code, "INVALID_RUNTIME");
    assert_eq!(
        fs::read_dir(layout.root().join(RUNTIMES)).unwrap().count(),
        0
    );
}
