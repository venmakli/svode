//! Retire the old stable installation namespace within the existing install
//! transaction. Moving a link-only generation preserves its manifest and
//! link targets, not the original bytes of the installed Desktop package.

use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::layout::{CURRENT, RUNTIMES, STANDALONE};
use crate::legacy_transition::{
    LauncherReplacement, LegacyRetiredInventory, StableRetirement, StableRetirementEntry,
};
use crate::{InstallError, LAUNCHER_BINARY, LAUNCHERS, Layout, RuntimeKind};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod selection;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use selection::SelectionObservation;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) use selection::{
    SelectionLocation, observe_selection, root_observation, select_stage, stage_selection,
};

const BACKUP: &str = ".legacy-retired";
pub(crate) const ORIGINAL_BINARIES: &[&str] =
    &["svode", "svode-mcp", "svode-lfs", "svode-launcher"];

/// Inspect the exact supported link-only stable layout. This does not infer
/// the pre-replacement installed package's content from its existing links.
pub(crate) fn inspect(
    layout: &Layout,
    binaries: &Path,
    candidate: Option<&str>,
) -> Result<StableRetirement, InstallError> {
    inspect_with_permissions(layout, binaries, candidate, NamespacePermissions::Strict)
}

fn inspect_with_permissions(
    layout: &Layout,
    binaries: &Path,
    candidate: Option<&str>,
    permissions: NamespacePermissions,
) -> Result<StableRetirement, InstallError> {
    let paths = recognize(layout, binaries, candidate, permissions)?;
    let root = layout.root();
    let entries = paths
        .into_iter()
        .map(|path| {
            let digest = fingerprint_with_permissions(
                &root.join(&path),
                permissions == NamespacePermissions::Strict,
                permissions,
            )?;
            Ok(StableRetirementEntry { path, digest })
        })
        .collect::<Result<Vec<_>, InstallError>>()?;
    let result = StableRetirement { entries };
    result.validate()?;
    Ok(result)
}

/// Read-only exact strict old plan for the stored native receipt guard.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn inspect_receipted(
    layout: &Layout,
    binaries: &Path,
    candidate: Option<&str>,
) -> Result<StableRetirement, InstallError> {
    inspect_with_permissions(
        layout,
        binaries,
        candidate,
        NamespacePermissions::ReceiptStrict,
    )
}

/// The same structural legacy recognition used by strict retirement, but
/// with a conservative observation-only permission policy. This path never
/// grants ownership or admits a retirement; an optional pending entry
/// is allowed only by a caller holding the exact validated journal.
pub(crate) fn recognize_for_permission_preflight(
    layout: &Layout,
    binaries: &Path,
    has_exact_pending: bool,
) -> Result<Vec<PathBuf>, InstallError> {
    recognize(
        layout,
        binaries,
        None,
        NamespacePermissions::LegacyObservation { has_exact_pending },
    )
}

/// Predict the exact strict inventory after only the sanctioned removal of
/// group write. This uses the same tree fingerprint as actual retirement,
/// but is an observation, not a retirement proof or a mode change.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn projected_inventory(
    layout: &Layout,
    binaries: &Path,
    has_exact_pending: bool,
) -> Result<LegacyRetiredInventory, InstallError> {
    inventory(&inspect_with_permissions(
        layout,
        binaries,
        None,
        NamespacePermissions::LegacyObservation { has_exact_pending },
    )?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NamespacePermissions {
    Strict,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    ReceiptStrict,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    ReceiptContinuity,
    LegacyObservation {
        has_exact_pending: bool,
    },
}

impl NamespacePermissions {
    fn accepts(self, metadata: &Metadata) -> bool {
        match self {
            Self::Strict => owned(metadata),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Self::ReceiptStrict | Self::ReceiptContinuity => owned(metadata),
            Self::LegacyObservation { .. } => crate::legacy_permissions::observable_mode(metadata),
        }
    }
}

fn recognize(
    layout: &Layout,
    binaries: &Path,
    candidate: Option<&str>,
    permissions: NamespacePermissions,
) -> Result<Vec<PathBuf>, InstallError> {
    let root = layout.root();
    absent(&root.join(BACKUP))?;
    let active = selected(layout, CURRENT)?;
    let standby = selected_if_present(layout, STANDALONE)?;
    if standby.as_ref() == Some(&active) {
        return Err(changed());
    }
    inspect_runtime(layout, &active, Some(binaries), permissions)?;
    if let Some(standby) = &standby {
        inspect_runtime(layout, standby, None, permissions)?;
    }

    let mut runtime_names = vec![active.as_str()];
    if let Some(standby) = &standby {
        runtime_names.push(standby);
    }
    if let Some(candidate) = candidate {
        runtime_names.push(candidate);
    }
    exact_children_with_permissions(&root.join(RUNTIMES), &runtime_names, permissions)?;

    exact_children_with_permissions(&root.join("bin"), &LAUNCHERS, permissions)?;
    for launcher in LAUNCHERS {
        let path = layout.launcher(launcher);
        if !permissions.accepts(&metadata(&path)?) || !crate::layout::is_owned_executable(&path) {
            return Err(changed());
        }
    }

    if let NamespacePermissions::LegacyObservation { has_exact_pending } = permissions {
        let mut names = vec!["bin", CURRENT, RUNTIMES];
        if standby.is_some() {
            names.push(STANDALONE);
        }
        if has_exact_pending {
            names.push(crate::update::PENDING);
        }
        exact_children_with_permissions(root, &names, permissions)?;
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

    Ok(paths)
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

/// Exact possible process-image locations from a recognized old stable
/// plan, including its original aliases and (only for later recorded
/// progress) the retained destinations and prepared candidate. Existence
/// here is not a claim about whether a process has drained.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn known_source_paths(
    root: &Path,
    paths: &[PathBuf],
    candidate: Option<&str>,
    replacement: Option<&LauncherReplacement>,
) -> Result<Vec<PathBuf>, InstallError> {
    let mut locations = std::collections::BTreeSet::new();
    for path in paths {
        let backup_name = StableRetirementEntry {
            path: path.clone(),
            digest: String::new(),
        }
        .backup_name()?;
        for prefix in std::iter::once(root.join(path)).chain(
            candidate
                .is_some()
                .then(|| root.join(BACKUP).join(backup_name)),
        ) {
            if path == Path::new("bin") {
                for name in LAUNCHERS {
                    locations.insert(prefix.join(name));
                }
            } else {
                for name in ORIGINAL_BINARIES {
                    locations.insert(prefix.join("bin").join(name));
                }
            }
        }
    }
    if let Some(candidate) = candidate {
        let prefix = root.join(RUNTIMES).join(candidate).join("bin");
        for name in crate::RUNTIME_BINARIES
            .into_iter()
            .chain([crate::LEGACY_SERVER_BINARY])
        {
            locations.insert(prefix.join(name));
        }
    }
    if let Some(replacement) = replacement {
        replacement.validate()?;
        for name in LAUNCHERS {
            locations.insert(root.join(&replacement.stage).join(name));
        }
    }
    Ok(locations.into_iter().collect())
}

/// Stage the existing verified candidate launcher as a new pair without
/// replacing any installed path. The resulting directory identity is bound
/// in the same journal before it can be exchanged with the stable pair.
pub(crate) fn stage_launchers(
    layout: &Layout,
    root_lease: &File,
    candidate: &str,
) -> Result<LauncherReplacement, InstallError> {
    let root = layout.root();
    require_directory(root, root_lease)?;
    let content = read_launcher(
        &layout
            .runtime_dir(candidate)
            .join("bin")
            .join(LAUNCHER_BINARY),
    )?;
    let name = format!(".legacy-launchers-{}", crate::layout::unique());
    let stage = root.join(&name);
    let name_c = CString::new(name.as_bytes()).map_err(|_| changed())?;
    // SAFETY: one unique leaf, relative to the already leased root.
    if unsafe { libc::mkdirat(root_lease.as_raw_fd(), name_c.as_ptr(), 0o755) } != 0 {
        return Err(InstallError::io(&stage, std::io::Error::last_os_error()));
    }
    require_directory(root, root_lease)?;
    let dir = open_directory(&stage)?;
    for launcher in LAUNCHERS {
        let path = stage.join(launcher);
        let launcher = CString::new(launcher).expect("constant");
        let mut file = crate::update::open_at(
            &dir,
            &launcher,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
            0o755,
        )
        .map_err(|e| InstallError::io(&path, e))?;
        file.write_all(&content)
            .map_err(|e| InstallError::io(&path, e))?;
        file.set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|e| InstallError::io(&path, e))?;
        file.sync_all().map_err(|e| InstallError::io(&path, e))?;
    }
    require_directory(&stage, &dir)?;
    let replacement = LauncherReplacement {
        stage: name,
        launcher_sha256: format!("{:x}", Sha256::digest(&content)),
        directory_sha256: fingerprint(&stage, true)?,
    };
    replacement.validate()?;
    verify_new_pair(&stage, &replacement)?;
    require_directory(root, root_lease)?;
    require_directory(&stage, &dir)?;
    root_lease
        .sync_all()
        .map_err(|e| InstallError::io(root, e))?;
    Ok(replacement)
}

pub(crate) fn verify_candidate_launcher(
    layout: &Layout,
    candidate: &str,
    replacement: &LauncherReplacement,
) -> Result<(), InstallError> {
    let path = layout
        .runtime_dir(candidate)
        .join("bin")
        .join(LAUNCHER_BINARY);
    if format!("{:x}", Sha256::digest(read_launcher(&path)?)) != replacement.launcher_sha256 {
        return Err(changed());
    }
    Ok(())
}

fn read_launcher(path: &Path) -> Result<Vec<u8>, InstallError> {
    let before = metadata(path)?;
    if !before.is_file() || !owned(&before) || before.nlink() != 1 || before.mode() & 0o111 == 0 {
        return Err(changed());
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| InstallError::io(path, e))?;
    if !unchanged(
        &before,
        &file.metadata().map_err(|e| InstallError::io(path, e))?,
    ) {
        return Err(changed());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| InstallError::io(path, e))?;
    if !unchanged(
        &before,
        &file.metadata().map_err(|e| InstallError::io(path, e))?,
    ) || !unchanged(&before, &metadata(path)?)
    {
        return Err(changed());
    }
    Ok(bytes)
}

fn verify_new_pair(path: &Path, replacement: &LauncherReplacement) -> Result<(), InstallError> {
    exact_children(path, &LAUNCHERS)?;
    for launcher in LAUNCHERS {
        if format!("{:x}", Sha256::digest(read_launcher(&path.join(launcher))?))
            != replacement.launcher_sha256
        {
            return Err(changed());
        }
    }
    if fingerprint(path, false)? != replacement.directory_sha256 {
        return Err(changed());
    }
    Ok(())
}

/// Historical lineage tolerates a legitimately changed ordinary current
/// generation, but never an unrecognized stable launcher or missing old
/// retirement inventory. No initial root timestamp enters this check.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn verify_historical_namespace(
    layout: &Layout,
    plan: &StableRetirement,
    root_descriptor: &File,
    launcher_sources: &[&crate::layout::Runtime],
    staged: Option<&crate::layout::StagedStableLeaf<'_>>,
) -> Result<(String, HistoricalLauncherCut), InstallError> {
    plan.validate()?;
    let root = layout.root();
    let backup = root.join(BACKUP);
    let directory = open_directory(&backup)?;
    let before = metadata(&backup)?;
    if before.mode() & 0o077 != 0 || before.dev() != metadata(root)?.dev() {
        return Err(changed());
    }
    crate::require_plain_unix_descriptor_permissions(&backup, &directory)?;
    let retired_cut = historical_tree_fingerprint(&backup)?;
    let names = plan
        .entries
        .iter()
        .map(|entry| entry.backup_name())
        .collect::<Result<Vec<_>, _>>()?;
    let name_refs = names.iter().map(String::as_str).collect::<Vec<_>>();
    exact_children(&backup, &name_refs)?;
    for (entry, name) in plan.entries.iter().zip(names) {
        if fingerprint_with_permissions(
            &backup.join(name),
            false,
            NamespacePermissions::ReceiptStrict,
        )? != entry.digest
        {
            return Err(changed());
        }
    }
    require_directory(&backup, &directory)?;
    if !unchanged(&before, &metadata(&backup)?) {
        return Err(changed());
    }
    let launcher_cut =
        verify_historical_launcher_pair(layout, root_descriptor, launcher_sources, staged)?;
    if historical_tree_fingerprint(&backup)? != retired_cut {
        return Err(changed());
    }
    Ok((retired_cut, launcher_cut))
}

/// Exact stable launcher observation separates the containing directory and
/// the two leaves, so the same owner can verify a one-leaf publication delta.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(PartialEq, Eq)]
pub(crate) struct HistoricalLauncherCut {
    pub(crate) directory: crate::ObservedIdentity,
    pub(crate) leaves: std::collections::BTreeMap<String, (crate::ObservedIdentity, String)>,
}

/// Verify both stable launcher leaves against the exact allowed immutable
/// image(s) using the same native namespace observer. A private staged leaf
/// is accepted only when the actual writer holds and verifies its descriptor.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn verify_historical_launcher_pair(
    layout: &Layout,
    root_descriptor: &File,
    launcher_sources: &[&crate::layout::Runtime],
    staged: Option<&crate::layout::StagedStableLeaf<'_>>,
) -> Result<HistoricalLauncherCut, InstallError> {
    let root = layout.root();
    let bin = root.join("bin");
    let dir = crate::update::open_at(
        root_descriptor,
        c"bin",
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )
    .map_err(|e| InstallError::io(&bin, e))?;
    let before = crate::legacy_permissions::require_same_open(&bin, &dir)?;
    if !before.is_dir() || !owned(&before) || before.dev() != metadata(root)?.dev() {
        return Err(changed());
    }
    crate::require_plain_unix_descriptor_permissions(&bin, &dir)?;
    let directory = crate::ObservedIdentity::from(&before);
    let mut expected = LAUNCHERS
        .into_iter()
        .map(str::as_bytes)
        .collect::<std::collections::HashSet<_>>();
    if let Some(staged) = staged {
        if !matches!(
            staged.contents(),
            crate::layout::StableLeafContents::Launcher(_)
        ) || staged.directory_path() != bin
            || crate::ObservedIdentity::from(&crate::legacy_permissions::require_same_open(
                &bin,
                staged.directory(),
            )?) != directory
            || !expected.insert(staged.temporary().to_bytes())
        {
            return Err(changed());
        }
        staged.observe_temporary()?;
    }
    crate::candidate_tree::visit_directory_names(&dir, expected.len(), |name| {
        if !expected.remove(name.to_bytes()) {
            return Err(changed());
        }
        Ok(())
    })
    .map_err(|_| changed())?;
    if !expected.is_empty() {
        return Err(changed());
    }
    let launchers = launcher_sources
        .iter()
        .map(|runtime| read_launcher(&runtime.binary(LAUNCHER_BINARY)))
        .collect::<Result<Vec<_>, _>>()?;
    let mut leaves = std::collections::BTreeMap::new();
    for name in LAUNCHERS {
        let path = bin.join(name);
        let identity = crate::ObservedIdentity::from(&metadata(&path)?);
        let physical = historical_tree_fingerprint(&path)?;
        if !launchers.contains(&read_launcher(&path)?)
            || crate::ObservedIdentity::from(&metadata(&path)?) != identity
            || historical_tree_fingerprint(&path)? != physical
        {
            return Err(changed());
        }
        leaves.insert(name.to_owned(), (identity, physical));
    }
    if let Some(staged) = staged {
        staged.observe_temporary()?;
    }
    if crate::ObservedIdentity::from(&crate::legacy_permissions::require_same_open(&bin, &dir)?)
        != directory
    {
        return Err(changed());
    }
    Ok(HistoricalLauncherCut { directory, leaves })
}

/// Current private tree observation, not a comparison with the original
/// B1 generation or an old root timestamp. Keep the native permissions
/// and identity policy of the original receipt-bound tree owner.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn historical_tree_fingerprint(path: &Path) -> Result<String, InstallError> {
    fingerprint_with_permissions(path, false, NamespacePermissions::ReceiptContinuity)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LauncherPlacement {
    Prepared,
    Exchanged,
    Retired,
}

fn launcher_placement(
    root: &Path,
    backup: &Path,
    original: &StableRetirementEntry,
    replacement: &LauncherReplacement,
) -> Result<LauncherPlacement, InstallError> {
    replacement.validate()?;
    let stable = root.join("bin");
    let stage = root.join(&replacement.stage);
    let retained = backup.join("bin");
    let stable_digest = fingerprint(&stable, false)?;
    if stable_digest == original.digest {
        absent(&retained)?;
        verify_new_pair(&stage, replacement)?;
        return Ok(LauncherPlacement::Prepared);
    }
    if stable_digest != replacement.directory_sha256 {
        return Err(changed());
    }
    verify_new_pair(&stable, replacement)?;
    if exists(&stage)? {
        absent(&retained)?;
        if fingerprint(&stage, false)? != original.digest {
            return Err(changed());
        }
        Ok(LauncherPlacement::Exchanged)
    } else {
        if fingerprint(&retained, false)? != original.digest {
            return Err(changed());
        }
        Ok(LauncherPlacement::Retired)
    }
}

/// One atomic directory exchange retains both stable addresses and both
/// original copies. The old directory is then moved into nonselectable
/// rollback storage; interruptions at either boundary reconcile by exact
/// old/new physical fingerprints, never by guessing based on path presence.
fn retire_launchers(
    root: &Path,
    root_lease: &File,
    backup: &File,
    original: &StableRetirementEntry,
    replacement: &LauncherReplacement,
    verify_source: &mut impl FnMut() -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let retained = root.join(BACKUP);
    let bin = CString::new("bin").expect("constant");
    let stage = CString::new(replacement.stage.as_bytes()).map_err(|_| changed())?;
    require_directory(root, root_lease)?;
    require_directory(&retained, backup)?;
    let placement = launcher_placement(root, &retained, original, replacement)?;
    if placement == LauncherPlacement::Prepared {
        rename_exchange(root_lease, &bin, &stage)
            .map_err(|e| InstallError::io(&root.join("bin"), e))?;
        root_lease
            .sync_all()
            .map_err(|e| InstallError::io(root, e))?;
    }
    // If a crash or newly observed live source interrupts here, the stable
    // pair is already guard-aware, and the original still has its exact
    // protected identity at the bound staging location.
    verify_source()?;
    require_directory(root, root_lease)?;
    require_directory(&retained, backup)?;
    match launcher_placement(root, &retained, original, replacement)? {
        LauncherPlacement::Prepared => return Err(changed()),
        LauncherPlacement::Exchanged => {
            rename_exclusive(root_lease, &stage, backup, &bin)
                .map_err(|e| InstallError::io(&retained.join("bin"), e))?;
            root_lease
                .sync_all()
                .map_err(|e| InstallError::io(root, e))?;
            backup
                .sync_all()
                .map_err(|e| InstallError::io(&retained, e))?;
        }
        LauncherPlacement::Retired => {}
    }
    if launcher_placement(root, &retained, original, replacement)? != LauncherPlacement::Retired {
        return Err(changed());
    }
    require_directory(root, root_lease)?;
    require_directory(&retained, backup)
}

/// Resume only the recorded exact plan. Validate every location before
/// moving anything, so an interrupted transaction cannot adopt an unknown
/// target or discard a reappeared original.
pub(crate) fn retire(
    layout: &Layout,
    root_lease: &File,
    plan: &StableRetirement,
    replacement: &LauncherReplacement,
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
    verify_locations(layout, plan, replacement, candidate, false)?;

    for entry in &plan.entries {
        verify_source()?;
        require_directory(&root.join(RUNTIMES), &runtimes)?;
        require_directory(&path, &backup)?;
        require_directory(root, root_lease)?;
        if entry.path == Path::new("bin") {
            retire_launchers(root, root_lease, &backup, entry, replacement, verify_source)?;
            continue;
        }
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
    verify_locations(layout, plan, replacement, candidate, true)?;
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
    replacement: &LauncherReplacement,
    candidate: &str,
    retired_only: bool,
) -> Result<(), InstallError> {
    observe_locations(
        layout,
        plan,
        replacement,
        candidate,
        retired_only,
        NamespacePermissions::Strict,
        false,
        false,
    )
    .map(|_| ())
}

fn observe_locations(
    layout: &Layout,
    plan: &StableRetirement,
    replacement: &LauncherReplacement,
    candidate: &str,
    retired_only: bool,
    permissions: NamespacePermissions,
    allow_uncreated_backup: bool,
    selected_current: bool,
) -> Result<Vec<PathBuf>, InstallError> {
    plan.validate()?;
    let root = layout.root();
    let backup = root.join(BACKUP);
    let has_backup = exists(&backup)?;
    if has_backup {
        let _directory = open_directory(&backup)?;
        if metadata(&backup)?.mode() & 0o077 != 0 {
            return Err(changed());
        }
    } else if retired_only || !allow_uncreated_backup {
        return Err(changed());
    }
    let mut placements = Vec::new();
    if has_backup {
        placements.push(PathBuf::from(BACKUP));
    }
    let mut runtime_names = vec![candidate.to_owned()];
    let mut backup_names = Vec::new();
    for entry in &plan.entries {
        if entry.path == Path::new("bin") {
            let placement = launcher_placement(root, &backup, entry, replacement)?;
            if retired_only && placement != LauncherPlacement::Retired {
                return Err(changed());
            }
            let old = match placement {
                LauncherPlacement::Prepared => root.join("bin"),
                LauncherPlacement::Exchanged => root.join(&replacement.stage),
                LauncherPlacement::Retired => root.join(BACKUP).join("bin"),
            };
            let new = if placement == LauncherPlacement::Prepared {
                root.join(&replacement.stage)
            } else {
                root.join("bin")
            };
            if fingerprint_with_permissions(&old, false, permissions)? != entry.digest
                || fingerprint_with_permissions(&new, false, permissions)?
                    != replacement.directory_sha256
            {
                return Err(changed());
            }
            // Preserve the identity of which side currently occupies each
            // directory, not merely which directory names exist.
            placements.push(old.strip_prefix(root).map_err(|_| changed())?.to_owned());
            placements.push(new.strip_prefix(root).map_err(|_| changed())?.to_owned());
            if placement == LauncherPlacement::Retired {
                backup_names.push(entry.backup_name()?);
            }
            continue;
        }
        let source = root.join(&entry.path);
        let target = backup.join(entry.backup_name()?);
        // Only the already independently observed bound candidate at
        // current may coexist with the retained original current alias.
        let present = !(selected_current && entry.path == Path::new(CURRENT)) && exists(&source)?;
        let moved = exists(&target)?;
        if present == moved || (retired_only && present) {
            return Err(changed());
        }
        let actual = if present { &source } else { &target };
        if fingerprint_with_permissions(actual, false, permissions)? != entry.digest {
            return Err(changed());
        }
        placements.push(actual.strip_prefix(root).map_err(|_| changed())?.to_owned());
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
    if has_backup {
        exact_children(&backup, &names)?;
    } else if !names.is_empty() {
        return Err(changed());
    }
    let names = runtime_names.iter().map(String::as_str).collect::<Vec<_>>();
    exact_children(&root.join(RUNTIMES), &names)?;
    Ok(placements)
}

/// Exact allowed receipted topology at a single observation. An uncreated
/// rollback directory is legal only before the first retirement move.
/// Comparing snapshots around the native callback also refuses movement
/// between two otherwise valid partial placements.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReceiptTopologyObservation {
    placements: Vec<PathBuf>,
    parents: Vec<(u64, u64, u32, u32, u32)>,
    candidate_physical: Option<String>,
    // Separate final-boundary evidence; the retirement plan hash must keep
    // excluding ctime so its authorized renames can still reconcile.
    continuity_sha256: Option<String>,
    unchanged_subtrees_sha256: Option<String>,
    root_metadata: Option<crate::ObservedIdentity>,
    selection: Option<SelectionObservation>,
    journal_slot: crate::update::JournalSlot,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ReceiptTopologyObservation {
    pub(crate) fn require_only_selection_change(
        &self,
        after: &Self,
        before_location: Option<SelectionLocation>,
        after_location: SelectionLocation,
    ) -> Result<(), InstallError> {
        if self.journal_slot != after.journal_slot
            || self.placements != after.placements
            || self.parents != after.parents
            || self.candidate_physical != after.candidate_physical
            || self.unchanged_subtrees_sha256.is_none()
            || self.unchanged_subtrees_sha256 != after.unchanged_subtrees_sha256
            // APFS directory link counts include non-directory entries.
            // Creating the pre-B0 stage may increase that count; moving
            // its name between two leaves in the same root must not.
            || before_location.is_some() && self.root_metadata.as_ref().map(|root| root.links)
                != after.root_metadata.as_ref().map(|root| root.links)
            || self.selection_location() != before_location
            || after.selection_location() != Some(after_location)
        {
            return Err(changed());
        }
        Ok(())
    }

    /// The only permitted completion topology change is the journal leaf.
    /// Current (including its actual ctime), all unchanged subtrees, and
    /// physical root metadata except native rename timestamps stay exact.
    pub(crate) fn require_only_completion_change(&self, after: &Self) -> Result<(), InstallError> {
        use crate::update::JournalSlot;
        let (before_root, before_selection) = self.selection_snapshot()?;
        let (after_root, after_selection) = after.selection_snapshot()?;
        let mut expected_root = before_root.clone();
        expected_root.modified = after_root.modified;
        expected_root.changed = after_root.changed;
        if self.journal_slot != JournalSlot::Pending
            || after.journal_slot != JournalSlot::Completed
            || self.placements != after.placements
            || self.parents != after.parents
            || self.candidate_physical != after.candidate_physical
            || self.unchanged_subtrees_sha256.is_none()
            || self.unchanged_subtrees_sha256 != after.unchanged_subtrees_sha256
            || before_selection.location != SelectionLocation::Current
            || before_selection != after_selection
            || expected_root != *after_root
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn selection_location(&self) -> Option<SelectionLocation> {
        self.selection.as_ref().map(|observed| observed.location)
    }

    pub(crate) fn selection_snapshot(
        &self,
    ) -> Result<(&crate::ObservedIdentity, &SelectionObservation), InstallError> {
        Ok((
            self.root_metadata.as_ref().ok_or_else(changed)?,
            self.selection.as_ref().ok_or_else(changed)?,
        ))
    }

    pub(crate) fn continuity_sha256(&self) -> Option<&str> {
        self.continuity_sha256.as_deref()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn observe_receipted_topology(
    layout: &Layout,
    plan: &StableRetirement,
    replacement: Option<&LauncherReplacement>,
    candidate: Option<&str>,
    retired_only: bool,
    selection: Option<&crate::legacy_transition::LegacySelectionStage>,
    journal_slot: crate::update::JournalSlot,
) -> Result<ReceiptTopologyObservation, InstallError> {
    let root = layout.root();
    let selected = selection
        .map(|stage| {
            if !retired_only {
                return Err(changed());
            }
            observe_selection(layout, stage, candidate.ok_or_else(changed)?)
        })
        .transpose()?;
    let selection_location = selected.as_ref().map(|observed| observed.location);
    if journal_slot == crate::update::JournalSlot::Completed
        && selection_location != Some(SelectionLocation::Current)
    {
        return Err(changed());
    }
    let placements = match (replacement, candidate) {
        (Some(replacement), Some(candidate)) => observe_locations(
            layout,
            plan,
            replacement,
            candidate,
            retired_only,
            NamespacePermissions::ReceiptStrict,
            true,
            selection_location == Some(SelectionLocation::Current),
        )?,
        (None, _) if !retired_only => plan
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .collect(),
        _ => return Err(changed()),
    };
    let mut expected_root = std::collections::BTreeSet::from([
        RUNTIMES.to_owned(),
        "bin".to_owned(),
        journal_slot.leaf().to_owned(),
    ]);
    for placement in &placements {
        let first = placement
            .iter()
            .next()
            .and_then(|name| name.to_str())
            .ok_or_else(changed)?;
        expected_root.insert(first.to_owned());
    }
    let selection_leaf = match (selection, selection_location) {
        (Some(stage), Some(SelectionLocation::Staged)) => Some(stage.leaf.as_str()),
        (Some(_), Some(SelectionLocation::Current)) => Some(CURRENT),
        (None, None) => None,
        _ => return Err(changed()),
    };
    if let Some(leaf) = selection_leaf {
        expected_root.insert(leaf.to_owned());
    }
    let names: Vec<_> = expected_root.iter().map(String::as_str).collect();
    exact_children(root, &names)?;
    let mut parents = Vec::new();
    for path in [root.to_owned(), root.join(RUNTIMES)]
        .into_iter()
        .chain(expected_root.contains(BACKUP).then(|| root.join(BACKUP)))
    {
        let opened = open_directory(&path)?;
        crate::require_plain_unix_descriptor_permissions(&path, &opened)?;
        let meta = opened.metadata().map_err(|e| InstallError::io(&path, e))?;
        if meta.dev() != metadata(root)?.dev() {
            return Err(changed());
        }
        require_directory(&path, &opened)?;
        parents.push(identity(&meta));
    }
    let candidate_physical = candidate
        .map(|id| {
            let path = layout.runtime_dir(id);
            if metadata(&path)?.dev() != metadata(root)?.dev() {
                return Err(changed());
            }
            fingerprint_with_permissions(&path, false, NamespacePermissions::ReceiptStrict)
        })
        .transpose()?;
    let (continuity_sha256, unchanged_subtrees_sha256, root_metadata) = if retired_only {
        let (continuity, subtrees, metadata) =
            post_retirement_fingerprint(root, &names, selection_leaf, journal_slot)?;
        (Some(continuity), Some(subtrees), Some(metadata))
    } else {
        (None, None, None)
    };
    if let (Some(stage), Some(observation)) = (selection, selected.as_ref())
        && observe_selection(layout, stage, candidate.ok_or_else(changed)?)? != *observation
    {
        return Err(changed());
    }
    Ok(ReceiptTopologyObservation {
        placements,
        parents,
        candidate_physical,
        continuity_sha256,
        unchanged_subtrees_sha256,
        root_metadata,
        selection: selected,
        journal_slot,
    })
}

/// After all stable moves, only the exact guarded bin, retained rollback
/// and unselected candidate trees may remain. Hash their full physical
/// metadata/content including native ctime, and the root's own metadata
/// and exact names. The one journal slot is not traversed here: its exact
/// bytes and fixed physical identity are bound by the seal owner.
/// Never scan the account home or unrelated shared package directories.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn post_retirement_fingerprint(
    root: &Path,
    names: &[&str],
    selection_leaf: Option<&str>,
    journal_slot: crate::update::JournalSlot,
) -> Result<(String, String, crate::ObservedIdentity), InstallError> {
    let expected = [".legacy-retired", "bin", journal_slot.leaf(), RUNTIMES];
    if names.len() != expected.len() + usize::from(selection_leaf.is_some())
        || expected.iter().any(|entry| !names.contains(entry))
        || selection_leaf.is_some_and(|leaf| !names.contains(&leaf) || expected.contains(&leaf))
    {
        return Err(changed());
    }
    let opened = open_directory(root)?;
    crate::require_plain_unix_descriptor_permissions(root, &opened)?;
    let before = metadata(root)?;
    if !unchanged(
        &before,
        &opened.metadata().map_err(|e| InstallError::io(root, e))?,
    ) {
        return Err(changed());
    }
    let mut digest = Sha256::new();
    field(
        &mut digest,
        if selection_leaf.is_some() {
            b"app.svode.legacy.post-retirement-topology.v2"
        } else {
            b"app.svode.legacy.post-retirement-topology.v1"
        },
    );
    field(&mut digest, root.as_os_str().as_encoded_bytes());
    for bytes in [
        before.dev().to_le_bytes(),
        before.ino().to_le_bytes(),
        before.nlink().to_le_bytes(),
        before.size().to_le_bytes(),
    ] {
        field(&mut digest, &bytes);
    }
    for bytes in [
        before.uid().to_le_bytes(),
        before.gid().to_le_bytes(),
        before.mode().to_le_bytes(),
    ] {
        field(&mut digest, &bytes);
    }
    for bytes in [
        before.mtime().to_le_bytes(),
        before.mtime_nsec().to_le_bytes(),
        before.ctime().to_le_bytes(),
        before.ctime_nsec().to_le_bytes(),
    ] {
        field(&mut digest, &bytes);
    }
    let mut subtrees = Sha256::new();
    field(&mut subtrees, b"app.svode.legacy.retired-subtrees.v1");
    exact_children(root, names)?;
    for name in names {
        field(&mut digest, name.as_bytes());
        if *name == journal_slot.leaf() {
            continue;
        }
        if selection_leaf.is_none() || Some(*name) == selection_leaf {
            hash_tree(
                &root.join(name),
                Path::new(name),
                &mut digest,
                false,
                NamespacePermissions::ReceiptContinuity,
            )?;
        }
        if Some(*name) != selection_leaf {
            hash_tree(
                &root.join(name),
                Path::new(name),
                &mut subtrees,
                false,
                NamespacePermissions::ReceiptContinuity,
            )?;
        }
    }
    let subtrees = format!("{:x}", subtrees.finalize());
    if selection_leaf.is_some() {
        field(&mut digest, subtrees.as_bytes());
    }
    exact_children(root, names)?;
    require_directory(root, &opened)?;
    crate::require_plain_unix_descriptor_permissions(root, &opened)?;
    if !unchanged(
        &before,
        &opened.metadata().map_err(|e| InstallError::io(root, e))?,
    ) || !unchanged(&before, &metadata(root)?)
    {
        return Err(changed());
    }
    Ok((
        format!("{:x}", digest.finalize()),
        subtrees,
        crate::ObservedIdentity::from(&before),
    ))
}

fn inspect_runtime(
    layout: &Layout,
    id: &str,
    binaries: Option<&Path>,
    permissions: NamespacePermissions,
) -> Result<(), InstallError> {
    let dir = layout.runtime_dir(id);
    exact_children_with_permissions(&dir, &["bin", "plugins", "runtime.json"], permissions)?;
    exact_children_with_permissions(&dir.join("bin"), ORIGINAL_BINARIES, permissions)?;
    exact_children_with_permissions(&dir.join("plugins"), &["svode"], permissions)?;
    let payload = dir.join(crate::PAYLOAD);
    open_directory_with_permissions(&payload, permissions)?;
    open_directory_with_permissions(&payload.join(".claude-plugin"), permissions)?;
    if !metadata(&dir.join("runtime.json"))?.is_file() {
        return Err(changed());
    }
    let runtime = layout.read_runtime_record(dir.clone())?;
    if runtime.image_sha256.is_some()
        || runtime.record.legacy_lineage_sha256.is_some()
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
    exact_children_with_permissions(path, expected, NamespacePermissions::Strict)
}

fn exact_children_with_permissions(
    path: &Path,
    expected: &[&str],
    permissions: NamespacePermissions,
) -> Result<(), InstallError> {
    let directory = open_directory_with_permissions(path, permissions)?;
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
    require_directory_with_permissions(path, &directory, permissions)
}

fn open_directory(path: &Path) -> Result<File, InstallError> {
    open_directory_with_permissions(path, NamespacePermissions::Strict)
}

fn open_directory_with_permissions(
    path: &Path,
    permissions: NamespacePermissions,
) -> Result<File, InstallError> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| InstallError::io(path, e))?;
    require_directory_with_permissions(path, &dir, permissions)?;
    Ok(dir)
}

fn require_directory(path: &Path, file: &File) -> Result<(), InstallError> {
    require_directory_with_permissions(path, file, NamespacePermissions::Strict)
}

fn require_directory_with_permissions(
    path: &Path,
    file: &File,
    permissions: NamespacePermissions,
) -> Result<(), InstallError> {
    let before = metadata(path)?;
    let opened = file.metadata().map_err(|e| InstallError::io(path, e))?;
    if !before.is_dir() || !permissions.accepts(&before) || identity(&before) != identity(&opened) {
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
    fingerprint_with_permissions(path, sync, NamespacePermissions::Strict)
}

fn fingerprint_with_permissions(
    path: &Path,
    sync: bool,
    permissions: NamespacePermissions,
) -> Result<String, InstallError> {
    let mut hash = Sha256::new();
    hash_tree(path, Path::new(""), &mut hash, sync, permissions)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn hash_tree(
    path: &Path,
    name: &Path,
    hash: &mut Sha256,
    sync: bool,
    permissions: NamespacePermissions,
) -> Result<(), InstallError> {
    let before = metadata(path)?;
    if !permissions.accepts(&before) {
        return Err(changed());
    }
    field(hash, name.as_os_str().as_encoded_bytes());
    field(hash, &before.dev().to_le_bytes());
    field(hash, &before.ino().to_le_bytes());
    field(hash, &before.uid().to_le_bytes());
    field(hash, &before.gid().to_le_bytes());
    let mode = match permissions {
        NamespacePermissions::LegacyObservation { .. } if !before.is_symlink() => {
            before.mode() & !0o020
        }
        _ => before.mode(),
    };
    field(hash, &mode.to_le_bytes());
    // Renaming updates the entry's ctime, not its mtime. Include mtime
    // and link count to distinguish a recreated entry even if an inode was
    // recycled after unlinking it.
    field(hash, &before.mtime().to_le_bytes());
    field(hash, &before.mtime_nsec().to_le_bytes());
    field(hash, &before.nlink().to_le_bytes());
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if permissions == NamespacePermissions::ReceiptContinuity {
        field(hash, &before.size().to_le_bytes());
        field(hash, &before.ctime().to_le_bytes());
        field(hash, &before.ctime_nsec().to_le_bytes());
    }
    if before.is_symlink() {
        if before.nlink() != 1 {
            return Err(changed());
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if matches!(
            permissions,
            NamespacePermissions::ReceiptStrict | NamespacePermissions::ReceiptContinuity
        ) {
            crate::legacy_permissions::no_link_acl(path)?;
        }
        let target = fs::read_link(path).map_err(|e| InstallError::io(path, e))?;
        field(hash, target.as_os_str().as_encoded_bytes());
    } else {
        let mut file = if before.is_dir() {
            open_directory_with_permissions(path, permissions)?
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
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if matches!(
            permissions,
            NamespacePermissions::ReceiptStrict | NamespacePermissions::ReceiptContinuity
        ) {
            crate::require_plain_unix_descriptor_permissions(path, &file)?;
        }
        if before.is_dir() {
            let mut children = fs::read_dir(path)
                .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
                .map_err(|e| InstallError::io(path, e))?;
            children.sort_by_key(|child| child.file_name());
            for child in children {
                hash_tree(
                    &child.path(),
                    &name.join(child.file_name()),
                    hash,
                    sync,
                    permissions,
                )?;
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

pub(crate) fn rename_exclusive(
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

fn rename_exchange(root: &File, stable: &CString, staged: &CString) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    // SAFETY: the file descriptor is the leased directory, both names
    // are exact C-string leaves whose two directory identities were bound
    // in the journal, and RENAME_SWAP atomically exchanges the directories.
    let status = unsafe {
        libc::renameatx_np(
            root.as_raw_fd(),
            stable.as_ptr(),
            root.as_raw_fd(),
            staged.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    #[cfg(target_os = "linux")]
    // SAFETY: same preconditions; unsupported filesystems fail closed.
    let status = unsafe {
        libc::renameat2(
            root.as_raw_fd(),
            stable.as_ptr(),
            root.as_raw_fd(),
            staged.as_ptr(),
            libc::RENAME_EXCHANGE,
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
