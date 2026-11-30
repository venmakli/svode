//! The running host owns installation retirement and preserves its supervisor
//! and serving arguments across the replacement exec.

use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde_json::{Value, json};
use svode_install::{Layout, REMOTE_AGENT_BINARY, RuntimeLease, ServingBundle};
use svode_runtime::lifecycle::{Lifecycle, LifecycleStatus};

use super::{Result, join, print_json, status};

const RESTART_ENV: &str = "SVODE_INSTALL_RESTART";

pub(super) struct Installed {
    layout: Layout,
    lease: Option<RuntimeLease>,
}

impl Installed {
    pub(super) fn register(restart: Option<&Restart>) -> Result<Option<Self>> {
        let layout = Layout::user()?;
        let executable = std::env::current_exe()?;
        let executable = executable.canonicalize().unwrap_or(executable);
        match layout.serving_bundle(&executable, restart.map(|handoff| handoff.id.as_str()))? {
            ServingBundle::External => Ok(None),
            ServingBundle::Installed(lease) => Ok(Some(Self {
                layout,
                lease: Some(lease),
            })),
            ServingBundle::Replaced(binary) => Err(restart_command(&binary).exec().into()),
        }
    }

    pub(super) fn reserve(&self, lifecycle: &Lifecycle) -> Result<Option<String>> {
        Ok(self.layout.reserve_restart(
            |confirmation| lifecycle.stop_for_update(confirmation),
            || !lifecycle.status().work.is_empty(),
        )?)
    }

    pub(super) fn idle_exit(&mut self, lifecycle: &Lifecycle) -> Result<bool> {
        Ok(self.layout.stop_when_unstaged(|| {
            if lifecycle.stop_if_idle() {
                drop(self.lease.take());
                true
            } else {
                false
            }
        })?)
    }

    pub(super) fn restart(self, id: &str) -> Result<()> {
        let lease = self
            .lease
            .ok_or("The retiring runtime has released its installation")?;
        let outcome = self.layout.publish_restart(id, lease);
        let error = match outcome {
            Ok((transaction, lease, executable)) => {
                let descriptor = lease.as_raw_fd();
                let result: io::Result<()> = inheritable(descriptor, true).and_then(|()| {
                    Err(restart_command(&executable)
                        .env(RESTART_ENV, format!("{id}:{descriptor}"))
                        .exec())
                });
                drop((transaction, lease));
                result.unwrap_err().into()
            }
            Err(error) => Box::new(error) as Box<dyn std::error::Error>,
        };
        Restart::restore(&self.layout, id, &*error)
    }
}

pub(super) struct Restart {
    layout: Layout,
    id: String,
    // Retains the installation across exec until the new server takes its
    // regular lease. Installers cannot confuse startup with abandonment.
    inherited: Option<File>,
}

impl Restart {
    pub(super) fn from_environment() -> Result<Option<Self>> {
        let Some(value) = std::env::var_os(RESTART_ENV) else {
            return Ok(None);
        };
        // SAFETY: called from main before starting the executor or workers.
        // Normal descendants must not inherit the private handoff.
        unsafe { std::env::remove_var(RESTART_ENV) };
        let (id, descriptor) = value
            .to_str()
            .and_then(|value| value.rsplit_once(':'))
            .ok_or("Invalid installation restart handoff")?;
        let descriptor = descriptor.parse::<RawFd>()?;
        let layout = Layout::user()?;
        let expected = fs::metadata(layout.root())?;
        let mut actual = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat writes the initialized stat only when it succeeds.
        if descriptor < 3 || unsafe { libc::fstat(descriptor, actual.as_mut_ptr()) } != 0 {
            return Err("Invalid installation restart descriptor".into());
        }
        // SAFETY: the successful fstat initialized the stat.
        let actual = unsafe { actual.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        if actual.st_dev as u64 != expected.dev() || actual.st_ino as u64 != expected.ino() {
            return Err("Installation restart descriptor belongs to another directory".into());
        }
        inheritable(descriptor, false)?;
        // SAFETY: exec transferred this private directory descriptor to the
        // new process; its identity was verified above, no other File owns it.
        let lease = unsafe { File::from_raw_fd(descriptor) };
        Ok(Some(Self {
            layout,
            id: id.to_owned(),
            inherited: Some(lease),
        }))
    }

    pub(super) fn enrolled(&mut self) {
        drop(self.inherited.take());
    }

    pub(super) fn finish(&self) -> Result<()> {
        self.layout.finish_restart(&self.id)?;
        // Launchers keep their stable addresses. Refresh the installed
        // integration payload after the new service has taken ownership.
        tokio::spawn({
            let binary = self.layout.active_binary("svode");
            async move {
                let child = tokio::process::Command::new(binary)
                    .args(["integration", "sync", "--json"])
                    .env_remove(RESTART_ENV)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status();
                if let Ok(Err(error)) =
                    tokio::time::timeout(std::time::Duration::from_secs(10), child).await
                {
                    tracing::warn!(%error, "installed integration sync failed");
                }
            }
        });
        Ok(())
    }

    pub(super) fn rollback(mut self, reason: &dyn std::error::Error) -> Result<()> {
        drop(self.inherited.take());
        Self::restore(&self.layout, &self.id, reason)
    }

    fn restore(layout: &Layout, id: &str, reason: &dyn std::error::Error) -> Result<()> {
        let previous = layout.cancel_restart(id, &reason.to_string())?;
        tracing::warn!(%reason, "installation restart failed; restored the former installation");
        if let Some(previous) = previous {
            return Err(restart_command(&previous).exec().into());
        }
        Err("The replacement runtime failed to start".into())
    }
}

fn restart_command(executable: &Path) -> Command {
    let mut command = Command::new(executable);
    command
        .args(std::env::args_os().skip(1))
        .env_remove(RESTART_ENV);
    command
}

fn inheritable(descriptor: RawFd, inherit: bool) -> io::Result<()> {
    // SAFETY: fcntl gets and changes flags of a verified owned descriptor.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    let flags = if inherit {
        flags & !libc::FD_CLOEXEC
    } else {
        flags | libc::FD_CLOEXEC
    };
    // SAFETY: F_SETFD takes the flags returned by F_GETFD.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn supervisor_executable(executable: PathBuf) -> PathBuf {
    let Ok(layout) = Layout::user() else {
        return executable;
    };
    let active = layout.active_binary(REMOTE_AGENT_BINARY);
    if active.is_file()
        && (executable.starts_with(layout.root().join("runtimes"))
            || fs::canonicalize(&active).ok() == executable.canonicalize().ok())
    {
        active
    } else {
        executable
    }
}

pub(super) fn inspect(lifecycle: Option<&LifecycleStatus>) -> Result<Value> {
    let installation = Layout::user()?.install_status()?;
    let mut value = if let Some(lifecycle) = lifecycle {
        serde_json::to_value(lifecycle)?
    } else {
        json!({ "outcome": "not_running" })
    };
    if let (Some(pending), Some(lifecycle)) = (&installation.pending, lifecycle)
        && !pending.restarting
        && pending.error.is_none()
        && !lifecycle.stopping
    {
        value["updateConfirmation"] = json!(format!("{}:{}", pending.id, lifecycle.confirmation));
    }
    value["installation"] = serde_json::to_value(installation)?;
    Ok(value)
}

pub(super) async fn apply(config: &Path, confirmation: Option<&str>) -> Result<ExitCode> {
    let layout = Layout::user()?;
    let lifecycle = match join(config).await? {
        Some(client) => Some(status(&client).await?),
        None => None,
    };
    if let Some(token) = confirmation {
        let state = inspect(lifecycle.as_ref())?;
        if state["updateConfirmation"].as_str() != Some(token) {
            print_json(&state)?;
            return Ok(ExitCode::from(2));
        }
        let (candidate, inventory) = token.split_once(':').ok_or("Invalid update confirmation")?;
        layout.confirm_update(candidate, inventory.to_owned())?;
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let state = layout.install_status()?;
                if state.active_id.as_deref() == Some(candidate) {
                    break Ok::<_, svode_install::InstallError>(true);
                }
                let Some(pending) = state.pending.filter(|pending| pending.id == candidate) else {
                    break Ok(false);
                };
                if pending.restarting {
                    break Ok(true);
                }
                if !pending.confirmation_queued {
                    break Ok(false);
                }
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
        })
        .await;
        let confirmed = match outcome {
            Ok(confirmed) => confirmed?,
            Err(_) => false,
        };
        let mut state = inspect(None)?;
        state["outcome"] = json!(if confirmed {
            "updating"
        } else {
            "check_status"
        });
        print_json(&state)?;
        return Ok(if confirmed {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(2)
        });
    } else if lifecycle.is_none() {
        layout.apply_idle_update()?;
    }
    let state = inspect(lifecycle.as_ref())?;
    let confirm = state.get("updateConfirmation").is_some()
        && lifecycle.is_some_and(|status| !status.work.is_empty());
    print_json(&state)?;
    Ok(if confirm {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}
