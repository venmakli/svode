//! Explicit first-legacy stable namespace and app-config permission closure. Only the
//! existing installation transaction can invoke this preflight; ordinary
//! startup, installation, lookup and runtime admission never repair modes.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::{DesktopRuntime, InstallError, Layout, LegacyRetiredInventory};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod config_target;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) use config_target::{LegacyAppConfigTarget, LegacyAppConfigTargetObservation};

/// Exact read-only observation given to the trusted native installation
/// owner. It is not a public caller-provided migration receipt or an
/// assertion about package provenance, process cessation, or admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyStablePermissionObservation {
    pub namespace: PathBuf,
    pub parent: ObservedIdentity,
    pub candidate_binaries: PathBuf,
    pub candidate_payload: PathBuf,
    pub candidate_version: String,
    pub candidate_content_sha256: String,
    pub entries: Vec<ObservedEntry>,
}

impl LegacyStablePermissionObservation {
    /// Check the pinned official predecessor's preserved launcher copies
    /// and copied payload. Use only the fresh actual observation supplied
    /// by this installing owner's pre/post permission callback. This is
    /// not a full installed-source or known-live verifier, and cannot
    /// authorize normalization or any later transition by itself.
    pub fn verify_released_predecessor(&self) -> Result<(), InstallError> {
        crate::legacy_catalog::verify(self)
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservedContent {
    Directory,
    File { sha256: String },
    Link { target: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedEntry {
    /// Relative to the exact namespace; empty means its root.
    pub path: PathBuf,
    pub identity: ObservedIdentity,
    pub content: ObservedContent,
}

impl ObservedEntry {
    pub(crate) fn needs_tightening(&self) -> bool {
        !matches!(self.content, ObservedContent::Link { .. }) && self.identity.mode & 0o020 != 0
    }
}

/// Permit observation of ordinary legacy modes only. This never makes a
/// group-write entry admissible to normal installation/retirement checks.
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

pub(crate) fn normalize(
    layout: &Layout,
    desktop: &DesktopRuntime<'_>,
    transaction: &File,
    idle: &File,
    mut verify_source: impl FnMut(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
) -> Result<LegacyRetiredInventory, InstallError> {
    let capture = || observe(layout, desktop, transaction, idle, None);
    let mut observed = capture()?;
    authorize(&observed, &capture, &mut verify_source)?;
    let mut checkpointed = false;
    for index in 0..observed.entries.len() {
        if !observed.entries[index].needs_tightening() {
            continue;
        }
        let revised = tighten(
            layout,
            transaction,
            idle,
            &observed,
            &observed.entries[index],
        )?;
        observed.entries[index] = revised;
        if !checkpointed {
            // A tightened root/first entry is a convenient explicit
            // interruption boundary. It is not a retirement receipt. The
            // native verifier rechecks the exact now-partial observation
            // before any further change.
            authorize(&observed, &capture, &mut verify_source)?;
            checkpointed = true;
        }
    }
    let after = capture()?;
    if after != observed || after.entries.iter().any(ObservedEntry::needs_tightening) {
        return Err(changed());
    }
    authorize(&after, &capture, &mut verify_source)?;
    let plan = crate::legacy_retirement::inspect(layout, desktop.binaries, None)?;
    if capture()? != after {
        return Err(changed());
    }
    crate::legacy_retirement::inventory(&plan)
}

/// Read-only strict inventory for a known released predecessor. Bind the
/// pin-checked exact observation to the same retirement inventory as the
/// normalization path, with no chmod, journal or new generation.
pub(crate) fn inspect_released_retirement(
    layout: &Layout,
    desktop: &DesktopRuntime<'_>,
    transaction: &File,
    idle: &File,
) -> Result<LegacyRetiredInventory, InstallError> {
    let before = observe(layout, desktop, transaction, idle, None)?;
    before.verify_released_predecessor()?;
    let plan = crate::legacy_retirement::inspect(layout, desktop.binaries, None)?;
    if observe(layout, desktop, transaction, idle, None)? != before {
        return Err(changed());
    }
    crate::legacy_retirement::inventory(&plan)
}

pub(crate) fn authorize(
    observed: &LegacyStablePermissionObservation,
    capture: &impl Fn() -> Result<LegacyStablePermissionObservation, InstallError>,
    verifier: &mut impl FnMut(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    // The verifier authorizes the entire observed namespace and independently
    // checks source/known live work. Re-observe before relying on it, since
    // an older installation does not participate in these locks.
    verifier(observed)?;
    if capture()? != *observed {
        return Err(changed());
    }
    Ok(())
}

pub(crate) fn observe(
    layout: &Layout,
    desktop: &DesktopRuntime<'_>,
    transaction: &File,
    idle: &File,
    exact_pending: Option<&ObservedEntry>,
) -> Result<LegacyStablePermissionObservation, InstallError> {
    let root = layout.root();
    let parent = safe_parent(root, transaction)?;
    let root_meta = require_open(root, idle)?;
    if !root_meta.is_dir() || root_meta.dev() != parent.device {
        return Err(changed());
    }
    require_plain_mode_filesystem(root, idle)?;
    let canonical = fs::canonicalize(root).map_err(|e| InstallError::io(root, e))?;
    let canonical_parent = canonical.parent().ok_or_else(changed)?;
    if ObservedIdentity::from(&require_open(&canonical, idle)?)
        != ObservedIdentity::from(&root_meta)
        || ObservedIdentity::from(&require_open(canonical_parent, transaction)?) != parent
    {
        return Err(changed());
    }

    let paths = crate::legacy_retirement::recognize_for_permission_preflight(
        layout,
        desktop.binaries,
        exact_pending.is_some(),
    )?;
    let mut allowed_links = HashSet::new();
    for path in &paths {
        if path == Path::new("current") || path == Path::new("standalone") {
            allowed_links.insert(path.clone());
        } else if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("desktop-0.0.11-"))
        {
            for name in crate::legacy_retirement::ORIGINAL_BINARIES {
                allowed_links.insert(path.join("bin").join(name));
            }
        }
    }
    let mut scan = Scan {
        root,
        device: root_meta.dev(),
        allowed_links,
        seen: HashSet::new(),
        entries: Vec::new(),
        exact_pending,
    };
    let file = idle.try_clone().map_err(|e| InstallError::io(root, e))?;
    scan.directory(Path::new(""), file)?;
    if crate::legacy_retirement::recognize_for_permission_preflight(
        layout,
        desktop.binaries,
        exact_pending.is_some(),
    )? != paths
        || safe_parent(root, transaction)? != parent
    {
        return Err(changed());
    }
    crate::layout::check_source(desktop.binaries, desktop.payload)?;
    Ok(LegacyStablePermissionObservation {
        namespace: canonical,
        parent,
        candidate_binaries: desktop.binaries.to_owned(),
        candidate_payload: desktop.payload.to_owned(),
        candidate_version: desktop.version.to_owned(),
        candidate_content_sha256: desktop.immutable_image_sha256()?,
        entries: scan.entries,
    })
}

struct Scan<'a> {
    root: &'a Path,
    device: u64,
    allowed_links: HashSet<PathBuf>,
    exact_pending: Option<&'a ObservedEntry>,
    seen: HashSet<(u64, u64)>,
    entries: Vec<ObservedEntry>,
}

impl Scan<'_> {
    fn push(&mut self, entry: ObservedEntry) -> Result<(), InstallError> {
        if entry.identity.device != self.device
            || !self
                .seen
                .insert((entry.identity.device, entry.identity.inode))
        {
            return Err(changed());
        }
        self.entries.push(entry);
        Ok(())
    }

    fn directory(&mut self, relative: &Path, file: File) -> Result<(), InstallError> {
        let path = entry_path(self.root, relative);
        let before = require_open(&path, &file)?;
        if !before.is_dir() {
            return Err(changed());
        }
        no_acl(&path, &file)?;
        let identity = ObservedIdentity::from(&before);
        self.push(ObservedEntry {
            path: relative.to_owned(),
            identity: identity.clone(),
            content: ObservedContent::Directory,
        })?;
        let mut names = fs::read_dir(&path)
            .and_then(|entries| {
                entries
                    .map(|entry| entry.map(|entry| entry.file_name()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|e| InstallError::io(&path, e))?;
        names.sort();
        for name in names {
            let child = relative.join(name);
            let absolute = self.root.join(&child);
            let meta = metadata(&absolute)?;
            if !observable_mode(&meta) {
                return Err(changed());
            }
            if meta.is_symlink() {
                if !self.allowed_links.contains(&child) {
                    return Err(changed());
                }
                no_link_acl(&absolute)?;
                let target =
                    fs::read_link(&absolute).map_err(|e| InstallError::io(&absolute, e))?;
                let identity = ObservedIdentity::from(&meta);
                if ObservedIdentity::from(&metadata(&absolute)?) != identity {
                    return Err(changed());
                }
                self.push(ObservedEntry {
                    path: child,
                    identity,
                    content: ObservedContent::Link { target },
                })?;
            } else {
                let mut opened = open_child(
                    &file,
                    child.file_name().ok_or_else(changed)?.as_encoded_bytes(),
                    &absolute,
                    meta.is_dir(),
                )?;
                if ObservedIdentity::from(&require_open(&absolute, &opened)?)
                    != ObservedIdentity::from(&meta)
                {
                    return Err(changed());
                }
                if meta.is_dir() {
                    self.directory(&child, opened)?;
                } else {
                    let entry = observe_open(self.root, &child, &mut opened)?;
                    if child == Path::new(crate::update::PENDING) {
                        // The caller validated exactly this receipt-bearing
                        // journal. It is not part of the old pin inventory.
                        if self.exact_pending != Some(&entry)
                            || entry.identity.device != self.device
                            || !self
                                .seen
                                .insert((entry.identity.device, entry.identity.inode))
                        {
                            return Err(changed());
                        }
                    } else {
                        self.push(entry)?;
                    }
                }
            }
        }
        if ObservedIdentity::from(&require_open(&path, &file)?) != identity {
            return Err(changed());
        }
        no_acl(&path, &file)?;
        Ok(())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn observe_journal(
    root: &Path,
    idle: &File,
    slot: crate::update::JournalSlot,
    sync: bool,
) -> Result<ObservedEntry, InstallError> {
    let relative = Path::new(slot.leaf());
    let path = root.join(relative);
    let mut file = open_child(idle, relative.as_os_str().as_encoded_bytes(), &path, false)?;
    let observed = observe_open(root, relative, &mut file)?;
    if observed.identity.mode & 0o7777 != 0o600
        || observed.identity.device
            != idle
                .metadata()
                .map_err(|e| InstallError::io(root, e))?
                .dev()
        || !matches!(observed.content, ObservedContent::File { .. })
    {
        return Err(changed());
    }
    if sync {
        file.sync_all()
            .and_then(|()| idle.sync_all())
            .map_err(|e| InstallError::io(&path, e))?;
        if observe_open(root, relative, &mut file)? != observed {
            return Err(changed());
        }
    }
    Ok(observed)
}

fn observe_open(
    root: &Path,
    relative: &Path,
    file: &mut File,
) -> Result<ObservedEntry, InstallError> {
    let path = entry_path(root, relative);
    let before = require_open(&path, file)?;
    no_acl(&path, file)?;
    let identity = ObservedIdentity::from(&before);
    let is_journal = [
        crate::update::JournalSlot::Pending,
        crate::update::JournalSlot::Completed,
    ]
    .iter()
    .any(|slot| relative == Path::new(slot.leaf()));
    if is_journal && before.len() > crate::host_inspection::MAX_PENDING_JOURNAL_BYTES as u64 {
        return Err(changed());
    }
    let content = if before.is_dir() {
        ObservedContent::Directory
    } else if before.is_file() {
        file.seek(SeekFrom::Start(0))
            .map_err(|e| InstallError::io(&path, e))?;
        let mut hash = Sha256::new();
        let mut buf = [0; 64 * 1024];
        let mut total = 0;
        loop {
            let count = file
                .read(&mut buf)
                .map_err(|e| InstallError::io(&path, e))?;
            if count == 0 {
                break;
            }
            if is_journal {
                total += count;
                if total > crate::host_inspection::MAX_PENDING_JOURNAL_BYTES {
                    return Err(changed());
                }
            }
            hash.update(&buf[..count]);
        }
        ObservedContent::File {
            sha256: format!("{:x}", hash.finalize()),
        }
    } else {
        return Err(changed());
    };
    if ObservedIdentity::from(&require_open(&path, file)?) != identity {
        return Err(changed());
    }
    no_acl(&path, file)?;
    Ok(ObservedEntry {
        path: relative.to_owned(),
        identity,
        content,
    })
}

pub(crate) fn tighten(
    layout: &Layout,
    transaction: &File,
    idle: &File,
    observed: &LegacyStablePermissionObservation,
    entry: &ObservedEntry,
) -> Result<ObservedEntry, InstallError> {
    let root = layout.root();
    if safe_parent(root, transaction)? != observed.parent {
        return Err(changed());
    }
    let mut file = idle.try_clone().map_err(|e| InstallError::io(root, e))?;
    let mut relative = PathBuf::new();
    require_observed_directory(root, &relative, &file, observed)?;
    for component in entry.path.components() {
        let Component::Normal(name) = component else {
            return Err(changed());
        };
        relative.push(name);
        let current = observed
            .entries
            .iter()
            .find(|entry| entry.path == relative)
            .ok_or_else(changed)?;
        let directory = matches!(current.content, ObservedContent::Directory);
        if !directory && relative != entry.path {
            return Err(changed());
        }
        file = open_child(
            &file,
            name.as_encoded_bytes(),
            &root.join(&relative),
            directory,
        )?;
        if directory {
            require_observed_directory(root, &relative, &file, observed)?;
        }
    }
    if observe_open(root, &entry.path, &mut file)? != *entry || !entry.needs_tightening() {
        return Err(changed());
    }
    let path = entry_path(root, &entry.path);
    // fchmod of this verified, owned, nonlinked open descriptor. No
    // pathname chmod, recursive command, ownership or ACL changes.
    let mode = (entry.identity.mode & 0o7777) & !0o020;
    file.set_permissions(Permissions::from_mode(mode))
        .map_err(|e| InstallError::io(&path, e))?;
    file.sync_all().map_err(|e| InstallError::io(&path, e))?;
    let revised = observe_open(root, &entry.path, &mut file)?;
    let mut expected = entry.clone();
    expected.identity.mode &= !0o020;
    expected.identity.changed = revised.identity.changed;
    if revised != expected || safe_parent(root, transaction)? != observed.parent {
        return Err(changed());
    }
    Ok(revised)
}

fn require_observed_directory(
    root: &Path,
    relative: &Path,
    file: &File,
    observed: &LegacyStablePermissionObservation,
) -> Result<(), InstallError> {
    let path = entry_path(root, relative);
    let actual = require_open(&path, file)?;
    let expected = observed
        .entries
        .iter()
        .find(|entry| entry.path == relative)
        .ok_or_else(changed)?;
    if !actual.is_dir()
        || !matches!(expected.content, ObservedContent::Directory)
        || ObservedIdentity::from(&actual) != expected.identity
    {
        return Err(changed());
    }
    no_acl(&path, file)
}

/// Exact metadata-only observation for the trusted native owner to
/// independently match against its product config resolver and source
/// boundary. Neither the path nor this observation is a client repair API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyAppConfigPermissionObservation {
    pub path: PathBuf,
    pub parent: ObservedIdentity,
    pub directory: ObservedIdentity,
}

/// Existing installation transaction holds this descriptor pair during
/// app-config closure. It does not take a second lock, read descendants,
/// initialize configuration or grant operational ownership.
pub(crate) struct LegacyAppConfigDirectory {
    path: PathBuf,
    parent: File,
    directory: File,
}

impl LegacyAppConfigDirectory {
    pub(crate) fn open(path: &Path) -> Result<Self, InstallError> {
        // Only the exact installation-specific product config, selected
        // by the trusted native resolver, never a dev ID or arbitrary leaf.
        if !path.is_absolute()
            || path.file_name().and_then(|name| name.to_str()) != Some("app.svode.desktop")
            || path.components().any(|c| matches!(c, Component::ParentDir))
            || fs::canonicalize(path).map_err(|e| InstallError::io(path, e))? != path
        {
            return Err(config_changed());
        }
        let parent_path = path.parent().ok_or_else(config_changed)?;
        let parent = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(parent_path)
            .map_err(|e| InstallError::io(parent_path, e))?;
        safe_owned_parent(parent_path, &parent)?;
        let directory = open_child(&parent, b"app.svode.desktop", path, true)?;
        let result = Self {
            path: path.to_owned(),
            parent,
            directory,
        };
        result.observe()?;
        Ok(result)
    }

    pub(crate) fn observe(&self) -> Result<LegacyAppConfigPermissionObservation, InstallError> {
        let parent_path = self.path.parent().ok_or_else(config_changed)?;
        if fs::canonicalize(&self.path).map_err(|e| InstallError::io(&self.path, e))? != self.path {
            return Err(config_changed());
        }
        let parent = safe_owned_parent(parent_path, &self.parent)?;
        let directory = require_open(&self.path, &self.directory)?;
        if !directory.is_dir()
            || directory.dev() != parent.device
            || !app_config_mode(directory.mode())
        {
            return Err(config_changed());
        }
        require_plain_mode_filesystem(&self.path, &self.directory)?;
        no_acl(&self.path, &self.directory)?;
        let observed = LegacyAppConfigPermissionObservation {
            path: self.path.clone(),
            parent,
            directory: ObservedIdentity::from(&directory),
        };
        // Bind the path to both held physical descriptors again, without
        // traversing any child in the application's data directory.
        if safe_owned_parent(parent_path, &self.parent)? != observed.parent
            || ObservedIdentity::from(&require_open(&self.path, &self.directory)?)
                != observed.directory
            || fs::canonicalize(&self.path).map_err(|e| InstallError::io(&self.path, e))?
                != self.path
        {
            return Err(config_changed());
        }
        Ok(observed)
    }

    pub(crate) fn tighten(
        &self,
        before: &LegacyAppConfigPermissionObservation,
    ) -> Result<LegacyAppConfigPermissionObservation, InstallError> {
        if self.observe()? != *before {
            return Err(config_changed());
        }
        let mode = before.directory.mode & 0o7777;
        if mode == 0o775 {
            // fchmod on this exact verified open directory, not on a
            // pathname, its parent or any of its contents.
            self.directory
                .set_permissions(Permissions::from_mode(0o755))
                .map_err(|e| InstallError::io(&self.path, e))?;
        }
        // Repeat the durability barrier if a previous interruption left
        // a safe mode already visible. It is not an admission receipt.
        self.directory
            .sync_all()
            .map_err(|e| InstallError::io(&self.path, e))?;
        let revised = self.observe()?;
        let mut expected = before.clone();
        if mode == 0o775 {
            expected.directory.mode &= !0o020;
            expected.directory.changed = revised.directory.changed;
        }
        if revised != expected || revised.directory.mode & 0o022 != 0 {
            return Err(config_changed());
        }
        Ok(revised)
    }
}

/// One owner for the descriptor-only closure and exact pre/post verifier
/// result. Native receipt-bound and older prepared fixtures use the same
/// mode operation, neither grants operational ownership.
pub(crate) fn close_verified_app_config<T: PartialEq>(
    directory: &LegacyAppConfigDirectory,
    mut verify: impl FnMut(&LegacyAppConfigPermissionObservation) -> Result<T, InstallError>,
) -> Result<(), InstallError> {
    let before = directory.observe()?;
    let verified = verify(&before)?;
    let after = directory.tighten(&before)?;
    if verify(&after)? != verified {
        return Err(crate::legacy_transition::boot_observation_changed());
    }
    Ok(())
}

fn app_config_mode(mode: u32) -> bool {
    let mode = mode & 0o7777;
    // The actual demonstrated legacy mode is 0775. Refuse any other
    // writable/shared/special mode rather than broadening the repair.
    mode == 0o775 || mode & 0o7022 == 0
}

pub(crate) fn config_changed() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_CONFIG_UNVERIFIED",
        "The exact same-account legacy application configuration or safe parent is unknown or changed",
    )
}

fn safe_parent(root: &Path, transaction: &File) -> Result<ObservedIdentity, InstallError> {
    if !root.is_absolute() || root.file_name().and_then(|name| name.to_str()) != Some(".svode") {
        return Err(changed());
    }
    safe_owned_parent(root.parent().ok_or_else(changed)?, transaction)
}

fn safe_owned_parent(path: &Path, file: &File) -> Result<ObservedIdentity, InstallError> {
    let info = require_open(path, file)?;
    if !info.is_dir() || info.mode() & 0o022 != 0 {
        return Err(changed());
    }
    require_plain_mode_filesystem(path, file)?;
    no_acl(path, file)?;
    Ok(ObservedIdentity::from(&info))
}

pub(crate) fn open_child(
    parent: &File,
    leaf: &[u8],
    path: &Path,
    directory: bool,
) -> Result<File, InstallError> {
    let name = CString::new(leaf).map_err(|_| changed())?;
    let flags = libc::O_RDONLY
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | if directory { libc::O_DIRECTORY } else { 0 };
    crate::update::open_at(parent, &name, flags, 0).map_err(|e| InstallError::io(path, e))
}

fn entry_path(root: &Path, relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(relative)
    }
}

fn metadata(path: &Path) -> Result<Metadata, InstallError> {
    fs::symlink_metadata(path).map_err(|e| InstallError::io(path, e))
}

fn require_open(path: &Path, file: &File) -> Result<Metadata, InstallError> {
    let opened = require_same_open(path, file)?;
    if !observable_mode(&opened) {
        return Err(changed());
    }
    Ok(opened)
}

/// Physical no-follow descriptor/readback comparison, independent of the
/// caller's ownership policy. Existing legacy operations still impose
/// their exact same-account policy in require_open.
pub(crate) fn require_same_open(path: &Path, file: &File) -> Result<Metadata, InstallError> {
    let opened = file.metadata().map_err(|e| InstallError::io(path, e))?;
    let actual = metadata(path)?;
    if actual.is_symlink() || ObservedIdentity::from(&opened) != ObservedIdentity::from(&actual) {
        return Err(changed());
    }
    Ok(opened)
}

/// A successful POSIX ACL xattr query on a remote/emulated ACL filesystem
/// is not proof of its full permission model. Limit this explicit repair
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

#[cfg(target_os = "linux")]
pub(crate) fn no_link_acl(path: &Path) -> Result<(), InstallError> {
    let path_name = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| changed())?;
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
mod macos_acl {
    use std::ffi::c_void;
    use std::os::raw::{c_char, c_int};

    // Native SDK sys/acl.h; acl_get_*_np returns owned acl_t or NULL.
    pub(super) const ACL_TYPE_EXTENDED: c_int = 0x100;
    unsafe extern "C" {
        pub(super) fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
        pub(super) fn acl_get_link_np(path: *const c_char, kind: c_int) -> *mut c_void;
        pub(super) fn acl_free(acl: *mut c_void) -> c_int;
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn no_acl(path: &Path, file: &File) -> Result<(), InstallError> {
    // SAFETY: verified open descriptor; ACL_TYPE_EXTENDED is the native
    // read-only descriptor query for extended ACLs.
    let acl = unsafe { macos_acl::acl_get_fd_np(file.as_raw_fd(), macos_acl::ACL_TYPE_EXTENDED) };
    require_no_macos_acl(path, acl)
}

#[cfg(target_os = "macos")]
pub(crate) fn no_link_acl(path: &Path) -> Result<(), InstallError> {
    let name = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| changed())?;
    // SAFETY: valid C-string, native query does not follow the symlink.
    let acl = unsafe { macos_acl::acl_get_link_np(name.as_ptr(), macos_acl::ACL_TYPE_EXTENDED) };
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

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn no_link_acl(path: &Path) -> Result<(), InstallError> {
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
        "The exact same-account legacy stable namespace or its safe parent is unknown or changed",
    )
}
