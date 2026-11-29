use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;

use svode_runtime::lifecycle::{Guarantees, HostCondition, LoginSurvival, OwnerAction, Supervisor};
use tokio::process::Command;

use super::{MANAGED_ARGUMENT, Result, report, run, succeeded, uid};

pub(super) enum Manager {
    Systemd(Option<bool>),
    Detached,
}

impl Manager {
    pub(super) async fn detect() -> Result<Self> {
        let manager = run(Command::new("systemctl")
            .args(["--user", "show-environment"])
            .stdout(Stdio::null()))
        .await;
        match manager {
            Ok(output) if output.status.success() => {
                let probe = run(Command::new("loginctl")
                    .arg("show-user")
                    .arg(uid().to_string())
                    .args(["--property=Linger", "--value"]))
                .await;
                let linger = probe
                    .ok()
                    .filter(|output| output.status.success())
                    .and_then(
                        |output| match String::from_utf8_lossy(&output.stdout).trim() {
                            "yes" => Some(true),
                            "no" => Some(false),
                            _ => None,
                        },
                    );
                Ok(Self::Systemd(linger))
            }
            _ => {
                let init = fs::read_to_string("/proc/1/comm")?;
                let user_runtime = std::env::var_os("XDG_RUNTIME_DIR")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| format!("/run/user/{}", uid()).into());
                if init.trim() == "systemd"
                    || Path::new("/run/systemd/system").try_exists()?
                    || user_runtime.join("systemd/private").try_exists()?
                {
                    return Err("The systemd user manager could not be reached. Sign in and verify systemctl --user before retrying.".into());
                }
                Ok(Self::Detached)
            }
        }
    }

    pub(super) fn guarantees(&self) -> Guarantees {
        match self {
            Self::Systemd(Some(true)) => report(
                Supervisor::Systemd,
                LoginSurvival::Yes,
                HostCondition::LingerEnabled,
                OwnerAction::ConnectExplicitly,
            ),
            Self::Systemd(Some(false)) => report(
                Supervisor::Systemd,
                LoginSurvival::No,
                HostCondition::LingerDisabled,
                OwnerAction::EnableLinger,
            ),
            Self::Systemd(None) => report(
                Supervisor::Systemd,
                LoginSurvival::Unknown,
                HostCondition::LingerUnknown,
                OwnerAction::CheckLinger,
            ),
            Self::Detached => report(
                Supervisor::Detached,
                LoginSurvival::Unknown,
                HostCondition::NoUserManager,
                OwnerAction::ConfigureSupervisor,
            ),
        }
    }

    pub(super) async fn start(
        &self,
        directory: &Path,
        installation_id: &str,
        binary: &Path,
        environment: &[(&str, OsString)],
    ) -> Result<()> {
        match self {
            Self::Systemd(_) => {
                let mut command = transient_service(installation_id, binary, environment);
                succeeded(run(&mut command).await?, "systemd user runtime start")
            }
            Self::Detached => {
                let mut command = std::process::Command::new(binary);
                let stderr = OpenOptions::new()
                    .append(true)
                    .create(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(directory.join("demand.stderr"))?;
                command
                    .arg(MANAGED_ARGUMENT)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(stderr);
                // SAFETY: setsid is async-signal-safe in the child before exec.
                unsafe {
                    command.pre_exec(|| {
                        if libc::setsid() < 0 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                let mut child = command.spawn()?;
                // A short-lived controller may exit while its independent child
                // continues. Reap the child if it fails before readiness.
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                Ok(())
            }
        }
    }
}

fn transient_service(
    installation_id: &str,
    binary: &Path,
    environment: &[(&str, OsString)],
) -> Command {
    let mut command = Command::new("systemd-run");
    command
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--no-ask-password",
            "--property=Type=exec",
        ])
        .arg(format!("--unit=svode-demand-{installation_id}.service"));
    for (name, value) in environment {
        let mut arg = OsString::from(format!("--setenv={name}="));
        arg.push(value);
        command.arg(arg);
    }
    // systemd-run transmits the executable separately from argv over D-Bus.
    // Project paths stay in the private launch specification, outside argv
    // expansion by systemd. The managed argument is a fixed literal.
    command.arg("--").arg(binary).arg(MANAGED_ARGUMENT);
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_runtime::lifecycle::BootStart;

    #[test]
    fn user_service_invocation_keeps_literal_paths_out_of_expanded_arguments() {
        let binary = Path::new("/home/agent $site%name/svode-remote-agent");
        let environment = [("HOME", OsString::from("/home/agent $site%name"))];
        let command = transient_service("fixture", binary, &environment);
        let args = command.as_std().get_args().collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                "--user",
                "--quiet",
                "--collect",
                "--no-ask-password",
                "--property=Type=exec",
                "--unit=svode-demand-fixture.service",
                "--setenv=HOME=/home/agent $site%name",
                "--",
                "/home/agent $site%name/svode-remote-agent",
                MANAGED_ARGUMENT,
            ]
        );
    }

    #[test]
    fn demand_boot_is_independent_of_linger() {
        for (manager, expected) in [
            (Manager::Systemd(Some(true)), LoginSurvival::Yes),
            (Manager::Systemd(Some(false)), LoginSurvival::No),
            (Manager::Systemd(None), LoginSurvival::Unknown),
            (Manager::Detached, LoginSurvival::Unknown),
        ] {
            let guarantees = manager.guarantees();
            assert_eq!(guarantees.last_logout, expected);
            assert_eq!(guarantees.boot_start, BootStart::NotStarted);
        }
    }
}
