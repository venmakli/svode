//! The prepared first-only acquisition owner. No startup authority, live
//! fetch outside the legacy Layout transaction, retirement or publication.

use super::*;
use crate::release_catalog::acquire_current_desktop_release_catalog;
use svode_core::{
    process::native_sources::observe_known_live_sources,
    runtime::identity::native_observation::{NativeHostAccountDigests, read_native_host_account},
};
use svode_install::{
    DesktopRuntime, InstallError, Layout, LegacyCatalogOrigin, LegacyReceiptPreparation,
    LegacyReceiptProvider, LegacyReceiptScope, LegacyTransitionBinding,
};

/// Prepare the installed first legacy transition (or observe the exact
/// stored pending receipt). The actual native source determines everything:
/// no caller paths, catalog URLs, profiles, overrides or publisher identity.
/// This is deliberately not wired to launch/serving yet.
pub async fn prepare_native_legacy_receipt() -> Result<LegacyReceiptPreparation, InstallError> {
    prepare_native_legacy_receipt_with(|executor| {
        executor
            .block_on(acquire_current_desktop_release_catalog())
            .map_err(|error| {
                InstallError::new("INSTALL_LEGACY_RECEIPT_UNVERIFIED", error.to_string())
            })
    })
    .await
}

type AcquisitionResult = Result<OfficialDesktopReleaseCatalogReceipt, InstallError>;

async fn prepare_native_legacy_receipt_with(
    acquire: impl FnOnce(&tokio::runtime::Handle) -> AcquisitionResult + Send + 'static,
) -> Result<LegacyReceiptPreparation, InstallError> {
    let executor = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let installation = NativeInstallation::current().map_err(source_error)?;
        let home = effective_home().map_err(source_error)?;
        let account = read_account()?;
        let target = DesktopReleaseTarget::native().ok_or_else(unverified_source)?;
        let binaries = installation.root.root.join(target.binary_directory());
        let payload = installation.root.root.join(target.payload_directory());
        let desktop = DesktopRuntime {
            binaries: &binaries,
            payload: &payload,
            version: svode_install::VERSION,
        };
        let layout = Layout::at(home.join(".svode"));
        let mut provider = NativeProvider {
            executor,
            installation,
            home,
            account,
            desktop: desktop.clone(),
            acquisition: Some(acquire),
        };
        layout.prepare_legacy_receipt(&desktop, &mut provider)
    })
    .await
    .map_err(|_| unverified_source())?
}

struct NativeProvider<'a, F> {
    executor: tokio::runtime::Handle,
    installation: NativeInstallation,
    home: PathBuf,
    account: NativeHostAccountDigests,
    desktop: DesktopRuntime<'a>,
    acquisition: Option<F>,
}

impl<F> NativeProvider<'_, F> {
    fn context(&self, scope: &LegacyReceiptScope) -> Result<(), InstallError> {
        self.installation.require_current().map_err(source_error)?;
        if effective_home().map_err(source_error)? != self.home || read_account()? != self.account {
            return Err(unverified_source());
        }
        let target = DesktopReleaseTarget::native().ok_or_else(unverified_source)?;
        let known: Vec<_> = scope
            .old_executables()
            .iter()
            .cloned()
            .chain(
                target
                    .installed_binary_names()
                    .iter()
                    .map(|name| self.desktop.binaries.join(name)),
            )
            .collect();
        observe_known_live_sources(self.installation.current.path(), &known).map_err(|error| {
            InstallError::new("INSTALL_LEGACY_SOURCE_UNVERIFIED", error.to_string())
        })?;
        self.installation.require_current().map_err(source_error)?;
        if read_account()? != self.account || effective_home().map_err(source_error)? != self.home {
            return Err(unverified_source());
        }
        Ok(())
    }
}

impl<F: FnOnce(&tokio::runtime::Handle) -> AcquisitionResult> LegacyReceiptProvider
    for NativeProvider<'_, F>
{
    type Acquired = OfficialDesktopReleaseCatalogReceipt;

    fn acquire(&mut self, scope: &LegacyReceiptScope) -> Result<Self::Acquired, InstallError> {
        // This is invoked only by the locked existing installer after it
        // read the supported old exact pins and found no pending receipt.
        self.context(scope)?;
        self.executor
            .block_on(platform::verify_declared_package(
                &self.installation.root,
                self.desktop.version,
            ))
            .map_err(source_error)?;
        self.context(scope)?;
        let acquire = self.acquisition.take().ok_or_else(|| {
            InstallError::new(
                "INSTALL_LEGACY_RECEIPT_UNVERIFIED",
                "Acquisition already attempted",
            )
        })?;
        acquire(&self.executor)
    }

    fn observe(
        &mut self,
        origin: LegacyCatalogOrigin<'_, Self::Acquired>,
        scope: &LegacyReceiptScope,
    ) -> Result<(LegacyTransitionBinding, CandidateTreeObservation), InstallError> {
        self.context(scope)?;
        let image = self.desktop.immutable_image_sha256()?;
        let observed = self
            .installation
            .observe_catalog(&self.executor, origin.catalog())
            .map_err(source_error)?;
        self.context(scope)?;
        if self.desktop.immutable_image_sha256()? != image {
            return Err(unverified_source());
        }
        let binding = LegacyTransitionBinding {
            legacy_source_sha256: scope.legacy_source_sha256().to_owned(),
            candidate_content_sha256: image,
            host_identity_sha256: self.account.host_identity_sha256.clone(),
            account_identity_sha256: self.account.account_identity_sha256.clone(),
        };
        // A recovered local record remains a recovered record throughout.
        // Never wrap its content in OfficialDesktopReleaseCatalogReceipt.
        if let LegacyCatalogOrigin::Stored(stored) = origin {
            if stored.recorded_binding() != &binding
                || stored.recorded_inventory() != scope.inventory()
            {
                return Err(InstallError::new(
                    "INSTALL_LEGACY_RECEIPT_UNVERIFIED",
                    "Stored legacy source identity changed",
                ));
            }
            stored.require_same_tree(observed.tree())?;
        }
        Ok((binding, observed.tree))
    }
}

fn read_account() -> Result<NativeHostAccountDigests, InstallError> {
    read_native_host_account().map_err(|_| unverified_source())
}

fn source_error(error: InstalledSourceError) -> InstallError {
    InstallError::new("INSTALL_LEGACY_SOURCE_UNVERIFIED", error.to_string())
}

fn unverified_source() -> InstallError {
    source_error(InstalledSourceError::UnverifiedSource)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Actual loaded native test binary does not occupy a supported direct
    // installed package path. The private fake network provider must never
    // run; no actual home Layout is accessed for this refusal.
    #[tokio::test]
    async fn legacy_guard_refuses_development_image_before_acquisition() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let result = prepare_native_legacy_receipt_with(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            Err(InstallError::new(
                "FIXTURE_ACQUISITION",
                "unexpected acquisition",
            ))
        })
        .await;
        assert_eq!(result.unwrap_err().code, "INSTALL_LEGACY_SOURCE_UNVERIFIED");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}
