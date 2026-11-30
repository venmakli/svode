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
