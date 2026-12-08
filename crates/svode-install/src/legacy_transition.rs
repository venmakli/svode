//! Prepared progress for the first legacy transition, in the existing pending
//! installation journal. Neither topology nor a boot baseline establishes
//! cessation or grants permission to serve.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::InstallError;

mod catalog_receipt;
pub(crate) use catalog_receipt::LegacyCatalogReceipt;
pub use catalog_receipt::StoredLegacyTransitionCatalog;
#[cfg(unix)]
pub(crate) use catalog_receipt::receipt_changed;

/// Exact placeholder reserved by the actual receipt-bound B0 owner.
pub(crate) const UNSEALED_CONTINUITY: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// Content and identity digests supplied by the trusted installation owner,
/// not by a client request. Actual source selection and verified host/account
/// observation belong to the native migration guard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyTransitionBinding {
    pub legacy_source_sha256: String,
    pub candidate_content_sha256: String,
    pub host_identity_sha256: String,
    pub account_identity_sha256: String,
}

impl LegacyTransitionBinding {
    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        for digest in [
            &self.legacy_source_sha256,
            &self.candidate_content_sha256,
            &self.host_identity_sha256,
            &self.account_identity_sha256,
        ] {
            validate_digest(digest)?;
        }
        Ok(())
    }
}

/// The exact expected retired namespace and retained rollback inventory.
/// Recording this topology says nothing about processes already launched
/// from those paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyRetiredInventory {
    pub topology_sha256: String,
    pub rollback_sha256: String,
}

impl LegacyRetiredInventory {
    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        validate_digest(&self.topology_sha256)?;
        validate_digest(&self.rollback_sha256)
    }
}

/// The native boot identity source, not a clock or a client-supplied ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyBootPlatform {
    Macos,
    Linux,
}

/// Local generation observed by a trusted installing owner. It must hash
/// the canonical native boot identity, not wall-clock time or uptime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyBootGeneration {
    pub platform: LegacyBootPlatform,
    pub generation_sha256: String,
}

impl LegacyBootGeneration {
    fn validate(&self) -> Result<(), InstallError> {
        validate_digest(&self.generation_sha256)?;
        if self.generation_sha256.bytes().all(|byte| byte == b'0') {
            return Err(invalid());
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn validate_local(&self) -> Result<(), InstallError> {
        self.validate()?;
        let native = match self.platform {
            LegacyBootPlatform::Macos => cfg!(target_os = "macos"),
            LegacyBootPlatform::Linux => cfg!(target_os = "linux"),
        };
        if !native {
            return Err(boot_observation_changed());
        }
        Ok(())
    }
}

/// Fresh, full installed-source and retired-inventory observation from the
/// trusted in-process native owner, which must refuse any known live work.
/// Not a deserializable client request or evidence copied from the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBootObservation {
    pub binding: LegacyTransitionBinding,
    pub retired_inventory: LegacyRetiredInventory,
    pub generation: LegacyBootGeneration,
}

/// A boot boundary observation only. Neither result permits publication,
/// startup, permission repair, rollback or settlement of old work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyBootBoundary {
    AwaitingRestart,
    ChangedGeneration,
}

/// Receipt progression leaves the legacy journal pending even when an
/// exact protected candidate pointer has been selected. Neither result is
/// permission to serve or to settle work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyReceiptAdvance {
    AwaitingRestart,
    PreparedSelected,
}

/// Recorded progress only; even RetiredTopology must be reconciled with a
/// fresh native observation. Neither variant authorizes publication, reboot,
/// admission or settlement of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyTransitionProgress {
    Retiring,
    RetiredTopology,
}

/// Native identity values in exact historical receipt bindings. Observation
/// remains Unix-only; the bounded wire shape is host-free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedIdentity {
    pub device: u64,
    pub inode: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub links: u64,
    pub size: u64,
    pub modified: (i64, i64),
    pub changed: (i64, i64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PhysicalDirectory {
    pub device: u64,
    pub inode: u64,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyLayoutIdentity {
    pub path: PathBuf,
    pub directory: PhysicalDirectory,
    pub transaction_parent: PhysicalDirectory,
}

/// Physical native directory and exact mode only. Configuration contents,
/// child names and directory data timestamps are not a B0/B1 binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfigDirectoryBinding {
    pub physical: PhysicalDirectory,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "presence", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum LegacyConfigPresence {
    Present {
        parent: ConfigDirectoryBinding,
        directory: ConfigDirectoryBinding,
    },
    Absent {
        ancestor: PathBuf,
        directory: ConfigDirectoryBinding,
        missing: Vec<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyConfigTargetBinding {
    pub path: PathBuf,
    pub target: LegacyConfigPresence,
}

impl LegacyConfigTargetBinding {
    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        fn absolute(path: &Path) -> bool {
            path.is_absolute()
                && path
                    .components()
                    .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
                && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
        }
        fn safe(directory: &ConfigDirectoryBinding) -> bool {
            directory.mode <= 0o7777 && directory.mode & 0o7022 == 0
        }
        if !absolute(&self.path)
            || self.path.file_name().and_then(|leaf| leaf.to_str()) != Some("app.svode.desktop")
        {
            return Err(invalid());
        }
        match &self.target {
            LegacyConfigPresence::Present { parent, directory } => {
                if !safe(parent)
                    || !(directory.mode == 0o775 || safe(directory))
                    || parent.physical.device != directory.physical.device
                    || parent.physical.uid != directory.physical.uid
                    || parent.physical.gid != directory.physical.gid
                {
                    return Err(invalid());
                }
            }
            LegacyConfigPresence::Absent {
                ancestor,
                directory,
                missing,
            } => {
                if !absolute(ancestor) || !safe(directory) || missing.is_empty() {
                    return Err(invalid());
                }
                let mut reconstructed = ancestor.clone();
                for part in missing {
                    let mut components = part.components();
                    let Some(Component::Normal(name)) = components.next() else {
                        return Err(invalid());
                    };
                    if part.as_os_str() != name || components.next().is_some() {
                        return Err(invalid());
                    }
                    reconstructed.push(part);
                }
                if reconstructed != self.path {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }
}

/// The exact unpublished generation and source description bound to the
/// already recorded content identity. None preserves the original prepared
/// journal format; an unbound directory is not a prepared candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyCandidate {
    pub id: String,
    pub version: String,
    pub binaries: PathBuf,
    pub payload: PathBuf,
}

impl LegacyCandidate {
    fn validate(&self) -> Result<(), InstallError> {
        if semver::Version::parse(&self.version).is_err()
            || !self.binaries.is_absolute()
            || !self.payload.is_absolute()
            || !self
                .id
                .strip_prefix(&format!("desktop-{}-", self.version))
                .is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                })
        {
            return Err(invalid());
        }
        Ok(())
    }
}

/// Exact physical entries of the stable Unix namespace. This is not an
/// image of the prior installed app: linked files remain links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StableRetirementEntry {
    pub path: PathBuf,
    pub digest: String,
}

impl StableRetirementEntry {
    pub(crate) fn backup_name(&self) -> Result<String, InstallError> {
        if matches!(self.path.to_str(), Some("current" | "standalone" | "bin")) {
            return Ok(self.path.to_string_lossy().into_owned());
        }
        let id = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(invalid)?;
        if safe_runtime_id(id) && self.path == Path::new("runtimes").join(id) {
            Ok(format!("runtime-{id}"))
        } else {
            Err(invalid())
        }
    }
}

pub(crate) fn safe_runtime_id(id: &str) -> bool {
    ["desktop-0.0.11-", "standalone-0.0.11-"]
        .iter()
        .any(|prefix| {
            id.strip_prefix(prefix).is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit())
            })
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StableRetirement {
    pub entries: Vec<StableRetirementEntry>,
}

impl StableRetirement {
    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        for entry in &self.entries {
            entry.backup_name()?;
            validate_digest(&entry.digest)?;
        }
        // Only the precise known v0.0.11 layouts are accepted. Retire the
        // fallback directory first, then the active directory and links,
        // then the two stable launcher copies as a single directory.
        let mut entries = self.entries.iter();
        let first = entries.next().ok_or_else(invalid)?;
        let standby = is_runtime(&first.path, "standalone-0.0.11-");
        let active = if standby {
            entries.next().ok_or_else(invalid)?
        } else {
            first
        };
        if !is_runtime(&active.path, "desktop-0.0.11-")
            || !entries
                .next()
                .is_some_and(|entry| entry.path == Path::new("current"))
            || (standby
                && !entries
                    .next()
                    .is_some_and(|entry| entry.path == Path::new("standalone")))
            || !entries
                .next()
                .is_some_and(|entry| entry.path == Path::new("bin"))
            || entries.next().is_some()
        {
            return Err(invalid());
        }
        Ok(())
    }
}

fn is_runtime(path: &Path, prefix: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|id| {
            id.starts_with(prefix) && safe_runtime_id(id) && path == Path::new("runtimes").join(id)
        })
}

/// Exact staged guard-aware launcher pair. The physical fingerprint tracks
/// the directory across an atomic exchange; the content digest binds both
/// copies to the verified immutable candidate's own launcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LauncherReplacement {
    pub stage: String,
    pub directory_sha256: String,
    pub launcher_sha256: String,
}

impl LauncherReplacement {
    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        if !self
            .stage
            .strip_prefix(".legacy-launchers-")
            .is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err(invalid());
        }
        validate_digest(&self.directory_sha256)?;
        validate_digest(&self.launcher_sha256)
    }
}

/// The exact nonselectable native symlink, bound before B0. The stable
/// physical fingerprint excludes only rename ctime; the stage fingerprint
/// additionally includes that ctime until the exclusive selection move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacySelectionStage {
    pub leaf: String,
    pub physical_sha256: String,
    pub staged_sha256: String,
}

impl LegacySelectionStage {
    fn validate(&self) -> Result<(), InstallError> {
        if !self
            .leaf
            .strip_prefix(".legacy-selection-")
            .is_some_and(|suffix| {
                suffix.len() == 32
                    && suffix
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        {
            return Err(invalid());
        }
        validate_digest(&self.physical_sha256)?;
        validate_digest(&self.staged_sha256)
    }
}

pub(crate) const UNSEALED_INTENT: &str = concat!(
    "0000000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000000"
);

/// Fields reserved in the immutable B0 schema, not an ordinary pending
/// generation or a second installation journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacySelection {
    pub stage: LegacySelectionStage,
    pub activation_intent: String,
    pub selection_seal: String,
}

/// Completion and future historical proof fields, reserved before sealed B0.
/// Their presence or a well-formed digest is never admission authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyCompletion {
    pub decision: String,
    pub final_seal: String,
    pub historical_authorization: String,
}

impl LegacyCompletion {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn reserved() -> Self {
        Self {
            decision: UNSEALED_CONTINUITY.to_owned(),
            final_seal: UNSEALED_CONTINUITY.to_owned(),
            historical_authorization: UNSEALED_CONTINUITY.to_owned(),
        }
    }

    pub(crate) fn is_reserved(&self) -> bool {
        self.decision == UNSEALED_CONTINUITY
            && self.final_seal == UNSEALED_CONTINUITY
            && self.historical_authorization == UNSEALED_CONTINUITY
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyTransition {
    version: u32,
    pub binding: LegacyTransitionBinding,
    pub layout: LegacyLayoutIdentity,
    pub expected_retired: LegacyRetiredInventory,
    pub progress: LegacyTransitionProgress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<LegacyCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_retirement: Option<StableRetirement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher_replacement: Option<LauncherReplacement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_baseline: Option<LegacyBootGeneration>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "catalog_receipt::deserialize_present_receipt"
    )]
    pub catalog_receipt: Option<LegacyCatalogReceipt>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_seal"
    )]
    pub migration_lineage_sha256: Option<String>,
    // Missing preserves the older explicit prepared fixture format. Only
    // the actual stored receipt owner reserves this field in the B0 write.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_seal"
    )]
    pub continuity_seal: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_config_target"
    )]
    pub config_target: Option<LegacyConfigTargetBinding>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_selection"
    )]
    pub selection: Option<LegacySelection>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_completion"
    )]
    pub completion: Option<LegacyCompletion>,
}

impl LegacyTransition {
    #[cfg(unix)]
    pub(crate) fn new(
        binding: LegacyTransitionBinding,
        layout: LegacyLayoutIdentity,
        expected_retired: LegacyRetiredInventory,
    ) -> Self {
        Self {
            version: 1,
            binding,
            layout,
            expected_retired,
            progress: LegacyTransitionProgress::Retiring,
            candidate: None,
            stable_retirement: None,
            launcher_replacement: None,
            boot_baseline: None,
            catalog_receipt: None,
            migration_lineage_sha256: None,
            continuity_seal: None,
            config_target: None,
            selection: None,
            completion: None,
        }
    }

    #[cfg(unix)]
    pub(crate) fn bind_catalog_receipt(
        &mut self,
        receipt: Option<LegacyCatalogReceipt>,
    ) -> Result<(), InstallError> {
        if self.catalog_receipt.is_some()
            || self.migration_lineage_sha256.is_some()
            || self.candidate.is_some()
        {
            return Err(invalid());
        }
        self.migration_lineage_sha256 = receipt
            .as_ref()
            .map(|receipt| {
                receipt.lineage_sha256(&self.binding, &self.layout, &self.expected_retired)
            })
            .transpose()?;
        self.catalog_receipt = receipt;
        self.validate()
    }

    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        if self.version != 1 || !self.layout.path.is_absolute() {
            return Err(invalid());
        }
        self.binding.validate()?;
        self.expected_retired.validate()?;
        if let Some(receipt) = &self.catalog_receipt {
            receipt.validate(&self.binding, &self.layout, &self.expected_retired)?;
        }
        if let Some(lineage) = &self.migration_lineage_sha256 {
            validate_digest(lineage)?;
            let receipt = self.catalog_receipt.as_ref().ok_or_else(invalid)?;
            if *lineage
                != receipt.lineage_sha256(&self.binding, &self.layout, &self.expected_retired)?
                || lineage == UNSEALED_CONTINUITY
            {
                return Err(invalid());
            }
        }
        if let Some(candidate) = &self.candidate {
            candidate.validate()?;
            if let Some(receipt) = &self.catalog_receipt {
                receipt.require_image_location(
                    &candidate.version,
                    &candidate.binaries,
                    &candidate.payload,
                )?;
            }
        }
        if let Some(retirement) = &self.stable_retirement {
            retirement.validate()?;
            if self.candidate.is_none() {
                return Err(invalid());
            }
        }
        if let Some(replacement) = &self.launcher_replacement {
            replacement.validate()?;
            if self.stable_retirement.is_none() {
                return Err(invalid());
            }
        }
        if let Some(baseline) = &self.boot_baseline {
            baseline.validate()?;
            if self.progress != LegacyTransitionProgress::RetiredTopology
                || self.candidate.is_none()
                || self.stable_retirement.is_none()
                || self.launcher_replacement.is_none()
            {
                return Err(invalid());
            }
        }
        if let Some(seal) = &self.continuity_seal {
            validate_digest(seal)?;
            if self.catalog_receipt.is_none() || self.boot_baseline.is_none() {
                return Err(invalid());
            }
        }
        if let Some(config) = &self.config_target {
            config.validate()?;
            if self.catalog_receipt.is_none()
                || self.boot_baseline.is_none()
                || self.continuity_seal.is_none()
                || config.path.starts_with(&self.layout.path)
                || self.layout.path.starts_with(&config.path)
            {
                return Err(invalid());
            }
        }
        if let Some(selection) = &self.selection {
            selection.stage.validate()?;
            validate_digest(&selection.selection_seal)?;
            if selection.activation_intent.len() != 128 || !selection.activation_intent.is_ascii() {
                return Err(invalid());
            }
            let (generation, digest) = selection.activation_intent.split_at(64);
            validate_digest(generation)?;
            validate_digest(digest)?;
            let has_intent = selection.activation_intent != UNSEALED_INTENT;
            let has_seal = selection.selection_seal != UNSEALED_CONTINUITY;
            if self.progress != LegacyTransitionProgress::RetiredTopology
                || self.catalog_receipt.is_none()
                || self.candidate.is_none()
                || self.stable_retirement.is_none()
                || self.launcher_replacement.is_none()
                || self.boot_baseline.is_some()
                    && (self.config_target.is_none() || self.continuity_seal.is_none())
                || has_intent
                    && (self.boot_baseline.is_none()
                        || generation == UNSEALED_CONTINUITY
                        || digest == UNSEALED_CONTINUITY
                        || self.continuity_seal.as_deref() == Some(UNSEALED_CONTINUITY))
                || has_seal && !has_intent
            {
                return Err(invalid());
            }
        }
        if let Some(completion) = &self.completion {
            validate_digest(&completion.decision)?;
            validate_digest(&completion.final_seal)?;
            validate_digest(&completion.historical_authorization)?;
            let selection = self.selection.as_ref().ok_or_else(invalid)?;
            if self.migration_lineage_sha256.is_none()
                || !completion.is_reserved()
                    && (self.boot_baseline.is_none()
                        || selection.selection_seal == UNSEALED_CONTINUITY
                        || selection.activation_intent == UNSEALED_INTENT)
                || completion.final_seal != UNSEALED_CONTINUITY
                    && completion.decision == UNSEALED_CONTINUITY
                || completion.historical_authorization != UNSEALED_CONTINUITY
                    && completion.final_seal == UNSEALED_CONTINUITY
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn require_exact(
        &self,
        binding: &LegacyTransitionBinding,
        layout: &LegacyLayoutIdentity,
        inventory: &LegacyRetiredInventory,
    ) -> Result<(), InstallError> {
        binding.validate()?;
        inventory.validate()?;
        if &self.binding != binding || &self.layout != layout || &self.expected_retired != inventory
        {
            return Err(InstallError::new(
                "INSTALL_LEGACY_TRANSITION_CHANGED",
                "Legacy transition source, installation identity or retired inventory changed",
            ));
        }
        Ok(())
    }
}

/// A structurally disjoint envelope. Ordinary readers cannot interpret
/// this record as a candidate generation, even an interrupted one.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyPendingRecord {
    pub legacy_transition: LegacyTransition,
}

fn deserialize_present_seal<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    // Explicit null is malformed, not the compatibility missing field.
    String::deserialize(deserializer).map(Some)
}

fn deserialize_present_completion<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<LegacyCompletion>, D::Error> {
    LegacyCompletion::deserialize(deserializer).map(Some)
}

fn deserialize_present_selection<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<LegacySelection>, D::Error> {
    LegacySelection::deserialize(deserializer).map(Some)
}

fn deserialize_present_config_target<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<LegacyConfigTargetBinding>, D::Error> {
    LegacyConfigTargetBinding::deserialize(deserializer).map(Some)
}

#[cfg(unix)]
pub(crate) fn selection_unverified() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_SELECTION_UNVERIFIED",
        "Exact pending legacy candidate selection or continuity is unverified",
    )
}

#[cfg(unix)]
pub(crate) fn continuity_seal_changed() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_CONTINUITY_UNVERIFIED",
        "The exact post-retirement continuity seal is missing, changed or unverified",
    )
}

pub(crate) fn validate_digest(value: &str) -> Result<(), InstallError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid());
    }
    Ok(())
}

fn invalid() -> InstallError {
    InstallError::new(
        "INSTALL_UPDATE_INVALID",
        "The legacy transition journal is incomplete or unrecognized",
    )
}

#[cfg(unix)]
pub(crate) fn boot_observation_changed() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_BOOT_OBSERVATION_CHANGED",
        "The verified legacy boot observation is unavailable or changed during observation",
    )
}
