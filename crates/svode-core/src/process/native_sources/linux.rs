//! Read-only same-account process observation from fixed Linux procfs paths.
use super::*;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;

fn proc_file(pid: libc::pid_t, name: &str) -> PathBuf {
    // SAFETY: getpid has no pointer arguments. Use the kernel's own
    // self reference for the actual observer, not a caller PID alias.
    let entry = if pid == unsafe { libc::getpid() } {
        "self".to_owned()
    } else {
        pid.to_string()
    };
    PathBuf::from("/proc").join(entry).join(name)
}

fn read_error(error: &std::io::Error) -> Presence<()> {
    if error.kind() == std::io::ErrorKind::NotFound {
        Presence::Gone
    } else {
        Presence::Unknown
    }
}

fn uid(pid: libc::pid_t) -> Presence<libc::uid_t> {
    let file = match std::fs::File::open(proc_file(pid, "status")) {
        Ok(file) => file,
        Err(error) => {
            return match read_error(&error) {
                Presence::Gone => Presence::Gone,
                _ => Presence::Unknown,
            };
        }
    };
    // This is the OS account filter only; never collect or report other
    // account process content, command lines, environment or diagnostics.
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else {
            return Presence::Unknown;
        };
        if let Some(fields) = line.strip_prefix(b"Uid:") {
            let mut fields = fields
                .split(|byte| byte.is_ascii_whitespace())
                .filter(|field| !field.is_empty());
            let effective = fields
                .nth(1)
                .and_then(|value| std::str::from_utf8(value).ok())
                .and_then(|value| value.parse().ok());
            return match effective {
                Some(uid) => Presence::Present(uid),
                None => Presence::Unknown,
            };
        }
    }
    Presence::Unknown
}

pub(super) fn account_pids(account: libc::uid_t) -> Option<AccountPids> {
    let mut pids = Vec::new();
    let mut uncertain = false;
    for entry in std::fs::read_dir("/proc").ok()? {
        let Ok(entry) = entry else {
            uncertain = true;
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
            .filter(|pid| *pid > 0)
        else {
            continue;
        };
        match uid(pid) {
            Presence::Present(uid) if uid == account => pids.push(pid),
            Presence::Present(_) | Presence::Gone => {}
            Presence::Unknown => uncertain = true, // cannot classify the account
        }
    }
    pids.sort_unstable();
    pids.dedup();
    Some(AccountPids { pids, uncertain })
}

fn stat_generation(
    bytes: &[u8],
    pid: libc::pid_t,
) -> Option<(u64, bool, libc::pid_t, libc::pid_t)> {
    let end = bytes.iter().rposition(|b| *b == b')')?;
    let start = bytes.iter().position(|b| *b == b'(')?;
    if start >= end
        || std::str::from_utf8(bytes.get(..start)?.trim_ascii())
            .ok()?
            .parse::<libc::pid_t>()
            .ok()?
            != pid
    {
        return None;
    }
    let mut fields = bytes
        .get(end + 1..)?
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let state = fields.next()?;
    // Fields after comm begin at 3 (state), ppid/pgrp at 4/5,
    // starttime is field 22. Parse the relationship from the same read.
    let parent = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    let group = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    let ticks: u64 = std::str::from_utf8(fields.nth(16)?).ok()?.parse().ok()?;
    if ticks == 0 || state.len() != 1 {
        return None;
    }
    Some((ticks, matches!(state[0], b'Z' | b'X' | b'x'), parent, group))
}

pub(super) fn process(pid: libc::pid_t) -> Presence<ProcessObservation> {
    let account = match uid(pid) {
        Presence::Present(uid) => uid,
        Presence::Gone => return Presence::Gone,
        Presence::Unknown => return Presence::Unknown,
    };
    let bytes = match std::fs::read(proc_file(pid, "stat")) {
        Ok(bytes) => bytes,
        Err(error) => {
            return match read_error(&error) {
                Presence::Gone => Presence::Gone,
                _ => Presence::Unknown,
            };
        }
    };
    let Some((ticks, dead, parent, group)) = stat_generation(&bytes, pid) else {
        return Presence::Unknown;
    };
    match uid(pid) {
        Presence::Present(after) if account == after => Presence::Present(ProcessObservation {
            generation: Generation {
                pid,
                uid: account,
                start: (ticks, 0),
                dead,
            },
            parent,
            group,
        }),
        Presence::Gone => Presence::Gone,
        _ => Presence::Unknown,
    }
}

pub(super) fn generation(pid: libc::pid_t) -> Presence<Generation> {
    match process(pid) {
        Presence::Present(process) => Presence::Present(process.generation),
        Presence::Gone => Presence::Gone,
        Presence::Unknown => Presence::Unknown,
    }
}

pub(super) fn loaded_path(pid: libc::pid_t) -> Presence<LoadedPath> {
    let path = match std::fs::read_link(proc_file(pid, "exe")) {
        Ok(path) => path,
        Err(_) => return Presence::Unknown,
    };
    let bytes = path.as_os_str().as_bytes();
    let (path, deleted) = if let Some(actual) = bytes.strip_suffix(b" (deleted)") {
        (
            PathBuf::from(std::ffi::OsString::from_vec(actual.to_vec())),
            true,
        )
    } else {
        (path, false)
    };
    if !safe_source_path(&path) {
        return Presence::Unknown;
    }
    Presence::Present(LoadedPath { path, deleted })
}

pub(super) fn image_match(
    pid: libc::pid_t,
    loaded: &LoadedPath,
    source: Option<&FileIdentity>,
) -> ImageMatch {
    // The procfs magic symlink names the actual loaded executable, even
    // when its former installation pathname was atomically replaced.
    // O_PATH opens metadata-only evidence, never executable contents.
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
        .open(proc_file(pid, "exe"))
    else {
        return ImageMatch::Unknown;
    };
    let Some(actual) = file
        .metadata()
        .ok()
        .and_then(|meta| FileIdentity::from_metadata(&meta))
    else {
        return ImageMatch::Unknown;
    };
    if loaded.deleted || source.is_some_and(|source| *source != actual) {
        ImageMatch::Stale
    } else if source == Some(&actual) {
        ImageMatch::Current
    } else {
        ImageMatch::Unknown
    }
}

/// Only the fixed same-account process cmdline, bounded by the expected
/// argv length plus a byte to reject extra data. Never read environ.
pub(super) fn argv_matches(pid: libc::pid_t, expected: &ExpectedArgv<'_>) -> bool {
    let Ok(file) = std::fs::File::open(proc_file(pid, "cmdline")) else {
        return false;
    };
    let limit = expected.byte_count() + 1;
    let mut bytes = Vec::with_capacity(limit);
    file.take(limit as u64).read_to_end(&mut bytes).is_ok() && cmdline_matches(&bytes, expected)
}

fn cmdline_matches(bytes: &[u8], expected: &ExpectedArgv<'_>) -> bool {
    bytes.len() == expected.byte_count() && expected.matches_prefix(bytes)
}

/// Read the actual native cwd handle and physical directory identity,
/// not a saved pathname or the observer's own working directory.
pub(super) fn working_directory(pid: libc::pid_t) -> Option<NativeWorkingDirectory> {
    let entry = proc_file(pid, "cwd");
    let path = std::fs::read_link(&entry).ok()?;
    if !path.is_absolute() || path.as_os_str().as_bytes().ends_with(b" (deleted)") {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(&entry)
        .ok()?;
    let identity = DirectoryIdentity::from_metadata(&file.metadata().ok()?)?;
    if std::fs::read_link(&entry).ok()? != path
        || DirectoryIdentity::from_metadata(&std::fs::metadata(&entry).ok()?)? != identity
    {
        return None;
    }
    Some(NativeWorkingDirectory { path, identity })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_native_argv_parser_refuses_extra_truncated_and_nonexact_cmdline() {
        let args = vec!["two words".into(), "Своде".into(), String::new()];
        let expected = ExpectedArgv::new(b"/tmp/direct", &args).unwrap();
        let bytes = "/tmp/direct\0two words\0Своде\0\0".as_bytes();
        assert!(cmdline_matches(bytes, &expected));
        assert!(!cmdline_matches(&bytes[..bytes.len() - 1], &expected));
        let extra = [bytes, b"extra\0"].concat();
        assert!(!cmdline_matches(&extra, &expected));
        assert!(!cmdline_matches(&[], &expected));
        assert!(!cmdline_matches(
            "direct\0two words\0Своде\0\0".as_bytes(),
            &expected
        ));
        assert!(!cmdline_matches(
            "/tmp/direct\0two  words\0Своде\0\0".as_bytes(),
            &expected
        ));
    }

    #[test]
    fn exact_generation_parser_ignores_spaces_and_parentheses_in_comm() {
        let mut fields = vec!["0"; 20];
        fields[0] = "S";
        fields[1] = "8";
        fields[2] = "9";
        fields[19] = "1234";
        let line = format!("42 (name (a) with spaces) {}", fields.join(" "));
        assert_eq!(
            stat_generation(line.as_bytes(), 42),
            Some((1234, false, 8, 9))
        );
        fields[0] = "Z";
        let dead = format!("42 (name) {}", fields.join(" "));
        assert_eq!(
            stat_generation(dead.as_bytes(), 42),
            Some((1234, true, 8, 9))
        );
        assert!(stat_generation(line.as_bytes(), 43).is_none());
        assert!(stat_generation(b"42 (name) S 0", 42).is_none());
    }
}
