//! Read-only installation inspection for the step before consent.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeKind {
    Desktop,
    Standalone,
}

/// `runtime.json` of a runtime directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeRecord {
    pub kind: RuntimeKind,
    pub version: String,
    /// Directory of the desktop app binaries that a desktop runtime links to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binaries: Option<PathBuf>,
    /// Older installations predate the stdio bridge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssh_bridge: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingUpdate {
    pub id: String,
    pub candidate: RuntimeRecord,
    pub restarting: bool,
    pub confirmation_queued: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInspection {
    pub account: String,
    pub operating_system: String,
    pub architecture: String,
    pub installation: HostInstallation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HostInstallation {
    Absent,
    Installed {
        active: RuntimeRecord,
        pending: Option<PendingUpdate>,
    },
    Unknown {
        code: String,
        reason: String,
    },
}

#[cfg(unix)]
pub fn inspect_host() -> Result<HostInspection, crate::InstallError> {
    use std::process::{Command, Stdio};

    use crate::{InstallError, Layout};

    // The login account comes from the process's effective UID, not USER or LOGNAME.
    let id = Command::new("/usr/bin/id")
        .arg("-un")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| InstallError::new("HOST_ACCOUNT_UNAVAILABLE", error.to_string()))?;
    let account = std::str::from_utf8(&id.stdout)
        .ok()
        .map(str::trim_end)
        .filter(|account| id.status.success() && !account.is_empty())
        .ok_or_else(|| {
            InstallError::new(
                "HOST_ACCOUNT_UNAVAILABLE",
                "Could not identify the login account",
            )
        })?;
    let installation = Layout::user()
        .and_then(|layout| layout.inspect_installation())
        .unwrap_or_else(|error| HostInstallation::Unknown {
            code: error.code.to_owned(),
            reason: error.message,
        });

    Ok(HostInspection {
        account: account.to_owned(),
        operating_system: std::env::consts::OS.to_owned(),
        architecture: host_architecture().to_owned(),
        installation,
    })
}

#[cfg(unix)]
fn host_architecture() -> &'static str {
    // An Intel installer under Rosetta should still select the native bundle.
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    if std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.optional.arm64"])
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii() == b"1")
    {
        return "aarch64";
    }

    std::env::consts::ARCH
}

use crate::InstallError;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Waiting,
    Retiring,
    Booting,
    Failed,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Pending {
    pub candidate: String,
    pub previous: Option<String>,
    pub standalone: Option<String>,
    pub phase: Phase,
    #[serde(default)]
    pub confirmation: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

impl Pending {
    pub(crate) fn report(self, candidate: RuntimeRecord) -> PendingUpdate {
        PendingUpdate {
            id: self.candidate,
            candidate,
            restarting: matches!(self.phase, Phase::Retiring | Phase::Booting),
            confirmation_queued: self.confirmation.is_some(),
            error: self.error,
        }
    }
}

pub(crate) struct RuntimeEvidence {
    pub record: RuntimeRecord,
    pub has_cli: bool,
    pub has_mcp: bool,
    pub has_payload: bool,
    pub has_remote_agent: bool,
}

impl RuntimeEvidence {
    fn validate(self) -> Result<RuntimeRecord, InstallError> {
        semver::Version::parse(&self.record.version).map_err(|error| {
            InstallError::new(
                "INVALID_RUNTIME",
                format!("Invalid Svode version {}: {error}", self.record.version),
            )
        })?;
        if (self.record.kind == RuntimeKind::Desktop) != self.record.binaries.is_some()
            || !self.has_cli
            || !self.has_mcp
            || !self.has_payload
            || (self.record.ssh_bridge && !self.has_remote_agent)
        {
            return Err(InstallError::new(
                "INVALID_RUNTIME",
                "The installed bundle is incomplete",
            ));
        }
        Ok(self.record)
    }
}

/// The inspection policy has one owner. Its input can be read on the host
/// while holding the installation lock or collected through a read-only SSH
/// probe before this version of the launcher exists on the host.
pub(crate) trait InspectionSource {
    fn is_empty(&self) -> Result<bool, InstallError>;
    fn check_not_project(&self) -> Result<(), InstallError>;
    fn link(&self, name: &str) -> Result<String, InstallError>;
    fn pending(&self) -> Result<Option<Pending>, InstallError>;
    fn runtime(&self, id: &str) -> Result<RuntimeEvidence, InstallError>;
}

pub(crate) fn update_in_progress() -> InstallError {
    InstallError::new(
        "INSTALL_UPDATE_IN_PROGRESS",
        "The installed runtime is restarting. Check the installation state and retry.",
    )
}

pub(crate) fn inspect_installation(
    source: &impl InspectionSource,
) -> Result<HostInstallation, InstallError> {
    if source.is_empty()? {
        return Ok(HostInstallation::Absent);
    }
    source.check_not_project()?;
    let pending = source.pending()?;
    if pending
        .as_ref()
        .is_some_and(|pending| matches!(pending.phase, Phase::Retiring | Phase::Booting))
    {
        return Err(update_in_progress());
    }
    fn runtime(source: &impl InspectionSource, id: &str) -> Result<RuntimeRecord, InstallError> {
        if !(id.starts_with("standalone-") || id.starts_with("desktop-"))
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        {
            return Err(InstallError::new(
                "INVALID_RUNTIME",
                "Unrecognized installation link",
            ));
        }
        source.runtime(id)?.validate()
    }
    let active_id = source.link("current")?;
    let active = runtime(source, &active_id)?;
    if active.kind == RuntimeKind::Standalone {
        let standalone_id = source.link("standalone")?;
        runtime(source, &standalone_id)?;
        if active_id != standalone_id {
            return Err(update_in_progress());
        }
    }
    let pending = pending
        .map(|pending| {
            if pending.previous.as_deref() != Some(active_id.as_str()) {
                return Err(update_in_progress());
            }
            let candidate = runtime(source, &pending.candidate)?;
            Ok(pending.report(candidate))
        })
        .transpose()?;
    Ok(HostInstallation::Installed { active, pending })
}
