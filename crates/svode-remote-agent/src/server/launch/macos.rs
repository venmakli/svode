use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::Path;

use serde::Serialize;
use svode_runtime::lifecycle::{Guarantees, HostCondition, LoginSurvival, OwnerAction, Supervisor};
use tokio::process::Command;

use super::{MANAGED_ARGUMENT, Result, replace_file, report, run, succeeded, uid};

const LAUNCHCTL: &str = "/bin/launchctl";

pub(super) enum Manager {
    Aqua,
    Background,
}

impl Manager {
    pub(super) async fn detect() -> Result<Self> {
        let uid = uid();
        if launchctl_has(&format!("gui/{uid}")).await? {
            Ok(Self::Aqua)
        } else if launchctl_has(&format!("user/{uid}")).await? {
            Ok(Self::Background)
        } else {
            Err("The launchd user domain is unavailable. Sign in to the host and retry.".into())
        }
    }

    pub(super) fn guarantees(&self) -> Guarantees {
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

    pub(super) async fn start(
        &self,
        directory: &Path,
        installation_id: &str,
        binary: &Path,
        environment: &[(&str, OsString)],
    ) -> Result<()> {
        let uid = uid();
        let (domain, session) = match self {
            Self::Aqua => (format!("gui/{uid}"), "Aqua"),
            Self::Background => (format!("user/{uid}"), "Background"),
        };
        let label = format!("app.svode.demand.{installation_id}");
        let service = format!("{domain}/{label}");

        if !launchctl_has(&service).await? {
            let plist = directory.join("demand.plist");
            let stderr = directory.join("demand.stderr");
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
                label: &label,
                program_arguments: [
                    binary.to_str().ok_or("Invalid executable path encoding")?,
                    MANAGED_ARGUMENT,
                ],
                environment_variables,
                limit_load_to_session_type: session,
                // This inactive job is kicked explicitly after its previous
                // instance retires. The default throttle is ten seconds.
                throttle_interval: 1,
                standard_error_path: stderr.to_str().ok_or("Invalid service log path encoding")?,
            };
            replace_file(&plist, |file| {
                plist::to_writer_xml(file, &definition).map_err(io::Error::other)
            })?;
            let result = run(Command::new(LAUNCHCTL)
                .arg("bootstrap")
                .arg(&domain)
                .arg(&plist))
            .await?;
            succeeded(result, "launchd runtime registration")?;
        }
        // A loaded job is transient and starts only on this explicit request.
        // kickstart without -k leaves an already running job alone.
        succeeded(
            run(Command::new(LAUNCHCTL).arg("kickstart").arg(&service)).await?,
            "launchd runtime start",
        )
    }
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
