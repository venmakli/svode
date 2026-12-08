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
    /// Origin directory of the Desktop app binaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binaries: Option<PathBuf>,
    /// Older installations predate the stdio bridge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssh_bridge: bool,
    /// Immutable migration identity present only on receipt-bound
    /// generations. Absence retains the ordinary historical record shape.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_lineage"
    )]
    pub legacy_lineage_sha256: Option<String>,
}

/// The public inspection record remains unchanged. Older readers ignore the
/// extra content identity; legacy link-only and standalone records lack it.
#[derive(Serialize, Deserialize)]
pub(crate) struct StoredRuntime {
    #[serde(flatten)]
    pub(crate) record: RuntimeRecord,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "imageSha256"
    )]
    pub(crate) image_sha256: Option<String>,
}

pub(crate) const MAX_RUNTIME_RECORD_BYTES: usize = 64 * 1024;

fn deserialize_present_lineage<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let lineage = String::deserialize(deserializer)?;
    crate::legacy_transition::validate_digest(&lineage).map_err(serde::de::Error::custom)?;
    if lineage == crate::legacy_transition::UNSEALED_CONTINUITY {
        return Err(serde::de::Error::custom("Invalid legacy migration lineage"));
    }
    Ok(Some(lineage))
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
    inspect_host_with(|| crate::Layout::user()?.inspect_installation())
}

/// Produce the same report with a caller-held installation transaction.
#[cfg(unix)]
pub(crate) fn inspect_host_with(
    installation: impl FnOnce() -> Result<HostInstallation, crate::InstallError>,
) -> Result<HostInspection, crate::InstallError> {
    use std::process::{Command, Stdio};

    use crate::InstallError;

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
    let installation = installation().unwrap_or_else(|error| HostInstallation::Unknown {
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

/// A consent is tied to the exact account, platform and installation shown to
/// the user. Both inspection sources serialize the same typed report.
pub fn consent_digest(report: &HostInspection) -> Result<String, InstallError> {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(report)
        .map_err(|error| InstallError::new("HOST_INSPECTION_INVALID", error.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

/// A clean host or an explicitly approved standalone upgrade. An unknown
/// or Desktop-owned installation cannot authorize a standalone write.
pub fn can_deliver(report: &HostInspection) -> bool {
    match &report.installation {
        HostInstallation::Absent => true,
        HostInstallation::Installed { active, pending } => {
            active.legacy_lineage_sha256.is_none()
                && active.kind == RuntimeKind::Standalone
                && !pending.as_ref().is_some_and(|p| {
                    p.candidate.kind == RuntimeKind::Desktop
                        || p.candidate.legacy_lineage_sha256.is_some()
                })
        }
        HostInstallation::Unknown { .. } => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallOffer {
    Install,
    Update,
}

/// A pre-bridge standalone newer than this client cannot be replaced with
/// its older bundle. Bridge-capable installations negotiate in the handshake.
pub fn legacy_upgrade_would_downgrade(report: &HostInspection, client_version: &str) -> bool {
    let Ok(selected) = semver::Version::parse(client_version) else {
        return true;
    };
    matches!(&report.installation, HostInstallation::Installed { active, .. }
        if active.kind == RuntimeKind::Standalone && !active.ssh_bridge
            && semver::Version::parse(&active.version).is_ok_and(|active| selected.cmp_precedence(&active).is_lt()))
}

/// The pre-handshake inspection can recognize a clean or pre-bridge host.
/// A bridged host negotiates compatibility before an update is requested.
pub fn install_offer(report: &HostInspection, client_version: &str) -> Option<InstallOffer> {
    if semver::Version::parse(client_version).is_err() || !can_deliver(report) {
        return None;
    }
    match &report.installation {
        HostInstallation::Absent => Some(InstallOffer::Install),
        HostInstallation::Installed { active, .. } if !active.ssh_bridge => {
            negotiated_upgrade_offer(report, client_version)
        }
        _ => None,
    }
}

/// Only after negotiation proves that the protocol is too old may a
/// bridge-capable host enter the same explicit standalone update gate.
pub fn negotiated_upgrade_offer(
    report: &HostInspection,
    client_version: &str,
) -> Option<InstallOffer> {
    let selected = semver::Version::parse(client_version).ok()?;
    if !can_deliver(report) {
        return None;
    }
    match &report.installation {
        HostInstallation::Installed { active, pending }
            if pending.as_ref().is_none_or(|p| p.error.is_some())
                && semver::Version::parse(&active.version)
                    .is_ok_and(|active| selected.cmp_precedence(&active).is_ge()) =>
        {
            Some(InstallOffer::Update)
        }
        _ => None,
    }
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

mod historical_standby;
pub(crate) use historical_standby::HistoricalStandbyAdjustment;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
pub(crate) use historical_standby::HistoricalStandbyTemporary;
#[cfg(test)]
pub(crate) use historical_standby::fixture_adjusted_pending;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) use historical_standby::{
    HistoricalStandbyFile, HistoricalStandbyLaunchers, HistoricalStandbyRuntime,
    HistoricalStandbySelection, HistoricalStandbyState,
};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Waiting,
    Retiring,
    Booting,
    Failed,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pending {
    pub candidate: String,
    pub previous: Option<String>,
    pub standalone: Option<String>,
    pub phase: Phase,
    #[serde(default)]
    pub confirmation: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub historical_restart_origin: Option<Box<HistoricalRestartOrigin>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "historical_standby::deserialize_present"
    )]
    pub historical_standby_adjustment: Option<Box<HistoricalStandbyAdjustment>>,
}

/// Exact nonsecret witness in a historical Booting journal. Merely reading
/// this record cannot reconstruct its anonymous inherited capability.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoricalRestartOrigin {
    pub pid: u32,
    pub root_fd: i32,
    pub root: crate::legacy_transition::PhysicalDirectory,
    pub channel_fd: i32,
    pub channel_device: u64,
    pub channel_inode: u64,
    pub digest: String,
}

impl HistoricalRestartOrigin {
    fn validate(&self) -> Result<(), InstallError> {
        if self.pid == 0
            || self.root_fd < 3
            || self.channel_fd < 3
            || self.root_fd == self.channel_fd
            || self.root.inode == 0
            || self.channel_inode == 0
        {
            return Err(legacy_completion_unverified());
        }
        crate::legacy_transition::validate_digest(&self.digest)
            .map_err(|_| legacy_completion_unverified())
    }
}

/// The one pending installation record has two mutually exclusive forms.
#[derive(Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum PendingJournal {
    Ordinary(Pending),
    Legacy(Box<crate::legacy_transition::LegacyPendingRecord>),
}

// The exact validated catalog is stored as a JSON string, which can at
// most double its valid UTF-8 JSON bytes through escaping. Leave a small
// separate overhead for the original journal and the receipt metadata.
pub(crate) const MAX_PENDING_JOURNAL_BYTES: usize =
    2 * crate::release_catalog::MAX_CATALOG_BYTES + 64 * 1024;

impl PendingJournal {
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, InstallError> {
        if bytes.len() > MAX_PENDING_JOURNAL_BYTES {
            return Err(crate::InstallError::new(
                "INSTALL_UPDATE_INVALID",
                "The pending installation journal is too large",
            ));
        }
        fn invalid(error: serde_json::Error) -> InstallError {
            InstallError::new("INSTALL_UPDATE_INVALID", error.to_string())
        }
        let value: serde_json::Value = serde_json::from_slice(bytes).map_err(invalid)?;
        if value.get("legacy_transition").is_some() {
            // Parse the original bytes again, so duplicate fields and mixed
            // ordinary/legacy envelopes are rejected, never downgraded.
            let record: crate::legacy_transition::LegacyPendingRecord =
                serde_json::from_slice(bytes).map_err(|_| {
                    crate::InstallError::new(
                        "INSTALL_UPDATE_INVALID",
                        "The legacy transition journal is malformed or unrecognized",
                    )
                })?;
            record.legacy_transition.validate()?;
            Ok(Self::Legacy(Box::new(record)))
        } else {
            // Preserve ordinary readers' tolerance for unrelated extra
            // metadata, except the explicitly reserved historical origin.
            let pending: Pending = serde_json::from_slice(bytes).map_err(invalid)?;
            // A reserved historical field may never downgrade to absence
            // (including an explicit null or a non-Booting record).
            if value.get("historical_restart_origin").is_some() {
                let origin = pending
                    .historical_restart_origin
                    .as_ref()
                    .filter(|_| pending.phase == Phase::Booting)
                    .ok_or_else(legacy_completion_unverified)?;
                origin.validate()?;
            }
            if value.get("historical_standby_adjustment").is_some() {
                pending
                    .historical_standby_adjustment
                    .as_deref()
                    .ok_or_else(legacy_completion_unverified)?
                    .validate(&pending)?;
            }
            Ok(Self::Ordinary(pending))
        }
    }

    pub(crate) fn ordinary(self) -> Result<Pending, InstallError> {
        match self {
            Self::Ordinary(pending)
                if pending.historical_restart_origin.is_none()
                    && pending.historical_standby_adjustment.is_none() =>
            {
                Ok(pending)
            }
            Self::Ordinary(_) => Err(legacy_completion_unverified()),
            Self::Legacy(_) => Err(legacy_transition_pending()),
        }
    }
}

pub(crate) const LEGACY_TRANSITION_PENDING: &str = "INSTALL_LEGACY_TRANSITION_PENDING";

pub(crate) fn legacy_transition_pending() -> InstallError {
    InstallError::new(
        LEGACY_TRANSITION_PENDING,
        "A legacy installation transition is pending. Its recorded progress is not activation evidence.",
    )
}

pub(crate) fn legacy_completion_unverified() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_COMPLETION_UNVERIFIED",
        "Legacy installation completion or migration lineage is unavailable or unverified",
    )
}

impl Pending {
    pub(crate) fn confirm(&mut self, confirmation: String) {
        self.confirmation = Some(confirmation);
    }

    pub(crate) fn fail(&mut self, error: &InstallError) {
        self.fail_reason(error.to_string());
    }

    pub(crate) fn fail_reason(&mut self, reason: String) {
        self.phase = Phase::Failed;
        self.confirmation = None;
        self.historical_restart_origin = None;
        self.error = Some(reason);
    }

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

/// The installing host supplies its package validation and durable write;
/// the serving runtime supplies the existing admission fence. Neither a
/// stale confirmation nor an incomplete staged package can retire the owner.
pub(crate) fn reserve_update(
    mut pending: Pending,
    validate: impl FnOnce(&Pending) -> Result<(), InstallError>,
    mut persist: impl FnMut(&Pending) -> Result<(), InstallError>,
    decide: impl FnOnce(Option<&str>) -> bool,
    has_work: impl FnOnce() -> bool,
) -> Result<Option<String>, InstallError> {
    if pending.phase != Phase::Waiting || (pending.confirmation.is_none() && has_work()) {
        return Ok(None);
    }
    if let Err(error) = validate(&pending) {
        pending.fail(&error);
        persist(&pending)?;
        return Err(error);
    }
    pending.phase = Phase::Retiring;
    persist(&pending)?;
    if decide(pending.confirmation.as_deref()) {
        Ok(Some(pending.candidate))
    } else {
        pending.phase = Phase::Waiting;
        pending.confirmation = None;
        persist(&pending)?;
        Ok(None)
    }
}

pub(crate) struct RuntimeEvidence {
    pub record: RuntimeRecord,
    pub has_cli: bool,
    pub has_mcp: bool,
    pub has_payload: bool,
    pub has_server: bool,
}

impl RuntimeEvidence {
    fn validate(self) -> Result<RuntimeRecord, InstallError> {
        if self.record.legacy_lineage_sha256.is_some() {
            return Err(legacy_transition_pending());
        }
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
            || (self.record.ssh_bridge && !self.has_server)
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

pub(crate) fn is_runtime_id(id: &str) -> bool {
    (id.starts_with("standalone-") || id.starts_with("desktop-"))
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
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
        if !is_runtime_id(id) {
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

#[cfg(test)]
mod consent_tests {
    use super::*;

    #[test]
    fn negotiation_not_build_number_controls_a_bridge_capable_host() {
        let mut report = HostInspection {
            account: "owner".into(),
            operating_system: "linux".into(),
            architecture: "x86_64".into(),
            installation: HostInstallation::Absent,
        };
        assert_eq!(install_offer(&report, "1.0.0"), Some(InstallOffer::Install));
        let record = |kind, bridge| RuntimeRecord {
            kind,
            version: "2.0.0".into(),
            binaries: None,
            ssh_bridge: bridge,
            legacy_lineage_sha256: None,
        };
        report.installation = HostInstallation::Installed {
            active: record(RuntimeKind::Standalone, false),
            pending: None,
        };
        assert!(legacy_upgrade_would_downgrade(&report, "1.0.0"));
        assert_eq!(install_offer(&report, "1.0.0"), None);
        assert_eq!(install_offer(&report, "2.0.0"), Some(InstallOffer::Update));
        report.installation = HostInstallation::Installed {
            active: record(RuntimeKind::Standalone, true),
            pending: None,
        };
        assert_eq!(install_offer(&report, "3.0.0"), None);
        assert!(can_deliver(&report)); // after a compatible-status negotiation says update
        assert_eq!(
            negotiated_upgrade_offer(&report, "3.0.0"),
            Some(InstallOffer::Update)
        );
        assert_eq!(negotiated_upgrade_offer(&report, "1.0.0"), None);
        report.installation = HostInstallation::Installed {
            active: record(RuntimeKind::Standalone, true),
            pending: Some(PendingUpdate {
                id: "new".into(),
                candidate: record(RuntimeKind::Standalone, true),
                restarting: false,
                confirmation_queued: false,
                error: None,
            }),
        };
        assert_eq!(negotiated_upgrade_offer(&report, "3.0.0"), None);
        report.installation = HostInstallation::Installed {
            active: record(RuntimeKind::Desktop, false),
            pending: None,
        };
        assert!(!can_deliver(&report));
        assert_eq!(install_offer(&report, "3.0.0"), None);
        assert_eq!(negotiated_upgrade_offer(&report, "3.0.0"), None);
    }
}
