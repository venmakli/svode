use super::*;
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::Component;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Generation {
    pub pid: libc::pid_t,
    pub uid: libc::uid_t,
    pub start: (u64, u64),
    pub dead: bool,
}

pub(super) enum Presence<T> {
    Present(T),
    Gone,
    Unknown,
}

pub(super) struct AccountPids {
    pub pids: Vec<libc::pid_t>,
    pub uncertain: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct LoadedPath {
    pub path: PathBuf,
    pub deleted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ImageMatch {
    Current,
    Stale,
    Unknown,
}

/// Exact regular file metadata, not a package-content manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileIdentity {
    pub(super) fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.size(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    fn read(path: &Path) -> Option<Self> {
        // Expect the independently identified canonical source, never
        // accept a different file via an unverified link or alias.
        if std::fs::canonicalize(path).ok()?.as_path() != path {
            return None;
        }
        Self::from_metadata(&std::fs::symlink_metadata(path).ok()?)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Occupant {
    AbsentOrUnrelated,
    Relevant {
        generation: Generation,
        image: ImageMatch,
    },
    Unverified,
}

fn safe_source_path(path: &Path) -> bool {
    path.is_absolute()
        && path.file_name().is_some()
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

fn same_generation(left: &Generation, right: &Generation) -> bool {
    left.pid == right.pid && left.uid == right.uid && left.start == right.start
}

fn probe(pid: libc::pid_t, uid: libc::uid_t, locations: &HashSet<&Path>) -> Occupant {
    let before = match platform::generation(pid) {
        Presence::Present(generation) if generation.uid == uid && !generation.dead => generation,
        Presence::Gone | Presence::Present(_) => return Occupant::AbsentOrUnrelated,
        Presence::Unknown => return Occupant::Unverified,
    };
    let loaded = match platform::loaded_path(pid) {
        Presence::Present(path) => path,
        Presence::Gone | Presence::Unknown => {
            // An unclassifiable same-account live process might occupy
            // one of the sources; only a proven disappearance is benign.
            return match platform::generation(pid) {
                Presence::Gone => Occupant::AbsentOrUnrelated,
                Presence::Present(now) if same_generation(&now, &before) && now.dead => {
                    Occupant::AbsentOrUnrelated
                }
                _ => Occupant::Unverified,
            };
        }
    };

    let relevant = locations.contains(loaded.path.as_path());
    // Do not intentionally query a generation that has already exited,
    // reused its PID or switched accounts. A relevant race is refusal.
    match platform::generation(pid) {
        Presence::Present(now) if now == before => {}
        Presence::Gone if !relevant => return Occupant::AbsentOrUnrelated,
        _ => return Occupant::Unverified,
    }
    let image = relevant.then(|| {
        let source = FileIdentity::read(&loaded.path);
        let matched = platform::image_match(pid, &loaded, source.as_ref());
        if FileIdentity::read(&loaded.path) != source {
            ImageMatch::Unknown
        } else {
            matched
        }
    });
    // Both PID generation and loaded path must remain exact across the
    // relevant code/file check. Check the generation before another path
    // query, then again after it, so a reused PID or concurrent exec never
    // inherits another observation.
    match platform::generation(pid) {
        Presence::Present(after) if after == before => {}
        Presence::Gone if !relevant => return Occupant::AbsentOrUnrelated,
        _ => return Occupant::Unverified,
    }
    match platform::loaded_path(pid) {
        Presence::Present(path) if path == loaded => {}
        _ => return Occupant::Unverified,
    }
    match platform::generation(pid) {
        Presence::Present(after) if after == before => match image {
            Some(image) => Occupant::Relevant {
                generation: before,
                image,
            },
            None => Occupant::AbsentOrUnrelated,
        },
        Presence::Gone if !relevant => Occupant::AbsentOrUnrelated,
        _ => Occupant::Unverified,
    }
}

fn verify_current(
    pid: libc::pid_t,
    uid: libc::uid_t,
    path: &Path,
    identity: &FileIdentity,
) -> Result<Generation, NativeSourceProcessError> {
    let locations = HashSet::from([path]);
    let occupant = probe(pid, uid, &locations);
    match occupant {
        Occupant::Relevant {
            generation,
            image: ImageMatch::Current,
        } if FileIdentity::read(path).as_ref() == Some(identity) => Ok(generation),
        _ => Err(NativeSourceProcessError::CurrentImageUnverified),
    }
}

pub(super) fn observe_current_source() -> Result<CurrentNativeSource, NativeSourceProcessError> {
    use NativeSourceProcessError::CurrentImageUnverified;
    // SAFETY: current PID and effective UID, never caller-provided values.
    let (pid, uid) = unsafe { (libc::getpid(), libc::geteuid()) };
    let Presence::Present(loaded) = platform::loaded_path(pid) else {
        return Err(CurrentImageUnverified);
    };
    if loaded.deleted {
        return Err(CurrentImageUnverified);
    }
    let identity = FileIdentity::read(&loaded.path).ok_or(CurrentImageUnverified)?;
    let generation = verify_current(pid, uid, &loaded.path, &identity)?;
    Ok(CurrentNativeSource {
        path: loaded.path,
        generation,
        identity,
    })
}

pub(super) fn observe(
    current_source: &Path,
    supported_locations: &[PathBuf],
) -> Result<NoObservedLiveSource, NativeSourceProcessError> {
    use NativeSourceProcessError::*;
    if !safe_source_path(current_source)
        || supported_locations
            .iter()
            .any(|path| !safe_source_path(path))
    {
        return Err(UnverifiedScope);
    }
    let current = FileIdentity::read(current_source).ok_or(CurrentImageUnverified)?;
    let mut locations = supported_locations
        .iter()
        .map(PathBuf::as_path)
        .collect::<HashSet<_>>();
    locations.insert(current_source);
    // SAFETY: no pointer arguments; these are the actual observer
    // process's effective UID and PID, never caller-provided values.
    let (pid, uid) = unsafe { (libc::getpid(), libc::geteuid()) };
    let self_generation = verify_current(pid, uid, current_source, &current)?;
    let list = platform::account_pids(uid).ok_or(GenerationUnverified)?;
    if !list.pids.contains(&pid) {
        return Err(CurrentImageUnverified);
    }

    let mut uncertain = list.uncertain;
    for other in list.pids {
        if other == pid {
            continue; // exact self verified above and again below
        }
        match probe(other, uid, &locations) {
            Occupant::AbsentOrUnrelated => {}
            Occupant::Relevant {
                image: ImageMatch::Current | ImageMatch::Stale,
                ..
            } => return Err(KnownLiveSource),
            Occupant::Relevant {
                image: ImageMatch::Unknown,
                ..
            }
            | Occupant::Unverified => uncertain = true,
        }
    }
    if verify_current(pid, uid, current_source, &current)? != self_generation {
        return Err(CurrentImageUnverified);
    }
    if uncertain {
        return Err(GenerationUnverified);
    }
    Ok(NoObservedLiveSource { _private: () })
}

#[cfg(test)]
#[path = "unix_tests.rs"]
mod tests;
