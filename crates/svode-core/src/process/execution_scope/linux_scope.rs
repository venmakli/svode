//! Scope identity and live observation, using the demonstrated native
//! systemd user-manager mechanism. Only a living exact scope owner may
//! observe cessation of its controlled cgroup.

use super::LinuxScopeObservation;
use std::io;
#[cfg(target_os = "linux")]
use std::path::Path;
use uuid::Uuid;

pub(super) fn unit_name(id: Uuid) -> String {
    format!("svode-execution-{}.scope", id.simple())
}

fn parse_scope(text: &str, unit: &str) -> io::Result<LinuxScopeObservation> {
    let invalid = || io::Error::other("unverified execution scope");
    let mut properties = std::collections::BTreeMap::new();
    for line in text.lines() {
        let (key, value) = line.split_once('=').ok_or_else(invalid)?;
        if properties.insert(key, value).is_some() {
            return Err(invalid());
        }
    }
    let exact = |key, expected| properties.get(key).copied() == Some(expected);
    if !exact("Id", unit)
        || !exact("ActiveState", "active")
        || !exact("SubState", "running")
        || !exact("KillMode", "control-group")
        || !exact("SendSIGKILL", "yes")
        || !exact("Delegate", "no")
    {
        return Err(invalid());
    }
    let invocation = properties.get("InvocationID").ok_or_else(invalid)?;
    if invocation.len() != 32
        || !invocation
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || Uuid::parse_str(invocation).map_err(|_| invalid())?.is_nil()
    {
        return Err(invalid());
    }
    let control_group = properties.get("ControlGroup").ok_or_else(invalid)?;
    if !control_group.starts_with('/')
        || control_group.rsplit('/').next() != Some(unit)
        || control_group
            .split('/')
            .any(|part| part == "." || part == "..")
    {
        return Err(invalid());
    }
    Ok(LinuxScopeObservation {
        unit: unit.into(),
        invocation: (*invocation).into(),
        control_group: (*control_group).into(),
    })
}

#[cfg(target_os = "linux")]
mod native {
    use super::*;
    use crate::process::ProcessTree;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{FileExt, MetadataExt};
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::process::Command;
    use tokio::time::{Instant, timeout};

    pub(in crate::process::execution_scope) fn manager_available() -> bool {
        // The native user manager provides its private socket and the
        // scoped launcher. Unknown observations retain the strict systemd
        // launch rather than silently falling through after a failure.
        // SAFETY: this only reads the effective account ID.
        let uid = unsafe { libc::geteuid() };
        let private = format!("/run/user/{uid}/systemd/private");
        match std::fs::metadata(private) {
            Ok(_) => true,
            Err(error) => error.kind() != io::ErrorKind::NotFound,
        }
    }

    async fn query(unit: &str) -> io::Result<LinuxScopeObservation> {
        let output = timeout(
            Duration::from_secs(2),
            Command::new("/usr/bin/systemctl")
                .args([
                    "--user",
                    "show",
                    unit,
                    "--property=Id,InvocationID,ControlGroup,ActiveState,SubState,KillMode,SendSIGKILL,Delegate",
                ])
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| io::Error::other("execution scope query timed out"))??;
        if !output.status.success() {
            return Err(io::Error::other("execution scope query failed"));
        }
        parse_scope(
            std::str::from_utf8(&output.stdout).map_err(io::Error::other)?,
            unit,
        )
    }

    fn root_in_scope(root: u32, scope: &LinuxScopeObservation) -> io::Result<bool> {
        let membership = std::fs::read_to_string(format!("/proc/{root}/cgroup"))?;
        if membership
            .lines()
            .filter_map(|line| line.strip_prefix("0::"))
            .collect::<Vec<_>>()
            != [scope.control_group.as_str()]
        {
            return Ok(false);
        }
        let group = Path::new("/sys/fs/cgroup").join(scope.control_group.trim_start_matches('/'));
        let events = std::fs::read_to_string(group.join("cgroup.events"))?;
        Ok(events
            .lines()
            .filter(|line| line.starts_with("populated "))
            .collect::<Vec<_>>()
            == ["populated 1"])
    }

    /// The live ProcessTree, not a cloneable witness, retains this exact
    /// cgroup inode and its events. A removed original inode or an explicit
    /// unpopulated state proves cessation of the controlled cgroup; merely
    /// losing a pathname/manager does not.
    pub(in crate::process) struct LinuxScopeHandle {
        directory: File,
        events: File,
    }

    impl LinuxScopeHandle {
        fn open(scope: &LinuxScopeObservation) -> io::Result<Self> {
            let path = Self::path(scope);
            let directory = File::open(path)?;
            // SAFETY: the owned descriptor names the original cgroup;
            // openat obtains its kernel-generated read-only events file.
            let fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    c"cgroup.events".as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: successful openat returned a fresh owned descriptor.
            let events = unsafe { File::from_raw_fd(fd) };
            Ok(Self { directory, events })
        }

        fn path(scope: &LinuxScopeObservation) -> std::path::PathBuf {
            Path::new("/sys/fs/cgroup").join(scope.control_group.trim_start_matches('/'))
        }

        fn matches(&self, scope: &LinuxScopeObservation) -> bool {
            let Ok(original) = self.directory.metadata() else {
                return false;
            };
            std::fs::metadata(Self::path(scope)).is_ok_and(|current| {
                (original.dev(), original.ino()) == (current.dev(), current.ino())
            })
        }

        fn empty(&self) -> bool {
            if self
                .directory
                .metadata()
                .is_ok_and(|metadata| metadata.nlink() == 0)
            {
                // A cgroup can only be removed when empty; this is the
                // retained inode, not a path that may have been replaced.
                return true;
            }
            let mut bytes = [0u8; 4096];
            self.events
                .read_at(&mut bytes, 0)
                .ok()
                .and_then(|count| std::str::from_utf8(&bytes[..count]).ok())
                .is_some_and(|current| {
                    current
                        .lines()
                        .filter(|line| line.starts_with("populated "))
                        .collect::<Vec<_>>()
                        == ["populated 0"]
                })
        }
    }

    pub(in crate::process::execution_scope) async fn observe_live(
        id: Uuid,
        tree: &mut ProcessTree,
    ) -> io::Result<(LinuxScopeObservation, LinuxScopeHandle)> {
        let root = tree
            .child()
            .id()
            .ok_or_else(|| io::Error::other("scope root exited"))?;
        let unit = unit_name(id);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(scope) = query(&unit).await
                && root_in_scope(root, &scope).unwrap_or(false)
                && let Ok(handle) = LinuxScopeHandle::open(&scope)
                && query(&unit).await.is_ok_and(|current| current == scope)
                && root_in_scope(root, &scope).unwrap_or(false)
                && handle.matches(&scope)
            {
                return Ok((scope, handle));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(
                    "exact execution scope could not be observed",
                ));
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    pub(in crate::process::execution_scope) async fn matches_live(
        scope: &LinuxScopeObservation,
        tree: &mut ProcessTree,
    ) -> bool {
        let Some(root) = tree.child().id() else {
            return false;
        };
        query(&scope.unit)
            .await
            .is_ok_and(|current| current == *scope)
            && root_in_scope(root, scope).unwrap_or(false)
            && tree
                .linux_scope
                .as_ref()
                .is_some_and(|handle| handle.matches(scope))
    }

    pub(in crate::process::execution_scope) async fn stop_exact(
        scope: &LinuxScopeObservation,
        handle: &LinuxScopeHandle,
    ) -> bool {
        if handle.empty() {
            return true;
        }
        // The scope is still populated. Stop only its exact invocation.
        // A missing/changed live manager or failed query holds the fence.
        if !query(&scope.unit)
            .await
            .is_ok_and(|current| current == *scope)
            || !handle.matches(scope)
        {
            return false;
        }
        let stopped = timeout(
            Duration::from_secs(5),
            Command::new("/usr/bin/systemctl")
                .args(["--user", "stop", &scope.unit])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status(),
        )
        .await;
        if !matches!(stopped, Ok(Ok(status)) if status.success()) {
            return false;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if handle.empty() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[cfg(target_os = "linux")]
pub(in crate::process) use native::LinuxScopeHandle;
#[cfg(target_os = "linux")]
pub(super) use native::{manager_available, matches_live, observe_live, stop_exact};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_observation_requires_the_exact_live_manager_invocation_and_properties() {
        let unit = unit_name(Uuid::new_v4());
        let good = format!(
            "Id={unit}\nInvocationID=1234567890abcdef1234567890abcdef\nControlGroup=/user.slice/user-1000.slice/{unit}\nActiveState=active\nSubState=running\nKillMode=control-group\nSendSIGKILL=yes\nDelegate=no\n"
        );
        let scope = parse_scope(&good, &unit).unwrap();
        assert_eq!(scope.unit, unit);
        for changed in [
            good.replace("ActiveState=active", "ActiveState=inactive"),
            good.replace("SubState=running", "SubState=dead"),
            good.replace("Delegate=no", "Delegate=yes"),
            good.replace("KillMode=control-group", "KillMode=process"),
            good.replace("SendSIGKILL=yes", "SendSIGKILL=no"),
            good.replace("1234567890abcdef1234567890abcdef", &"0".repeat(32)),
            good.replace("/user.slice/", "/../"),
            format!("{good}InvocationID=1234567890abcdef1234567890abcdef\n"),
            good.replace(&unit, "svode-other.scope"),
        ] {
            assert!(parse_scope(&changed, &unit).is_err(), "{changed}");
        }
        let changed = good.replace(
            "1234567890abcdef1234567890abcdef",
            "1234567890abcdef1234567890abcdee",
        );
        assert_ne!(parse_scope(&changed, &unit).unwrap(), scope);
    }
}
