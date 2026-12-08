//! Reserved, host-free typed evidence of standby changes after a recovered
//! historical Failed operation. A parsed record is not native authorization.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

use super::{Pending, Phase, is_runtime_id, legacy_completion_unverified as unverified};
use crate::InstallError;
use crate::legacy_transition::{
    LegacyLayoutIdentity, ObservedIdentity, PhysicalDirectory, validate_digest,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoricalStandbyAdjustment {
    pub layout: LegacyLayoutIdentity,
    pub root_mode: u32,
    pub parent_mode: u32,
    pub runtime_parent: PhysicalDirectory,
    pub runtime_parent_mode: u32,
    pub receipt: HistoricalStandbyFile,
    pub lineage: String,
    pub current: HistoricalStandbySelection,
    pub failed_candidate: HistoricalStandbyRuntime,
    pub original_standby: HistoricalStandbyRuntime,
    pub launchers: HistoricalStandbyLaunchers,
    pub retirement_sha256: String,
    pub state: HistoricalStandbyState,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoricalStandbyFile {
    pub identity: ObservedIdentity,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoricalStandbyLaunchers {
    pub directory: ObservedIdentity,
    pub leaves: BTreeMap<String, HistoricalStandbyFile>,
}

/// The image hash plus exact physical tree (including the manifest and
/// native inode identity) must be independently observed in the same root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoricalStandbyRuntime {
    pub id: String,
    pub image_sha256: String,
    pub physical_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoricalStandbySelection {
    pub runtime: HistoricalStandbyRuntime,
    pub selector: ObservedIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoricalStandbyTemporary {
    pub name: String,
    pub selector: ObservedIdentity,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum HistoricalStandbyState {
    Stable {
        selected: HistoricalStandbySelection,
    },
    Intent {
        from: HistoricalStandbySelection,
        to: HistoricalStandbyRuntime,
    },
    Staged {
        from: HistoricalStandbySelection,
        to: HistoricalStandbyRuntime,
        temporary: HistoricalStandbyTemporary,
    },
}

// Missing means ordinary/previous schema. An explicit null cannot downgrade
// the reserved field, including in a host-free Windows fixture decoder.
pub(super) fn deserialize_present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Box<HistoricalStandbyAdjustment>>, D::Error> {
    HistoricalStandbyAdjustment::deserialize(deserializer).map(|value| Some(Box::new(value)))
}

impl HistoricalStandbyAdjustment {
    pub(super) fn validate(&self, pending: &Pending) -> Result<(), InstallError> {
        if pending.phase != Phase::Failed
            || pending.error.is_none()
            || pending.confirmation.is_some()
            || pending.historical_restart_origin.is_some()
            || pending.previous.as_deref() != Some(self.current.runtime.id.as_str())
            || pending.candidate != self.failed_candidate.id
            || pending.standalone.as_deref() != Some(self.original_standby.id.as_str())
            || pending.candidate == self.current.runtime.id
            || !self.current.runtime.id.starts_with("desktop-")
            || !self.failed_candidate.id.starts_with("desktop-")
            || !self.original_standby.id.starts_with("standalone-")
            || self.layout.directory.inode == 0
            || self.layout.transaction_parent.inode == 0
            || self.runtime_parent.inode == 0
            || self.root_mode & 0o170000 != 0o040000
            || self.parent_mode & 0o170000 != 0o040000
            || self.runtime_parent_mode & 0o170000 != 0o040000
            || self.launchers.leaves.len() != crate::LAUNCHERS.len()
            || crate::LAUNCHERS
                .iter()
                .any(|name| !self.launchers.leaves.contains_key(*name))
        {
            return Err(unverified());
        }
        self.receipt.validate()?;
        self.current.validate(false)?;
        self.failed_candidate.validate(false)?;
        self.original_standby.validate(true)?;
        validate_identity(&self.launchers.directory, 0o040000, false)?;
        for leaf in self.launchers.leaves.values() {
            leaf.validate()?;
        }
        digest(&self.lineage)?;
        digest(&self.retirement_sha256)?;
        match &self.state {
            HistoricalStandbyState::Stable { selected } => selected.validate(true)?,
            HistoricalStandbyState::Intent { from, to } => validate_transition(from, to)?,
            HistoricalStandbyState::Staged {
                from,
                to,
                temporary,
            } => {
                validate_transition(from, to)?;
                temporary.validate()?;
                if temporary.selector.device == from.selector.device
                    && temporary.selector.inode == from.selector.inode
                {
                    return Err(unverified());
                }
            }
        }
        digest(&self.digest)?;
        if self.calculate_digest(pending)? != self.digest {
            return Err(unverified());
        }
        Ok(())
    }

    /// Bind the exact original Failed body, not a mutable new Pending or a
    /// different error. The native reader also checks every actual binding;
    /// a digest alone does not authorize adjustment or imply any rename.
    pub(crate) fn calculate_digest(&self, pending: &Pending) -> Result<String, InstallError> {
        let mut witness = self.clone();
        witness.digest.clear();
        let mut failed = pending.clone();
        failed.historical_standby_adjustment = None;
        let mut hash = Sha256::new();
        hash.update(b"svode-historical-failed-standby-adjustment-v1\0");
        crate::release_catalog::fingerprint_field(
            &mut hash,
            &serde_json::to_vec(&failed).map_err(|_| unverified())?,
        );
        crate::release_catalog::fingerprint_field(
            &mut hash,
            &serde_json::to_vec(&witness).map_err(|_| unverified())?,
        );
        Ok(format!("{:x}", hash.finalize()))
    }
}

impl HistoricalStandbyFile {
    fn validate(&self) -> Result<(), InstallError> {
        validate_identity(&self.identity, 0o100000, true)?;
        digest(&self.sha256)
    }
}

impl HistoricalStandbyRuntime {
    fn validate(&self, standalone: bool) -> Result<(), InstallError> {
        if !is_runtime_id(&self.id)
            || !self.id.starts_with(if standalone {
                "standalone-"
            } else {
                "desktop-"
            })
        {
            return Err(unverified());
        }
        digest(&self.image_sha256)?;
        digest(&self.physical_sha256)
    }
}

impl HistoricalStandbySelection {
    fn validate(&self, standalone: bool) -> Result<(), InstallError> {
        self.runtime.validate(standalone)?;
        validate_identity(&self.selector, 0o120000, true)
    }
}

impl HistoricalStandbyTemporary {
    fn validate(&self) -> Result<(), InstallError> {
        let suffix = self
            .name
            .strip_prefix(".standalone.")
            .ok_or_else(unverified)?;
        if suffix.is_empty()
            || suffix.len() > 64
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(unverified());
        }
        validate_identity(&self.selector, 0o120000, true)
    }
}

fn validate_transition(
    from: &HistoricalStandbySelection,
    to: &HistoricalStandbyRuntime,
) -> Result<(), InstallError> {
    from.validate(true)?;
    to.validate(true)?;
    if from.runtime.id == to.id {
        return Err(unverified());
    }
    Ok(())
}

fn validate_identity(
    identity: &ObservedIdentity,
    kind: u32,
    single: bool,
) -> Result<(), InstallError> {
    if identity.inode == 0
        || identity.mode & 0o170000 != kind
        || single && identity.links != 1
        || !(0..1_000_000_000).contains(&identity.modified.1)
        || !(0..1_000_000_000).contains(&identity.changed.1)
    {
        return Err(unverified());
    }
    Ok(())
}

fn digest(value: &str) -> Result<(), InstallError> {
    validate_digest(value).map_err(|_| unverified())
}

// Host-free fixture values establish wire compatibility, never a native
// identity or actual historical authorization.
#[cfg(test)]
pub(crate) fn fixture_adjusted_pending() -> Pending {
    let identity = |mode: u32, inode: u64| ObservedIdentity {
        device: 1,
        inode,
        uid: 1000,
        gid: 1000,
        mode,
        links: 1,
        size: 11,
        modified: (1, 100),
        changed: (2, 200),
    };
    let directory = |inode: u64| PhysicalDirectory {
        device: 1,
        inode,
        uid: 1000,
        gid: 1000,
    };
    let file = |inode: u64| HistoricalStandbyFile {
        identity: identity(0o100600, inode),
        sha256: "a".repeat(64),
    };
    let runtime = |id: &str| HistoricalStandbyRuntime {
        id: id.into(),
        image_sha256: "b".repeat(64),
        physical_sha256: "c".repeat(64),
    };
    let selected = |id: &str, inode: u64| HistoricalStandbySelection {
        runtime: runtime(id),
        selector: identity(0o120777, inode),
    };
    let mut pending = Pending {
        candidate: "desktop-1.1.0-a".into(),
        previous: Some("desktop-1.0.0-a".into()),
        standalone: Some("standalone-1.0.0-a".into()),
        phase: Phase::Failed,
        confirmation: None,
        error: Some("original failure".into()),
        historical_restart_origin: None,
        historical_standby_adjustment: None,
    };
    let mut adjustment = HistoricalStandbyAdjustment {
        layout: LegacyLayoutIdentity {
            path: std::path::PathBuf::from("/fixture/.svode"),
            directory: directory(2),
            transaction_parent: directory(3),
        },
        root_mode: 0o040755,
        parent_mode: 0o040700,
        runtime_parent: directory(4),
        runtime_parent_mode: 0o040755,
        receipt: file(5),
        lineage: "d".repeat(64),
        current: selected("desktop-1.0.0-a", 6),
        failed_candidate: runtime("desktop-1.1.0-a"),
        original_standby: runtime("standalone-1.0.0-a"),
        launchers: HistoricalStandbyLaunchers {
            directory: identity(0o040755, 7),
            leaves: BTreeMap::from([("svode".into(), file(8)), ("svode-mcp".into(), file(9))]),
        },
        retirement_sha256: "e".repeat(64),
        state: HistoricalStandbyState::Staged {
            from: selected("standalone-1.0.0-a", 10),
            to: runtime("standalone-1.1.0-a"),
            temporary: HistoricalStandbyTemporary {
                name: ".standalone.abc".into(),
                selector: identity(0o120777, 11),
            },
        },
        digest: String::new(),
    };
    adjustment.digest = adjustment.calculate_digest(&pending).unwrap();
    pending.historical_standby_adjustment = Some(Box::new(adjustment));
    pending
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_inspection::PendingJournal;

    #[test]
    fn historical_failed_standby_schema_absence_and_reserved_host_free_refusal() {
        let adjusted = fixture_adjusted_pending();
        let mut ordinary = adjusted.clone();
        ordinary.historical_standby_adjustment = None;
        let old_bytes = br#"{"candidate":"desktop-1.1.0-a","previous":"desktop-1.0.0-a","standalone":"standalone-1.0.0-a","phase":"failed","confirmation":null,"error":"original failure"}"#;
        assert_eq!(serde_json::to_vec(&ordinary).unwrap(), old_bytes);
        assert!(
            PendingJournal::decode(old_bytes)
                .unwrap()
                .ordinary()
                .unwrap()
                == ordinary
        );
        let bytes = serde_json::to_vec(&adjusted).unwrap();
        assert!(
            matches!(PendingJournal::decode(&bytes), Ok(PendingJournal::Ordinary(pending)) if pending == adjusted)
        );
        assert!(PendingJournal::decode(&bytes).unwrap().ordinary().is_err());
    }

    #[test]
    fn historical_failed_standby_schema_never_downgrades_malformed_reserved_field() {
        let adjusted = fixture_adjusted_pending();
        let value = serde_json::to_value(&adjusted).unwrap();
        for change in [
            "null",
            "phase",
            "failure",
            "unknown",
            "temporary",
            "digest",
            "null-state",
            "missing-runtime",
        ] {
            let mut malformed = value.clone();
            match change {
                "null" => malformed["historical_standby_adjustment"] = serde_json::Value::Null,
                "phase" => malformed["phase"] = serde_json::json!("waiting"),
                "failure" => malformed["error"] = serde_json::json!("changed error"),
                "unknown" => {
                    malformed["historical_standby_adjustment"]["extra"] = serde_json::json!(1)
                }
                "temporary" => {
                    malformed["historical_standby_adjustment"]["state"]["temporary"]["name"] =
                        serde_json::json!("../standalone")
                }
                "digest" => {
                    malformed["historical_standby_adjustment"]["digest"] =
                        serde_json::json!("f".repeat(64))
                }
                "null-state" => {
                    malformed["historical_standby_adjustment"]["state"] = serde_json::Value::Null
                }
                "missing-runtime" => {
                    malformed["historical_standby_adjustment"]
                        .as_object_mut()
                        .unwrap()
                        .remove("failed_candidate");
                }
                _ => unreachable!(),
            }
            assert!(
                PendingJournal::decode(&serde_json::to_vec(&malformed).unwrap()).is_err(),
                "{change}"
            );
        }
        let encoded = String::from_utf8(serde_json::to_vec(&adjusted).unwrap()).unwrap();
        let mut duplicate = encoded.strip_suffix('}').unwrap().to_owned();
        duplicate.push_str(",\"historical_standby_adjustment\":null}");
        assert!(PendingJournal::decode(duplicate.as_bytes()).is_err());
    }
}
