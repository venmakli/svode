use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};
use tokio::process::Command;

use super::{
    MANAGED_ARGUMENT, PERMANENT_ARGUMENT, Result, replace_file, report, run, succeeded, uid,
};

const LAUNCHCTL: &str = "/bin/launchctl";

pub(in crate::server) enum Manager {
    Aqua,
    Background,
}

impl Manager {
    pub(in crate::server) async fn detect() -> Result<Self> {
        let uid = uid();
        if launchctl_has(&format!("gui/{uid}")).await? {
            Ok(Self::Aqua)
        } else if launchctl_has(&format!("user/{uid}")).await? {
            Ok(Self::Background)
        } else {
            Err("The launchd user domain is unavailable. Sign in to the host and retry.".into())
        }
    }

    pub(in crate::server) fn guarantees(&self) -> Guarantees {
        match self {
            Self::Aqua => report(
                Supervisor::LaunchdAqua,
                LoginSurvival::No,
                HostCondition::GraphicalSession,
                OwnerAction::KeepGraphicalSession,
            ),
            Self::Background => report(
                Supervisor::LaunchdBackground,
                LoginSurvival::Yes,
                HostCondition::BackgroundSession,
                OwnerAction::ConnectExplicitly,
            ),
        }
    }

    pub(in crate::server) async fn from_registered(supervisor: Supervisor) -> Result<Self> {
        // The registered domain remains authoritative if the owner signs in
        // later through a different kind of session.
        match supervisor {
            Supervisor::LaunchdAqua => Ok(Self::Aqua),
            Supervisor::LaunchdBackground => Ok(Self::Background),
            _ => Err("The registered service does not belong to launchd".into()),
        }
    }

    pub(in crate::server) fn permanent_guarantees(&self) -> Guarantees {
        let mut guarantees = self.guarantees();
        guarantees.mode = RuntimeMode::Permanent;
        guarantees.boot_start = match self {
            Self::Aqua => BootStart::AfterLogin,
            Self::Background => BootStart::Unknown,
        };
        guarantees
    }

    pub(in crate::server) async fn start(
        &self,
        directory: &Path,
        installation_id: &str,
        binary: &Path,
        environment: &[(&str, OsString)],
    ) -> Result<()> {
        let label = format!("app.svode.demand.{installation_id}");
        self.start_job(directory, &label, binary, environment, false)
            .await
    }

    pub(in crate::server) async fn start_permanent(
        &self,
        directory: &Path,
        installation_id: &str,
        binary: &Path,
        environment: &[(&str, OsString)],
    ) -> Result<()> {
        let label = format!("app.svode.runtime.{installation_id}");
        self.start_job(directory, &label, binary, environment, true)
            .await
    }

    pub(in crate::server) async fn remove_permanent(&self, installation_id: &str) -> Result<()> {
        let label = format!("app.svode.runtime.{installation_id}");
        let (domain, _) = self.domain();
        let service = format!("{domain}/{label}");
        if launchctl_has(&service).await? {
            let output = run(Command::new(LAUNCHCTL).arg("bootout").arg(&service)).await?;
            if !output.status.success() && launchctl_has(&service).await? {
                succeeded(output, "launchd service removal")?;
            }
        }
        match fs::remove_file(permanent_definition(&label)?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn domain(&self) -> (String, &'static str) {
        let uid = uid();
        match self {
            Self::Aqua => (format!("gui/{uid}"), "Aqua"),
            Self::Background => (format!("user/{uid}"), "Background"),
        }
    }

    async fn start_job(
        &self,
        directory: &Path,
        label: &str,
        binary: &Path,
        environment: &[(&str, OsString)],
        permanent: bool,
    ) -> Result<()> {
        let (domain, session) = self.domain();
        let service = format!("{domain}/{label}");
        if !launchctl_has(&service).await? {
            let (plist, stderr) = if permanent {
                let plist = permanent_definition(label)?;
                if let Some(parent) = plist.parent() {
                    fs::create_dir_all(parent)?;
                }
                (plist, directory.join("service.stderr"))
            } else {
                (
                    directory.join("demand.plist"),
                    directory.join("demand.stderr"),
                )
            };
            write_definition(
                &plist,
                label,
                binary,
                environment,
                session,
                permanent,
                &stderr,
            )?;
            let result = run(Command::new(LAUNCHCTL)
                .arg("bootstrap")
                .arg(&domain)
                .arg(&plist))
            .await?;
            succeeded(result, "launchd runtime registration")?;
        }
        // kickstart without -k keeps an already running instance.
        succeeded(
            run(Command::new(LAUNCHCTL).arg("kickstart").arg(&service)).await?,
            "launchd runtime start",
        )
    }
}

fn permanent_definition(label: &str) -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or("HOME is unavailable")?;
    let home = PathBuf::from(home);
    if !home.is_absolute() {
        return Err("HOME is not absolute".into());
    }
    Ok(home
        .join("Library/LaunchAgents")
        .join(format!("{label}.plist")))
}

fn write_definition(
    path: &Path,
    label: &str,
    binary: &Path,
    environment: &[(&str, OsString)],
    session: &str,
    permanent: bool,
    stderr: &Path,
) -> Result<()> {
    let environment_variables = environment
        .iter()
        .map(|(name, value)| {
            Ok((
                *name,
                value
                    .to_str()
                    .ok_or("Invalid service environment encoding")?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let definition = LaunchAgent {
        label,
        program_arguments: [
            binary.to_str().ok_or("Invalid executable path encoding")?,
            if permanent {
                PERMANENT_ARGUMENT
            } else {
                MANAGED_ARGUMENT
            },
        ],
        environment_variables,
        limit_load_to_session_type: session,
        // The transient job must allow immediate explicit startup after idle.
        throttle_interval: if permanent { 5 } else { 1 },
        standard_error_path: stderr.to_str().ok_or("Invalid service log path encoding")?,
        run_at_load: permanent.then_some(true),
        keep_alive: permanent.then_some(KeepAlive {
            successful_exit: false,
        }),
    };
    replace_file(path, |file| {
        plist::to_writer_xml(file, &definition).map_err(io::Error::other)
    })?;
    Ok(())
}

async fn launchctl_has(target: &str) -> Result<bool> {
    let mut command = Command::new(LAUNCHCTL);
    command
        .arg("print")
        .arg(target)
        .stdout(std::process::Stdio::null());
    Ok(run(&mut command).await?.status.success())
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct LaunchAgent<'a> {
    label: &'a str,
    program_arguments: [&'a str; 2],
    environment_variables: BTreeMap<&'a str, &'a str>,
    limit_load_to_session_type: &'a str,
    throttle_interval: u32,
    standard_error_path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_at_load: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_alive: Option<KeepAlive>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct KeepAlive {
    successful_exit: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_agent_reports_aqua_and_ssh_only_guarantees() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fixture.plist");
        let binary = "/Users/fixt & Co/.svode/current/bin/svode-remote-agent";
        write_definition(
            &path,
            "app.svode.runtime.fixture",
            Path::new(binary),
            &[],
            "Background",
            true,
            &temp.path().join("fixture.log"),
        )
        .unwrap();
        let value = plist::Value::from_file(path).unwrap();
        let attributes = value.as_dictionary().unwrap();
        assert_eq!(attributes["RunAtLoad"].as_boolean(), Some(true));
        assert_eq!(
            attributes["KeepAlive"].as_dictionary().unwrap()["SuccessfulExit"].as_boolean(),
            Some(false)
        );
        let arguments = attributes["ProgramArguments"].as_array().unwrap();
        assert_eq!(arguments[0].as_string(), Some(binary));
        assert_eq!(arguments[1].as_string(), Some(PERMANENT_ARGUMENT));
        assert_eq!(
            Manager::Aqua.permanent_guarantees().boot_start,
            BootStart::AfterLogin
        );
        assert_eq!(
            Manager::Background.permanent_guarantees().boot_start,
            BootStart::Unknown
        );
    }

    #[test]
    fn launchd_configuration_is_transient_and_preserves_arguments() {
        let mut xml = Vec::new();
        plist::to_writer_xml(
            &mut xml,
            &LaunchAgent {
                label: "app.svode.demand.fixture",
                program_arguments: ["/Users/fixt & Co/svode-agent", MANAGED_ARGUMENT],
                environment_variables: BTreeMap::from([("HOME", "/Users/fixt & Co")]),
                limit_load_to_session_type: "Background",
                throttle_interval: 1,
                standard_error_path: "/tmp/fixture log",
                run_at_load: None,
                keep_alive: None,
            },
        )
        .unwrap();
        let value = plist::Value::from_reader_xml(xml.as_slice()).unwrap();
        let attributes = value.as_dictionary().unwrap();
        assert!(!attributes.contains_key("KeepAlive"));
        assert!(!attributes.contains_key("RunAtLoad"));
        assert_eq!(
            attributes["ThrottleInterval"].as_unsigned_integer(),
            Some(1)
        );
        assert_eq!(
            attributes["LimitLoadToSessionType"].as_string(),
            Some("Background")
        );
        assert_eq!(
            attributes["ProgramArguments"].as_array().unwrap()[0].as_string(),
            Some("/Users/fixt & Co/svode-agent")
        );
        assert_eq!(
            Manager::Background.guarantees().last_logout,
            LoginSurvival::Yes
        );
        assert_eq!(Manager::Aqua.guarantees().last_logout, LoginSurvival::No);
    }
}
