//! Prepared progress for the first legacy transition, in the existing pending
//! installation journal. This is deliberately not a boot or drain receipt.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::InstallError;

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

/// Recorded progress only; even RetiredTopology must be reconciled with a
/// fresh native observation. Neither variant authorizes publication, reboot,
/// admission or settlement of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacyTransitionProgress {
    Retiring,
    RetiredTopology,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyTransition {
    version: u32,
    pub binding: LegacyTransitionBinding,
    pub layout: LegacyLayoutIdentity,
    pub expected_retired: LegacyRetiredInventory,
    pub progress: LegacyTransitionProgress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<LegacyCandidate>,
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
        }
    }

    pub(crate) fn validate(&self) -> Result<(), InstallError> {
        if self.version != 1 || !self.layout.path.is_absolute() {
            return Err(invalid());
        }
        self.binding.validate()?;
        self.expected_retired.validate()?;
        if let Some(candidate) = &self.candidate {
            candidate.validate()?;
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

fn validate_digest(value: &str) -> Result<(), InstallError> {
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
