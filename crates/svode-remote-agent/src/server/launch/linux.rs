use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};
use tokio::process::Command;

use super::{
    MANAGED_ARGUMENT, PERMANENT_ARGUMENT, Result, replace_file, report, run, succeeded, uid,
};

pub(in crate::server) enum Manager {
    Systemd(Option<bool>),
    Detached,
}

impl Manager {
    pub(in crate::server) async fn detect() -> Result<Self> {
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

    pub(in crate::server) fn guarantees(&self) -> Guarantees {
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

    pub(in crate::server) async fn start(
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
            Self::Detached => spawn_detached(directory, binary, MANAGED_ARGUMENT, "demand.stderr"),
        }
    }

    pub(in crate::server) async fn from_registered(supervisor: Supervisor) -> Result<Self> {
        match supervisor {
            Supervisor::Systemd => match Self::detect().await? {
                manager @ Self::Systemd(_) => Ok(manager),
                Self::Detached => Err("The registered systemd user manager is unavailable".into()),
            },
            Supervisor::Detached => Ok(Self::Detached),
            _ => Err("The registered service does not belong to this platform".into()),
        }
    }

    pub(in crate::server) fn permanent_guarantees(&self) -> Guarantees {
        let mut guarantees = self.guarantees();
        guarantees.mode = RuntimeMode::Permanent;
        guarantees.boot_start = match self {
            Self::Systemd(Some(true)) => BootStart::WithoutLogin,
            Self::Systemd(Some(false)) => BootStart::AfterLogin,
            Self::Systemd(None) => BootStart::Unknown,
            Self::Detached => BootStart::NotStarted,
        };
        guarantees
    }

    pub(in crate::server) async fn start_permanent(
        &self,
        directory: &Path,
        installation_id: &str,
        binary: &Path,
        environment: &[(&str, OsString)],
    ) -> Result<()> {
        if matches!(self, Self::Detached) {
            return spawn_detached(directory, binary, PERMANENT_ARGUMENT, "service.stderr");
        }
        let unit = format!("svode-runtime-{installation_id}.service");
        let definition = unit_file(&unit)?;
        if !definition.try_exists()? {
            if let Some(parent) = definition.parent() {
                fs::create_dir_all(parent)?;
            }
            let content = unit_definition(binary, environment)?;
            replace_file(&definition, |file| file.write_all(content.as_bytes()))?;
        }
        user_systemctl(&["enable", "--now", &unit], "systemd service registration").await
    }

    pub(in crate::server) async fn remove_permanent(&self, installation_id: &str) -> Result<()> {
        if matches!(self, Self::Detached) {
            return Ok(());
        }
        let unit = format!("svode-runtime-{installation_id}.service");
        let definition = unit_file(&unit)?;
        if definition.try_exists()? {
            user_systemctl(&["disable", "--now", &unit], "systemd service removal").await?;
            fs::remove_file(definition)?;
        }
        user_systemctl(&["daemon-reload"], "systemd user reload").await
    }
}

fn spawn_detached(directory: &Path, binary: &Path, argument: &str, log: &str) -> Result<()> {
    let mut command = std::process::Command::new(binary);
    let stderr = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(log))?;
    command
        .arg(argument)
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
    // Reap if the independently served instance exits before the controller.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn unit_file(unit: &str) -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| path.join(".config"))
        })
        .ok_or("No absolute user configuration directory is available")?;
    Ok(config.join("systemd/user").join(unit))
}

fn quoted(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

fn unit_definition(binary: &Path, environment: &[(&str, OsString)]) -> Result<String> {
    let binary = binary.to_str().ok_or("Invalid executable path encoding")?;
    let mut unit = format!(
        "[Unit]\nDescription=Svode runtime\n[Service]\nType=exec\nExecStart={} {PERMANENT_ARGUMENT}\nRestart=on-failure\nRestartSec=2s\n",
        quoted(binary),
    );
    for (name, value) in environment {
        let value = value
            .to_str()
            .ok_or("Invalid service environment encoding")?;
        unit.push_str(&format!(
            "Environment={}\n",
            quoted(&format!("{name}={value}"))
        ));
    }
    unit.push_str("[Install]\nWantedBy=default.target\n");
    Ok(unit)
}

async fn user_systemctl(args: &[&str], action: &str) -> Result<()> {
    succeeded(
        run(Command::new("systemctl")
            .args(["--user", "--no-ask-password"])
            .args(args))
        .await?,
        action,
    )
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
    fn persistent_unit_follows_the_active_pointer_and_restarts_only_after_failure() {
        let binary = Path::new("/home/Agent % Site/.svode/current/bin/svode-remote-agent");
        let environment = [("HOME", OsString::from("/home/Agent % Site"))];
        let definition = unit_definition(binary, &environment).unwrap();
        assert!(definition.contains(concat!(
            "ExecStart=\"/home/Agent %% Site/.svode/current/bin/svode-remote-agent\" --serve-permanent\n",
            "Restart=on-failure\n"
        )));
        assert!(definition.contains("Environment=\"HOME=/home/Agent %% Site\"\n"));
        assert!(definition.ends_with("[Install]\nWantedBy=default.target\n"));
    }

    #[test]
    fn service_boot_and_logout_reflect_observed_linger() {
        for (manager, boot, logout, condition, action) in [
            (
                Manager::Systemd(Some(true)),
                BootStart::WithoutLogin,
                LoginSurvival::Yes,
                HostCondition::LingerEnabled,
                OwnerAction::ConnectExplicitly,
            ),
            (
                Manager::Systemd(Some(false)),
                BootStart::AfterLogin,
                LoginSurvival::No,
                HostCondition::LingerDisabled,
                OwnerAction::EnableLinger,
            ),
            (
                Manager::Systemd(None),
                BootStart::Unknown,
                LoginSurvival::Unknown,
                HostCondition::LingerUnknown,
                OwnerAction::CheckLinger,
            ),
            (
                Manager::Detached,
                BootStart::NotStarted,
                LoginSurvival::Unknown,
                HostCondition::NoUserManager,
                OwnerAction::ConfigureSupervisor,
            ),
        ] {
            let guarantees = manager.permanent_guarantees();
            assert_eq!(guarantees.mode, RuntimeMode::Permanent);
            assert_eq!(guarantees.boot_start, boot);
            assert_eq!(guarantees.last_logout, logout);
            assert_eq!(guarantees.condition, condition);
            assert_eq!(guarantees.action, action);
        }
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
