//! Metadata-only present/absent target observation for the receipt-bound
//! config closure. No descendants read and no directory creation.

use super::*;
use crate::legacy_transition::{
    ConfigDirectoryBinding, LegacyConfigPresence, LegacyConfigTargetBinding, PhysicalDirectory,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LegacyAppConfigTargetObservation {
    Present(LegacyAppConfigPermissionObservation),
    Absent {
        path: PathBuf,
        ancestor: PathBuf,
        directory: ObservedIdentity,
        missing: Vec<PathBuf>,
    },
}

impl LegacyAppConfigTargetObservation {
    pub(crate) fn binding(&self) -> LegacyConfigTargetBinding {
        fn physical(identity: &ObservedIdentity) -> ConfigDirectoryBinding {
            ConfigDirectoryBinding {
                physical: PhysicalDirectory {
                    device: identity.device,
                    inode: identity.inode,
                    uid: identity.uid,
                    gid: identity.gid,
                },
                mode: identity.mode & 0o7777,
            }
        }
        match self {
            Self::Present(observed) => LegacyConfigTargetBinding {
                path: observed.path.clone(),
                target: LegacyConfigPresence::Present {
                    parent: physical(&observed.parent),
                    directory: physical(&observed.directory),
                },
            },
            Self::Absent {
                path,
                ancestor,
                directory,
                missing,
            } => LegacyConfigTargetBinding {
                path: path.clone(),
                target: LegacyConfigPresence::Absent {
                    ancestor: ancestor.clone(),
                    directory: physical(directory),
                    missing: missing.clone(),
                },
            },
        }
    }

    pub(crate) fn require_binding(
        &self,
        bound: &LegacyConfigTargetBinding,
        allow_tightened: bool,
    ) -> Result<(), InstallError> {
        let current = self.binding();
        if current == *bound {
            return Ok(());
        }
        let mut tightened = bound.clone();
        if allow_tightened
            && let LegacyConfigPresence::Present { directory, .. } = &mut tightened.target
            && directory.mode == 0o775
        {
            directory.mode = 0o755;
            if current == tightened {
                return Ok(());
            }
        }
        Err(config_changed())
    }
}

pub(crate) enum LegacyAppConfigTarget {
    Present(LegacyAppConfigDirectory),
    Absent(LegacyAbsentAppConfigTarget),
}

impl LegacyAppConfigTarget {
    pub(crate) fn open(path: &Path) -> Result<Self, InstallError> {
        if !path.is_absolute()
            || path.file_name().and_then(|name| name.to_str()) != Some("app.svode.desktop")
            || path
                .components()
                .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
        {
            return Err(config_changed());
        }
        // Exact lexical path, not an alternate name that can be selected
        // by ambiguity in missing intermediate components.
        let normalized: PathBuf = path.components().collect();
        if normalized.as_os_str() != path.as_os_str() {
            return Err(config_changed());
        }
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(Self::Present(LegacyAppConfigDirectory::open(path)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(Self::Absent(LegacyAbsentAppConfigTarget::open(path)?))
            }
            Err(error) => Err(InstallError::io(path, error)),
        }
    }

    pub(crate) fn observe(&self) -> Result<LegacyAppConfigTargetObservation, InstallError> {
        match self {
            Self::Present(directory) => Ok(LegacyAppConfigTargetObservation::Present(
                directory.observe()?,
            )),
            Self::Absent(absent) => absent.observe(),
        }
    }
}

/// A genuinely absent supported path. Hold the nearest existing verified
/// account-owned private ancestor and exactly the missing components, not a
/// descriptor to a guessed future parent. A non-directory or symlink in
/// any intermediate component is never interpreted as absence.
pub(crate) struct LegacyAbsentAppConfigTarget {
    path: PathBuf,
    ancestor: PathBuf,
    directory: File,
    missing: Vec<PathBuf>,
}

impl LegacyAbsentAppConfigTarget {
    fn open(path: &Path) -> Result<Self, InstallError> {
        let mut ancestor = path.to_owned();
        let mut missing = Vec::new();
        loop {
            match fs::symlink_metadata(&ancestor) {
                Ok(metadata) if metadata.is_dir() && !missing.is_empty() => break,
                Ok(_) => return Err(config_changed()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    missing.push(PathBuf::from(
                        ancestor.file_name().ok_or_else(config_changed)?,
                    ));
                    if !ancestor.pop() {
                        return Err(config_changed());
                    }
                }
                Err(error) => return Err(InstallError::io(&ancestor, error)),
            }
        }
        missing.reverse();
        if fs::canonicalize(&ancestor).map_err(|e| InstallError::io(&ancestor, e))? != ancestor {
            return Err(config_changed());
        }
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&ancestor)
            .map_err(|e| InstallError::io(&ancestor, e))?;
        let result = Self {
            path: path.to_owned(),
            ancestor,
            directory,
            missing,
        };
        result.observe()?;
        Ok(result)
    }

    fn observe(&self) -> Result<LegacyAppConfigTargetObservation, InstallError> {
        if fs::canonicalize(&self.ancestor).map_err(|_| config_changed())? != self.ancestor {
            return Err(config_changed());
        }
        let before = safe_owned_parent(&self.ancestor, &self.directory)?;
        let first = self.missing.first().ok_or_else(config_changed)?;
        let name =
            CString::new(first.as_os_str().as_encoded_bytes()).map_err(|_| config_changed())?;
        // Only ENOENT from the actual held ancestor and the exact path
        // counts. A dangling link, foreign/non-dir entry or unreadable
        // path cannot be silently turned into a no-create success.
        match crate::update::open_at(
            &self.directory,
            &name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        ) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            _ => return Err(config_changed()),
        }
        for path in [self.ancestor.join(first), self.path.clone()] {
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                _ => return Err(config_changed()),
            }
        }
        if fs::canonicalize(&self.ancestor).map_err(|_| config_changed())? != self.ancestor
            || safe_owned_parent(&self.ancestor, &self.directory)? != before
        {
            return Err(config_changed());
        }
        Ok(LegacyAppConfigTargetObservation::Absent {
            path: self.path.clone(),
            ancestor: self.ancestor.clone(),
            directory: before,
            missing: self.missing.clone(),
        })
    }
}
