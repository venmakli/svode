//! The one bound nonselectable symlink. Selection changes only its name,
//! never its target, and cannot replace any existing current pointer.

use super::*;
use crate::ObservedIdentity;
use crate::legacy_transition::{LegacySelectionStage, selection_unverified};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionLocation {
    Staged,
    Current,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SelectionObservation {
    pub location: SelectionLocation,
    pub identity: ObservedIdentity,
}

pub(crate) fn stage_selection(
    layout: &Layout,
    idle: &File,
    candidate: &str,
) -> Result<LegacySelectionStage, InstallError> {
    let root = layout.root();
    require_directory(root, idle)?;
    absent(&root.join(CURRENT))?;
    absent(&root.join(STANDALONE))?;
    let mut random = [0u8; 16];
    // SAFETY: the native entropy source writes exactly this valid buffer.
    // Both supported platforms provide getentropy; failure is strict and
    // never falls back to a predictable stage name.
    if unsafe { libc::getentropy(random.as_mut_ptr().cast(), random.len()) } != 0 {
        return Err(selection_unverified());
    }
    let leaf = format!(".legacy-selection-{:032x}", u128::from_ne_bytes(random));
    let name = CString::new(leaf.as_bytes()).map_err(|_| selection_unverified())?;
    let target = Path::new(RUNTIMES).join(candidate);
    let target_c =
        CString::new(target.as_os_str().as_encoded_bytes()).map_err(|_| selection_unverified())?;
    // SAFETY: both C strings are valid, the new name is a single reserved
    // leaf, symlinkat refuses an existing leaf, and idle is the locked root.
    if unsafe { libc::symlinkat(target_c.as_ptr(), idle.as_raw_fd(), name.as_ptr()) } != 0 {
        return Err(InstallError::io(
            &root.join(&leaf),
            std::io::Error::last_os_error(),
        ));
    }
    require_directory(root, idle)?;
    let (physical_sha256, staged_sha256, _) = fingerprints(root, &leaf, candidate)?;
    let stage = LegacySelectionStage {
        leaf,
        physical_sha256,
        staged_sha256,
    };
    idle.sync_all().map_err(|e| InstallError::io(root, e))?;
    if observe_selection(layout, &stage, candidate)?.location != SelectionLocation::Staged {
        return Err(selection_unverified());
    }
    require_directory(root, idle)?;
    Ok(stage)
}

pub(crate) fn observe_selection(
    layout: &Layout,
    stage: &LegacySelectionStage,
    candidate: &str,
) -> Result<SelectionObservation, InstallError> {
    let root = layout.root();
    absent(&root.join(STANDALONE))?;
    let (leaf, location) = match (
        exists(&root.join(&stage.leaf))?,
        exists(&root.join(CURRENT))?,
    ) {
        (true, false) => (stage.leaf.as_str(), SelectionLocation::Staged),
        (false, true) => (CURRENT, SelectionLocation::Current),
        _ => return Err(selection_unverified()),
    };
    let (physical, full, identity) = fingerprints(root, leaf, candidate)?;
    if physical != stage.physical_sha256
        || location == SelectionLocation::Staged && full != stage.staged_sha256
    {
        return Err(selection_unverified());
    }
    Ok(SelectionObservation { location, identity })
}

pub(crate) fn select_stage(
    layout: &Layout,
    idle: &File,
    stage: &LegacySelectionStage,
    candidate: &str,
    expected_root: &ObservedIdentity,
    expected_stage: &SelectionObservation,
) -> Result<(ObservedIdentity, SelectionObservation), InstallError> {
    let root = layout.root();
    require_directory(root, idle)?;
    if expected_stage.location != SelectionLocation::Staged
        || observe_selection(layout, stage, candidate)? != *expected_stage
    {
        return Err(selection_unverified());
    }
    let stage_name = CString::new(stage.leaf.as_bytes()).map_err(|_| selection_unverified())?;
    let current = CString::new(CURRENT).expect("constant");
    // Re-observe the exact signed-off root metadata using the same leased
    // descriptor immediately before the only authorized name mutation.
    if root_observation(root, idle)? != *expected_root {
        return Err(selection_unverified());
    }
    rename_exclusive(idle, &stage_name, idle, &current)
        .map_err(|e| InstallError::io(&root.join(CURRENT), e))?;
    idle.sync_all().map_err(|e| InstallError::io(root, e))?;
    require_directory(root, idle)?;
    let moved = observe_selection(layout, stage, candidate)?;
    if moved.location != SelectionLocation::Current {
        return Err(selection_unverified());
    }
    // Carry the immediate post-move observation into the live transaction.
    // The later complete post-selection observation must still match it.
    Ok((root_observation(root, idle)?, moved))
}

pub(crate) fn root_observation(root: &Path, idle: &File) -> Result<ObservedIdentity, InstallError> {
    require_directory(root, idle)?;
    let opened = idle.metadata().map_err(|e| InstallError::io(root, e))?;
    if !unchanged(&opened, &metadata(root)?) {
        return Err(selection_unverified());
    }
    Ok(ObservedIdentity::from(&opened))
}

/// The native symlink itself is observed without following it. The only
/// metadata difference permitted on relocation is ctime. Actual current
/// ctime and its new name are then bound by the post-selection snapshot.
fn fingerprints(
    root: &Path,
    leaf: &str,
    candidate: &str,
) -> Result<(String, String, ObservedIdentity), InstallError> {
    let path = root.join(leaf);
    let before = metadata(&path)?;
    if !before.is_symlink()
        || !crate::legacy_permissions::observable_mode(&before)
        || before.dev() != metadata(root)?.dev()
    {
        return Err(selection_unverified());
    }
    crate::legacy_permissions::no_link_acl(&path)?;
    let target = fs::read_link(&path).map_err(|e| InstallError::io(&path, e))?;
    if target != Path::new(RUNTIMES).join(candidate) || !unchanged(&before, &metadata(&path)?) {
        return Err(selection_unverified());
    }
    let mut digest = Sha256::new();
    field(&mut digest, b"app.svode.legacy.selection-symlink.v1");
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
    ] {
        field(&mut digest, &bytes);
    }
    field(&mut digest, target.as_os_str().as_encoded_bytes());
    let physical = format!("{:x}", digest.clone().finalize());
    field(&mut digest, &before.ctime().to_le_bytes());
    field(&mut digest, &before.ctime_nsec().to_le_bytes());
    Ok((
        physical,
        format!("{:x}", digest.finalize()),
        ObservedIdentity::from(&before),
    ))
}
