//! The running host owns installation retirement and preserves its supervisor
//! and serving arguments across the replacement exec/handoff.

#[cfg(unix)]
use std::fs::{self, File};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::ExitCode;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use svode_install::{Layout, RuntimeLease, ServingBundle};
use svode_runtime::lifecycle::Lifecycle;
use svode_runtime::lifecycle::LifecycleStatus;

use super::Result;
use super::{join, print_json, status};

#[cfg(unix)]
mod handoff;

#[cfg(unix)]
use handoff::{RESTART_ENV, RestartDescriptor, inheritable};
#[cfg(windows)]
const RESTART_ENV: &str = "SVODE_INSTALL_RESTART";

pub(super) enum Registered {
    External,
    Installed(Installed),
    #[cfg(windows)]
    Replaced,
}

pub(super) struct Installed {
    layout: Layout,
    lease: Option<RuntimeLease>,
}

impl Installed {
    pub(super) fn register(restart: Option<&Restart>) -> Result<Registered> {
        let layout = Layout::user()?;
        let executable = std::env::current_exe()?;
        let executable = executable.canonicalize().unwrap_or(executable);
        match layout.serving_bundle(&executable, restart.map(|handoff| handoff.id.as_str()))? {
            ServingBundle::External => Ok(Registered::External),
            ServingBundle::Installed(lease) => Ok(Registered::Installed(Self {
                layout,
                lease: Some(lease),
            })),
            #[cfg(unix)]
            ServingBundle::Replaced(binary) => Err(restart_command(&binary).exec().into()),
            #[cfg(windows)]
            ServingBundle::Replaced(binary) => {
                spawn_detached(&mut restart_command(&binary))?;
                Ok(Registered::Replaced)
            }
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

    #[cfg(unix)]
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

    #[cfg(windows)]
    pub(super) fn restart(self, id: &str, release_owner: impl FnOnce()) -> Result<()> {
        use svode_install::host_inspection::HostInstallation;

        let lease = self
            .lease
            .ok_or("The retiring runtime has released its installation")?;
        let publication = self.layout.publish_restart(id, lease);
        // Unlike exec, spawning leaves this process alive during election.
        // Retain the pipe and owner through publication, then release them
        // before either the replacement or the rollback tries to bind.
        release_owner();
        let (transaction, handoff_lease, executable) = match publication {
            Ok(published) => published,
            Err(error) => return Restart::restore(&self.layout, id, &error),
        };
        // The child's first ingress check takes a nonblocking shared lock.
        // Keep only the serving lease until it finishes or proves it exited.
        drop(transaction);
        let mut command = restart_command(&executable);
        command.env(RESTART_ENV, id);
        let mut child = match spawn_detached(&mut command) {
            Ok(child) => child,
            Err(error) => {
                drop(handoff_lease);
                return Restart::restore(&self.layout, id, &*error);
            }
        };
        let deadline = std::time::Instant::now() + super::START_TIMEOUT;
        loop {
            // Read-only inspection refuses Retiring and Booting without
            // acquiring the exclusive transaction or attempting recovery.
            if let Ok(HostInstallation::Installed { pending, .. }) =
                self.layout.inspect_installation()
            {
                let failed = pending
                    .as_ref()
                    .is_some_and(|pending| pending.id == id && pending.error.is_some());
                drop(handoff_lease);
                return if failed {
                    Err("The replacement runtime failed during startup".into())
                } else {
                    Ok(())
                };
            }
            if let Some(exit) = child.try_wait()? {
                let still_restarting = self
                    .layout
                    .install_status()
                    .ok()
                    .and_then(|status| status.pending)
                    .is_some_and(|pending| pending.id == id && pending.restarting);
                drop(handoff_lease);
                if still_restarting {
                    let error = std::io::Error::other(format!(
                        "Replacement runtime exited during startup: {exit}"
                    ));
                    return Restart::restore(&self.layout, id, &error);
                }
                return if exit.success() {
                    Ok(())
                } else {
                    Err(format!("Replacement runtime exited with status {exit}").into())
                };
            }
            if std::time::Instant::now() >= deadline {
                drop(handoff_lease);
                return Err("The replacement runtime did not finish startup in time".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
}

pub(super) struct Restart {
    layout: Layout,
    id: String,
    // Retains the installation across exec until the new server takes its
    // regular lease. Installers cannot confuse startup with abandonment.
    #[cfg(unix)]
    inherited: Option<File>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) fn refuse_preparation_restart() -> Result<()> {
    if std::env::var_os(RESTART_ENV).is_some() {
        return Err(
            "First-open preparation cannot participate in installation restart handoff".into(),
        );
    }
    Ok(())
}

impl Restart {
    #[cfg(unix)]
    pub(super) fn from_environment() -> Result<Option<Self>> {
        let Some(descriptor) = RestartDescriptor::read()? else {
            return Ok(None);
        };
        let layout = Layout::user()?;
        let expected = fs::metadata(layout.root())?;
        let actual = descriptor.inspect()?;
        #[allow(clippy::unnecessary_cast)]
        if actual.st_dev as u64 != expected.dev() || actual.st_ino as u64 != expected.ino() {
            return Err("Installation restart descriptor belongs to another directory".into());
        }
        // SAFETY: exec transferred this private directory descriptor to the
        // new process; its identity was verified above, no other File owns it.
        let (id, lease) = unsafe { descriptor.take()? };
        Ok(Some(Self {
            layout,
            id,
            inherited: Some(lease),
        }))
    }

    #[cfg(windows)]
    pub(super) fn from_environment() -> Result<Option<Self>> {
        let Some(value) = std::env::var_os(RESTART_ENV) else {
            return Ok(None);
        };
        // SAFETY: called at process entry before the executor spawns worker threads.
        unsafe { std::env::remove_var(RESTART_ENV) };
        let id = value
            .into_string()
            .map_err(|_| "Invalid installation restart handoff")?;
        if id.is_empty() {
            return Err("Invalid installation restart handoff".into());
        }
        let layout = Layout::user()?;
        Ok(Some(Self { layout, id }))
    }

    pub(super) fn enrolled(&mut self) {
        #[cfg(unix)]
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

    pub(super) fn rollback(self, reason: &dyn std::error::Error) -> Result<()> {
        #[cfg(unix)]
        {
            let mut this = self;
            drop(this.inherited.take());
            Self::restore(&this.layout, &this.id, reason)
        }
        #[cfg(windows)]
        {
            Self::restore(&self.layout, &self.id, reason)
        }
    }

    fn restore(layout: &Layout, id: &str, reason: &dyn std::error::Error) -> Result<()> {
        let previous = layout.cancel_restart(id, &reason.to_string())?;
        tracing::warn!(%reason, "installation restart failed; restored the former installation");
        if let Some(previous) = previous {
            #[cfg(unix)]
            return Err(restart_command(&previous).exec().into());
            #[cfg(windows)]
            {
                spawn_detached(&mut restart_command(&previous))?;
                return Err("The replacement runtime failed to start".into());
            }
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

#[cfg(windows)]
fn spawn_detached(command: &mut Command) -> Result<std::process::Child> {
    use windows_sys::Win32::System::Threading::DETACHED_PROCESS;
    Ok(command
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?)
}

#[cfg(unix)]
pub(super) async fn supervisor_executable(executable: PathBuf) -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(selected) =
        svode_runtime::installed_source::select_packaged_linux_server(&executable).await?
    {
        return Ok(selected);
    }
    let Ok(layout) = Layout::user() else {
        return Ok(executable);
    };
    let active = layout.active_server_binary();
    if active.is_file()
        && (executable.starts_with(layout.root().join("runtimes"))
            || fs::canonicalize(&active).ok() == executable.canonicalize().ok())
    {
        Ok(active)
    } else {
        Ok(executable)
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn enter_selected_generation(replacing: bool) -> Result<()> {
    let executable = std::env::current_exe()?;
    if let Some(selected) =
        svode_runtime::installed_source::select_packaged_linux_server(&executable).await?
    {
        if replacing {
            return Err("The packaged server cannot take an immutable restart handoff".into());
        }
        return Err(restart_command(&selected).exec().into());
    }
    Ok(())
}

pub(super) fn inspect(lifecycle: Option<&LifecycleStatus>) -> Result<Value> {
    report(Layout::user()?.install_status()?, lifecycle)
}

fn report(
    installation: svode_install::InstallStatus,
    lifecycle: Option<&LifecycleStatus>,
) -> Result<Value> {
    let mut value = if let Some(lifecycle) = lifecycle {
        serde_json::to_value(lifecycle)?
    } else {
        json!({ "outcome": "not_running" })
    };
    if let (Some(pending), Some(lifecycle)) = (&installation.pending, lifecycle)
        && !pending.restarting
        && pending.error.is_none()
        && lifecycle.shutdown_fence.is_none()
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
    let blocked = !state["installation"]["pending"].is_null()
        && lifecycle.is_some_and(|status| {
            status.shutdown_fence.is_some() || status.stopping || !status.work.is_empty()
        });
    print_json(&state)?;
    Ok(if blocked {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_install::{InstallStatus, PendingUpdate, RuntimeKind, RuntimeRecord};

    #[test]
    fn cli_never_issues_a_confirmation_for_fenced_or_stopping_work() {
        let installation = || InstallStatus {
            active: None,
            active_id: None,
            pending: Some(PendingUpdate {
                id: "update".into(),
                candidate: RuntimeRecord {
                    kind: RuntimeKind::Desktop,
                    version: "2".into(),
                    binaries: None,
                    ssh_bridge: true,
                },
                restarting: false,
                confirmation_queued: false,
                error: None,
            }),
        };
        let mut status = Lifecycle::new(
            Default::default(),
            super::super::foreground_spec(Vec::new()).guarantees,
        )
        .status();
        let state = report(installation(), Some(&status)).unwrap();
        assert_eq!(
            state["updateConfirmation"],
            format!("update:{}", status.confirmation)
        );
        for cause in [
            "routine_execution_fenced",
            "routine_startup_recovery_fenced",
        ] {
            status.shutdown_fence = Some(cause.into());
            let state = report(installation(), Some(&status)).unwrap();
            assert_eq!(state["shutdownFence"], cause);
            assert!(state.get("updateConfirmation").is_none());
        }
        status.shutdown_fence = None;
        status.stopping = true;
        assert!(
            report(installation(), Some(&status))
                .unwrap()
                .get("updateConfirmation")
                .is_none()
        );
    }
}
