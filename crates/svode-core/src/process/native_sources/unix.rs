use super::*;
use std::collections::HashSet;
use std::os::unix::ffi::OsStrExt;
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

/// Parent and group are included in the same native generation read, but
/// do not change the existing installed-source observation vocabulary.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ProcessObservation {
    pub generation: Generation,
    pub parent: libc::pid_t,
    pub group: libc::pid_t,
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct DirectoryIdentity {
    pub device: u64,
    pub inode: u64,
}

impl DirectoryIdentity {
    pub(super) fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        meta.is_dir().then_some(Self {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }
}

// Conservative prepared direct-command bounds. A provider requiring larger
// or transformed argv is not covered by this evidence.
const MAX_ARGV_BYTES: usize = 256 * 1024;
const MAX_ARGC: usize = 4096;

/// Expected bytes from the existing generated direct command only.
/// Compare native bytes without exposing or storing observed argv.
pub(super) struct ExpectedArgv<'a> {
    pub program: &'a [u8],
    args: &'a [String],
    bytes: usize,
}

impl<'a> ExpectedArgv<'a> {
    fn new(program: &'a [u8], args: &'a [String]) -> Option<Self> {
        if program.is_empty() || program.contains(&0) || args.len() >= MAX_ARGC {
            return None;
        }
        let bytes = args
            .iter()
            .try_fold(program.len().checked_add(1)?, |len, arg| {
                if arg.as_bytes().contains(&0) {
                    return None;
                }
                len.checked_add(arg.len().checked_add(1)?)
            })?;
        (bytes <= MAX_ARGV_BYTES).then_some(Self {
            program,
            args,
            bytes,
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn count(&self) -> usize {
        self.args.len() + 1
    }

    #[cfg(target_os = "linux")]
    pub(super) fn byte_count(&self) -> usize {
        self.bytes
    }

    /// Consume exactly the expected argv byte sequence. The Mac caller
    /// must first validate native argc and must not inspect the remainder
    /// (KERN_PROCARGS2 includes data after argv).
    pub(super) fn matches_prefix(&self, bytes: &[u8]) -> bool {
        let Some(mut remaining) = bytes.get(..self.bytes) else {
            return false;
        };
        for expected in std::iter::once(self.program).chain(self.args.iter().map(String::as_bytes))
        {
            let Some(next) = remaining
                .strip_prefix(expected)
                .and_then(|rest| rest.strip_prefix(&[0]))
            else {
                return false;
            };
            remaining = next;
        }
        remaining.is_empty()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Occupant {
    AbsentOrUnrelated,
    #[cfg(target_os = "linux")]
    ExecutableAccessDenied,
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
    #[cfg(target_os = "linux")]
    let path = match platform::probe_path(before) {
        Ok(path) => path,
        Err(occupant) => return occupant,
    };
    #[cfg(target_os = "macos")]
    let path = platform::loaded_path(pid);
    let loaded = match path {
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

pub(super) fn observe_same_account_process(pid: libc::pid_t) -> Option<NativeProcessObservation> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: actual effective uid of the observing process.
    let uid = unsafe { libc::geteuid() };
    let Presence::Present(observed) = platform::process(pid) else {
        return None;
    };
    if observed.generation.uid != uid
        || observed.generation.dead
        || observed.group <= 0
        || observed.parent <= 0
    {
        return None;
    }
    match platform::process(pid) {
        Presence::Present(current) if current == observed => {
            Some(NativeProcessObservation(observed))
        }
        _ => None,
    }
}

pub(super) fn direct_parent(child: &ProcessObservation, parent: &ProcessObservation) -> bool {
    child.parent == parent.generation.pid
        && child.generation.pid != parent.generation.pid
        && child.generation.uid == parent.generation.uid
        && child.generation.start >= parent.generation.start
}

pub(super) fn exit_probe(observed: &ProcessObservation) -> impl Fn() -> bool + '_ {
    move || confirmed_exit(observed, platform::process(observed.generation.pid))
}

fn confirmed_exit(observed: &ProcessObservation, current: Presence<ProcessObservation>) -> bool {
    let pid = observed.generation.pid;
    match current {
        Presence::Present(current) => {
            let mut exited = *observed;
            exited.generation.dead = true;
            current == exited
        }
        Presence::Gone => {
            // A missing procfs entry can be a visibility restriction. Require
            // independent kernel evidence that this PID no longer exists.
            // SAFETY: signal zero only probes the observed positive PID.
            let failed = unsafe { libc::kill(pid, 0) } == -1;
            failed && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
        Presence::Unknown => false,
    }
}

pub(super) fn recheck_ancestry(
    peer: &NativeProcessObservation,
    ancestor: &NativeProcessObservation,
) -> bool {
    const MAX_ANCESTORS: usize = 64;
    let mut chain = vec![peer.clone()];
    let mut seen = HashSet::from([peer.pid()]);
    for _ in 0..MAX_ANCESTORS {
        let current = chain.last().expect("nonempty chain");
        if current.pid() == ancestor.pid() {
            // Verify every relationship again: an arbitrary later PID, a
            // retired source, or a reparented member is not the same chain.
            return current == ancestor
                && chain.iter().rev().all(NativeProcessObservation::is_current)
                && chain.iter().all(NativeProcessObservation::is_current);
        }
        let parent_pid = current.0.parent;
        if !seen.insert(parent_pid) {
            return false;
        }
        let Some(parent) = observe_same_account_process(parent_pid) else {
            return false;
        };
        if !direct_parent(&current.0, &parent.0) {
            return false;
        }
        chain.push(parent);
    }
    false
}

pub(super) fn observe_executable_source(path: &Path) -> Option<NativeExecutableSource> {
    if !safe_source_path(path) {
        return None;
    }
    let identity = FileIdentity::read(path)?;
    Some(NativeExecutableSource {
        path: path.to_owned(),
        identity,
    })
}

pub(super) fn observe_loaded_executable(
    process: &NativeProcessObservation,
) -> Option<NativeExecutableSource> {
    if !process.is_current() {
        return None;
    }
    let Presence::Present(loaded) = platform::loaded_path(process.pid()) else {
        return None;
    };
    if loaded.deleted {
        return None;
    }
    let source = observe_executable_source(&loaded.path)?;
    matches_loaded(&source, process).then_some(source)
}

pub(super) fn matches_loaded(
    source: &NativeExecutableSource,
    process: &NativeProcessObservation,
) -> bool {
    process.is_current()
        && verify_current(
            process.pid(),
            process.0.generation.uid,
            &source.path,
            &source.identity,
        )
        .is_ok_and(|generation| generation == process.0.generation)
        && process.is_current()
}

pub(super) fn observe_working_directory(path: &Path) -> Option<NativeWorkingDirectory> {
    if !path.is_absolute()
        || !path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
        || std::fs::canonicalize(path).ok()?.as_path() != path
    {
        return None;
    }
    let identity = DirectoryIdentity::from_metadata(&std::fs::symlink_metadata(path).ok()?)?;
    Some(NativeWorkingDirectory {
        path: path.to_owned(),
        identity,
    })
}

pub(super) fn matches_invocation(
    source: &NativeExecutableSource,
    process: &NativeProcessObservation,
    args: &[String],
    initial_cwd: Option<&NativeWorkingDirectory>,
) -> bool {
    let Some(expected) = ExpectedArgv::new(source.path.as_os_str().as_bytes(), args) else {
        return false;
    };
    let check = || {
        matches_loaded(source, process)
            && platform::argv_matches(process.pid(), &expected)
            && initial_cwd.is_none_or(|cwd| {
                platform::working_directory(process.pid()).as_ref() == Some(cwd)
                    && observe_working_directory(&cwd.path).as_ref() == Some(cwd)
            })
            && process.is_current()
    };
    // Re-observe both facts around the exact native image/generation, not
    // a mixture of an earlier cwd, another process's args or a later exec.
    // This still cannot establish an unseen intermediate exec/argv change.
    check() && check() && matches_loaded(source, process)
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
    target_parent: Option<(&NativeProcessObservation, &NativeExecutableSource)>,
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
    let verify_parent = || {
        target_parent.is_none_or(|(parent, source)| {
            source.path != current_source
                && locations.contains(source.path.as_path())
                && observe_same_account_process(pid).is_some_and(|child| {
                    child.0.generation == self_generation
                        && child.is_direct_child_of(parent)
                        && source.matches_loaded(parent)
                })
        })
    };
    if !verify_parent() {
        return Err(GenerationUnverified);
    }
    let list = platform::account_pids(uid).ok_or(GenerationUnverified)?;
    if !list.pids.contains(&pid) {
        return Err(CurrentImageUnverified);
    }
    if target_parent.is_some_and(|(parent, _)| !list.pids.contains(&parent.pid())) {
        return Err(GenerationUnverified);
    }

    let mut refusal = list.uncertain.then_some(GenerationUnverified);
    for other in list.pids {
        if other == pid {
            continue; // exact self verified above and again below
        }
        if target_parent.is_some_and(|(parent, _)| parent.pid() == other) {
            if !verify_parent() {
                return Err(GenerationUnverified);
            }
            continue; // only the exact retained direct parent generation
        }
        match probe(other, uid, &locations) {
            Occupant::AbsentOrUnrelated => {}
            #[cfg(target_os = "linux")]
            Occupant::ExecutableAccessDenied => {
                // Never hide an incomplete account list or a previous
                // inconclusive observation. Keep looking for a known source.
                refusal.get_or_insert(ExecutableAccessDenied);
            }
            Occupant::Relevant {
                image: ImageMatch::Current | ImageMatch::Stale,
                ..
            } => return Err(KnownLiveSource),
            Occupant::Relevant {
                image: ImageMatch::Unknown,
                ..
            }
            | Occupant::Unverified => refusal = Some(GenerationUnverified),
        }
    }
    if verify_current(pid, uid, current_source, &current)? != self_generation {
        return Err(CurrentImageUnverified);
    }
    if !verify_parent() {
        return Err(GenerationUnverified);
    }
    if let Some(error) = refusal {
        return Err(error);
    }
    Ok(NoObservedLiveSource { _private: () })
}

#[cfg(test)]
#[path = "unix_tests.rs"]
mod tests;
