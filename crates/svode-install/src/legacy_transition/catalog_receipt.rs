//! Immutable catalog observation in the first-transition journal. Its local
//! checksum detects inconsistent records; it is not publisher authentication.
//! Only the native guard may use this data alongside fresh installed proof.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::InstallError;
use crate::release_catalog::{
    DesktopReleaseTarget, ReleaseAssetIdentity, VerifiedDesktopReleaseCatalog, fingerprint_field,
    verify_desktop_release_catalog,
};

use super::{
    LegacyLayoutIdentity, LegacyRetiredInventory, LegacyTransitionBinding,
    LegacyTransitionProgress, validate_digest,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::{DesktopRuntime, candidate_tree::CandidateTreeObservation};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptData {
    version: String,
    target: DesktopReleaseTarget,
    build_commit: String,
    catalog_asset: ReleaseAssetIdentity,
    archive_asset: ReleaseAssetIdentity,
    // Preserve the exact validated UTF-8 asset including whitespace and
    // escaping; re-encoding its entries would change the official digest.
    catalog_utf8: String,
    tree_content_sha256: String,
    tree_source_sha256: String,
    source_root: PathBuf,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyCatalogReceipt {
    data: ReceiptData,
    binding_sha256: String,
}

impl std::fmt::Debug for LegacyCatalogReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegacyCatalogReceipt")
            .finish_non_exhaustive()
    }
}

/// A locally reopened storage record, not an official-origin acquisition
/// receipt or admission decision. The native installation owner must
/// establish fresh source comparison, known-live refusal and continuity.
pub struct StoredLegacyTransitionCatalog {
    catalog: VerifiedDesktopReleaseCatalog,
    data: ReceiptData,
    recorded_binding: LegacyTransitionBinding,
    recorded_inventory: LegacyRetiredInventory,
    recorded_progress: LegacyTransitionProgress,
}

impl std::fmt::Debug for StoredLegacyTransitionCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredLegacyTransitionCatalog")
            .finish_non_exhaustive()
    }
}

impl StoredLegacyTransitionCatalog {
    pub fn catalog(&self) -> &VerifiedDesktopReleaseCatalog {
        &self.catalog
    }

    pub fn source_root(&self) -> &Path {
        &self.data.source_root
    }

    /// Expected intent from the stored record, not fresh host/source proof.
    /// Retired legacy paths need not be re-opened to recover this intent.
    pub fn recorded_binding(&self) -> &LegacyTransitionBinding {
        &self.recorded_binding
    }

    pub fn recorded_inventory(&self) -> &LegacyRetiredInventory {
        &self.recorded_inventory
    }

    pub fn recorded_progress(&self) -> LegacyTransitionProgress {
        self.recorded_progress
    }

    /// Equality with a fresh actual comparator observation. This is still
    /// only storage continuity, not native loaded-image or publisher proof.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn require_same_tree(
        &self,
        observed: &CandidateTreeObservation,
    ) -> Result<(), InstallError> {
        self.data.require_same_tree(observed)
    }
}

pub(crate) fn receipt_changed() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_RECEIPT_UNVERIFIED",
        "The immutable legacy-transition catalog receipt is unavailable or inconsistent.",
    )
}

fn canonical_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

impl ReceiptData {
    fn catalog(&self) -> Result<VerifiedDesktopReleaseCatalog, InstallError> {
        if !canonical_absolute(&self.source_root) {
            return Err(receipt_changed());
        }
        validate_digest(&self.tree_content_sha256)?;
        validate_digest(&self.tree_source_sha256)?;
        let catalog = verify_desktop_release_catalog(
            self.catalog_utf8.as_bytes(),
            &self.version,
            self.target,
            &self.catalog_asset,
            &self.archive_asset,
        )
        .map_err(|_| receipt_changed())?;
        if catalog.build_commit() != self.build_commit
            || catalog.content_fingerprint() != self.tree_content_sha256
        {
            return Err(receipt_changed());
        }
        Ok(catalog)
    }

    fn same_image_location(&self, version: &str, binaries: &Path, payload: &Path) -> bool {
        version == self.version
            && binaries == self.source_root.join(self.target.binary_directory())
            && payload == self.source_root.join(self.target.payload_directory())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn require_same_tree(&self, observed: &CandidateTreeObservation) -> Result<(), InstallError> {
        if observed.catalog_sha256() != self.catalog_asset.sha256
            || observed.content_sha256() != self.tree_content_sha256
            || observed.source_sha256() != self.tree_source_sha256
            || observed.root() != self.source_root
        {
            return Err(receipt_changed());
        }
        Ok(())
    }
}

impl LegacyCatalogReceipt {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn new(
        binding: &LegacyTransitionBinding,
        layout: &LegacyLayoutIdentity,
        inventory: &LegacyRetiredInventory,
        desktop: &DesktopRuntime<'_>,
        catalog: &VerifiedDesktopReleaseCatalog,
        observed: &CandidateTreeObservation,
    ) -> Result<Self, InstallError> {
        if Some(catalog.target()) != DesktopReleaseTarget::native() {
            return Err(receipt_changed());
        }
        let data = ReceiptData {
            version: catalog.version().to_owned(),
            target: catalog.target(),
            build_commit: catalog.build_commit().to_owned(),
            catalog_asset: catalog.catalog_asset().clone(),
            archive_asset: catalog.archive_asset().clone(),
            catalog_utf8: std::str::from_utf8(catalog.original_bytes())
                .map_err(|_| receipt_changed())?
                .to_owned(),
            tree_content_sha256: observed.content_sha256().to_owned(),
            tree_source_sha256: observed.source_sha256().to_owned(),
            source_root: observed.root().to_path_buf(),
        };
        data.require_same_tree(observed)?;
        if !data.same_image_location(desktop.version, desktop.binaries, desktop.payload)
            || desktop.immutable_image_sha256()? != binding.candidate_content_sha256
        {
            return Err(receipt_changed());
        }
        let binding_sha256 = Self::fingerprint(&data, binding, layout, inventory)?;
        let receipt = Self {
            data,
            binding_sha256,
        };
        receipt.validate(binding, layout, inventory)?;
        Ok(receipt)
    }

    fn fingerprint(
        data: &ReceiptData,
        binding: &LegacyTransitionBinding,
        layout: &LegacyLayoutIdentity,
        inventory: &LegacyRetiredInventory,
    ) -> Result<String, InstallError> {
        let bytes = serde_json::to_vec(&(binding, layout, inventory, data))
            .map_err(|_| receipt_changed())?;
        let mut hash = Sha256::new();
        fingerprint_field(&mut hash, b"svode-legacy-catalog-receipt-v1");
        fingerprint_field(&mut hash, &bytes);
        Ok(format!("{:x}", hash.finalize()))
    }

    /// Stable migration identity independent of candidate generation IDs,
    /// progress, boot and all future selection/completion fields. Preserve
    /// the exact original catalog bytes and its native intent in the hash.
    pub(super) fn lineage_sha256(
        &self,
        binding: &LegacyTransitionBinding,
        layout: &LegacyLayoutIdentity,
        inventory: &LegacyRetiredInventory,
    ) -> Result<String, InstallError> {
        let bytes = serde_json::to_vec(&(self, binding, layout, inventory))
            .map_err(|_| receipt_changed())?;
        let mut hash = Sha256::new();
        fingerprint_field(&mut hash, b"app.svode.legacy.migration-lineage.v1");
        fingerprint_field(&mut hash, &bytes);
        Ok(format!("{:x}", hash.finalize()))
    }

    pub(crate) fn validate(
        &self,
        binding: &LegacyTransitionBinding,
        layout: &LegacyLayoutIdentity,
        inventory: &LegacyRetiredInventory,
    ) -> Result<VerifiedDesktopReleaseCatalog, InstallError> {
        let catalog = self.data.catalog()?;
        if Self::fingerprint(&self.data, binding, layout, inventory)? != self.binding_sha256 {
            return Err(receipt_changed());
        }
        Ok(catalog)
    }

    pub(crate) fn require_image_location(
        &self,
        version: &str,
        binaries: &Path,
        payload: &Path,
    ) -> Result<(), InstallError> {
        if !self.data.same_image_location(version, binaries, payload) {
            return Err(receipt_changed());
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn reopen(
        &self,
        binding: &LegacyTransitionBinding,
        layout: &LegacyLayoutIdentity,
        inventory: &LegacyRetiredInventory,
        progress: LegacyTransitionProgress,
    ) -> Result<StoredLegacyTransitionCatalog, InstallError> {
        if Some(self.data.target) != DesktopReleaseTarget::native() {
            return Err(receipt_changed());
        }
        Ok(StoredLegacyTransitionCatalog {
            catalog: self.validate(binding, layout, inventory)?,
            data: self.data.clone(),
            recorded_binding: binding.clone(),
            recorded_inventory: inventory.clone(),
            recorded_progress: progress,
        })
    }
}

/// Omission preserves the older prepared journal, explicit null does not
/// downgrade a malformed receipt-bearing journal into that form.
pub(crate) fn deserialize_present_receipt<'de, D>(
    deserializer: D,
) -> Result<Option<LegacyCatalogReceipt>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    LegacyCatalogReceipt::deserialize(deserializer).map(Some)
}
