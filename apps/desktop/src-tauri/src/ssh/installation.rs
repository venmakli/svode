//! Explicit installation actions in the Desktop's interactive SSH session.
//! The installer and its version/owner policies remain in svode-install.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use svode_install::InstallError;
use svode_install::archive::StandaloneTarget;
pub(super) use svode_install::host_inspection::InstallOffer;
use svode_install::host_inspection::{
    HostInspection, HostInstallation, RuntimeKind, install_offer,
};
use svode_install::portable_inspection::supported_target;
use svode_runtime::lifecycle::ActiveWork;
use tauri::AppHandle;

const INSTALLER: &str = include_str!("../../../../../scripts/install.sh");
const STATUS_MARKER: &[u8] = b"SVODE-UPDATE-STATUS-1\n";

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Action {
    Refresh,
    Connect,
    ConfirmProfile {
        profile: svode_core::runtime::identity::ParticipantProfile,
    },
    SelectProject {
        selection: svode_runtime::project_open::ProjectSelection,
    },
    ListProjects,
    ProvisionProject {
        request: super::inspection::ProvisionRequest,
    },
    SaveProvisionCredentials {
        submission: ProvisionCredentialSubmission,
    },
    CheckProvisionCredentials {
        request: super::inspection::ProvisionRequest,
        #[serde(rename = "planId")]
        plan_id: String,
    },
    CancelProvisionCredentials,
    CheckProvision {
        key: svode_protocol::OperationKey,
    },
    ForgetProvision {
        key: svode_protocol::OperationKey,
    },
    Install {
        archive: PathBuf,
    },
    UpdateStatus,
    ConfirmUpdate {
        confirmation: String,
    },
    StopMachine {
        confirmation: String,
    },
    SetMachineMode {
        mode: svode_runtime::lifecycle::RuntimeMode,
        confirmation: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ProvisionCredentialSubmission {
    pub(super) plan_id: String,
    pub(super) username: String,
    pub(super) password: String,
}
impl std::fmt::Debug for ProvisionCredentialSubmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProvisionCredentialSubmission([redacted])")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateWork {
    #[serde(default)]
    pub work: Vec<ActiveWork>,
    pub update_confirmation: Option<String>,
}

pub(super) fn offer(report: &HostInspection, version: &str) -> Option<InstallOffer> {
    supported_target(report)?;
    install_offer(report, version)
}

pub(super) fn has_bridge(report: &HostInspection) -> bool {
    matches!(&report.installation, HostInstallation::Installed { active, .. } if active.ssh_bridge)
}

pub(super) fn desktop_owned(report: &HostInspection) -> bool {
    matches!(&report.installation, HostInstallation::Installed { active, .. } if active.kind == RuntimeKind::Desktop)
}

pub(super) fn can_upgrade(report: &HostInspection, version: &str) -> bool {
    supported_target(report).is_some()
        && svode_install::host_inspection::negotiated_upgrade_offer(report, version).is_some()
}

pub(super) fn host_too_old(error: &svode_runtime::channel::ChannelError) -> bool {
    use svode_protocol::Rejection;
    use svode_runtime::channel::ChannelError;
    matches!(error, ChannelError::Rejected(Rejection::IncompatibleGenerations { client, runtime }) if runtime.max < client.min)
        || matches!(
            error,
            ChannelError::Rejected(Rejection::OwnerIdentityUnavailable)
        )
}

pub(super) fn pending_standalone(report: &HostInspection) -> bool {
    supported_target(report).is_some()
        && matches!(&report.installation,
        HostInstallation::Installed { active, pending: Some(pending) }
        if active.kind == RuntimeKind::Standalone
            && pending.candidate.kind == RuntimeKind::Standalone
            && !pending.restarting
            && pending.error.is_none())
}

pub(super) struct Verified {
    pub bytes: Vec<u8>,
    pub sha256: String,
}

pub(super) async fn verified(
    app: &AppHandle,
    archive: PathBuf,
    target: StandaloneTarget,
) -> Result<Verified, InstallError> {
    // Consume the bytes before returning from the existing verified delivery
    // boundary. The remote transfer never reopens the selected path.
    let (tx, rx) = tokio::sync::oneshot::channel();
    super::deliver_standalone_archive(app, archive, target, |verified| {
        tx.send(Verified {
            bytes: verified.bytes().to_vec(),
            sha256: verified.sha256().to_owned(),
        })
        .map_err(|_| {
            InstallError::new("ARCHIVE_DELIVERY_FAILED", "The installation attempt ended.")
        })
    })
    .await?;
    rx.await.map_err(|_| {
        InstallError::new(
            "ARCHIVE_DELIVERY_FAILED",
            "The verified archive is unavailable.",
        )
    })
}

pub(super) fn install_command(archive_digest: &str, consent: &str) -> String {
    debug_assert!(
        archive_digest.len() == 64 && archive_digest.bytes().all(|b| b.is_ascii_hexdigit())
    );
    debug_assert!(consent.len() == 64 && consent.bytes().all(|b| b.is_ascii_hexdigit()));
    format!(
        "/bin/sh -c {} -- --delivered-stdin {archive_digest} {consent}",
        super::quote_script(INSTALLER)
    )
}

pub(super) fn status_command() -> String {
    super::server_command(r#"printf "SVODE-UPDATE-STATUS-1\n"; "#, "status")
}

pub(super) fn update_command(confirmation: &str) -> Option<String> {
    // The runtime's confirmation identifies a candidate, instance and work
    // inventory. Never interpret data returned by the host as shell syntax.
    if confirmation.is_empty()
        || confirmation.len() > 512
        || !confirmation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-:/.+".contains(&b))
    {
        return None;
    }
    Some(format!(
        r#"{} -- {confirmation}"#,
        super::server_command("", r#"update --confirm "$1""#)
    ))
}

pub(super) fn parse_work(bytes: &[u8]) -> Result<UpdateWork, InstallError> {
    let error = || {
        InstallError::new(
            "UPDATE_STATUS_INVALID",
            "Could not read the host's update status.",
        )
    };
    let offset = bytes
        .split_inclusive(|b| *b == b'\n')
        .scan(0, |offset, line| {
            *offset += line.len();
            Some((line, *offset))
        })
        .find_map(|(line, end)| (line == STATUS_MARKER && end <= 64 * 1024).then_some(end))
        .ok_or_else(error)?;
    let work: UpdateWork = serde_json::from_slice(&bytes[offset..]).map_err(|_| error())?;
    if work
        .update_confirmation
        .as_ref()
        .is_some_and(|token| update_command(token).is_none())
    {
        return Err(error());
    }
    Ok(work)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_confirmation_is_never_shell_syntax_and_status_has_a_boundary() {
        assert!(update_command("standalone-0.0.11:abc/42").is_some());
        assert!(update_command("$(touch file)").is_none());
        assert!(update_command("host\ncommand").is_none());
        let report = parse_work(b"login noise\nSVODE-UPDATE-STATUS-1\n{\"work\":[],\"updateConfirmation\":\"standalone-0.0.11:abc/42\"}\n").unwrap();
        assert_eq!(
            report.update_confirmation.as_deref(),
            Some("standalone-0.0.11:abc/42")
        );
        assert!(parse_work(b"{}").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn trusted_installer_checks_stream_before_unpacking() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let home = tempfile::tempdir().unwrap();
        let mut process = Command::new("/bin/sh")
            .args(["-c", &install_command(&"0".repeat(64), &"a".repeat(64))])
            .env("HOME", home.path())
            .env("TMPDIR", home.path())
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        process
            .stdin
            .take()
            .unwrap()
            .write_all(b"substituted archive")
            .unwrap();
        let output = process.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("SHA-256 mismatch"));
        assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
    }
}
