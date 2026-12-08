//! Prepared first-only acquisition and offline stored-receipt progression.
//! No startup authority, live fetch outside the first Layout transaction,
//! reboot or publication.

use super::*;
use crate::release_catalog::acquire_current_desktop_release_catalog;
use svode_core::{
    process::native_sources::observe_known_live_sources,
    runtime::identity::native_observation::{
        NativeBootPlatform, NativeHostAccountDigests, read_native_boot_session,
        read_native_host_account,
    },
};
use svode_install::{
    DesktopRuntime, InstallError, Layout, LegacyBootGeneration, LegacyBootPlatform,
    LegacyCatalogOrigin, LegacyConfigTargetProvider, LegacyReceiptAdvance,
    LegacyReceiptPreparation, LegacyReceiptProvider, LegacyReceiptScope, LegacyTransitionBinding,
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
    run_native_legacy(Some(acquire), |layout, desktop, provider| {
        layout.prepare_legacy_receipt(desktop, provider)
    })
    .await
}

/// Progress the stored native intent to sealed B0 or the protected
/// candidate selection after exact changed-boot config closure. No caller input or network-capable
/// acquisition provider exists on this path. Both results remain pending
/// and grant neither admission, rollback nor reboot authority.
pub async fn advance_native_legacy_receipt() -> Result<LegacyReceiptAdvance, InstallError> {
    run_native_legacy(
        None::<fn(&tokio::runtime::Handle) -> AcquisitionResult>,
        |layout, desktop, provider| {
            layout.advance_legacy_receipt(desktop, provider, observe_boot_generation)
        },
    )
    .await
}

async fn run_native_legacy<R, F>(
    acquisition: Option<F>,
    run: impl for<'a> FnOnce(
        &Layout,
        &DesktopRuntime<'a>,
        &mut NativeProvider<'a, F>,
    ) -> Result<R, InstallError>
    + Send
    + 'static,
) -> Result<R, InstallError>
where
    R: Send + 'static,
    F: FnOnce(&tokio::runtime::Handle) -> AcquisitionResult + Send + 'static,
{
    let executor = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let installation = NativeInstallation::current().map_err(source_error)?;
        let home = svode_install::effective_home().map_err(|_| unverified_source())?;
        let account = read_account()?;
        // A development/ambiguous account invocation must never repair
        // the real installed product or influence the initial transition.
        svode_core::runtime::device::installed_config_dir(&home).ok_or_else(config_error)?;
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
            acquisition,
        };
        run(&layout, &desktop, &mut provider)
    })
    .await
    .map_err(|_| unverified_source())?
}

fn observe_boot_generation() -> Result<LegacyBootGeneration, InstallError> {
    let observed = read_native_boot_session()
        .map_err(|_| {
            InstallError::new(
                "INSTALL_LEGACY_BOOT_OBSERVATION_CHANGED",
                "Native kernel boot session is unavailable",
            )
        })?
        .digest();
    Ok(LegacyBootGeneration {
        platform: match observed.platform {
            NativeBootPlatform::Macos => LegacyBootPlatform::Macos,
            NativeBootPlatform::Linux => LegacyBootPlatform::Linux,
        },
        generation_sha256: observed.generation_sha256,
    })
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
    fn require_current_account(&self) -> Result<(), InstallError> {
        self.installation.require_current().map_err(source_error)?;
        if svode_install::effective_home().map_err(|_| unverified_source())? != self.home
            || read_account()? != self.account
        {
            return Err(unverified_source());
        }
        if svode_core::runtime::device::installed_config_dir(&self.home).is_none() {
            return Err(config_error());
        }
        Ok(())
    }

    fn context(&self, scope: &LegacyReceiptScope) -> Result<(), InstallError> {
        self.require_current_account()?;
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
        self.require_current_account()
    }
}

impl<F: FnOnce(&tokio::runtime::Handle) -> AcquisitionResult> LegacyConfigTargetProvider
    for NativeProvider<'_, F>
{
    fn resolve_config_target(&mut self) -> Result<PathBuf, InstallError> {
        self.require_current_account()?;
        let path = svode_core::runtime::device::installed_config_dir(&self.home)
            .ok_or_else(config_error)?;
        self.require_current_account()?;
        if svode_core::runtime::device::installed_config_dir(&self.home).as_ref() != Some(&path) {
            return Err(config_error());
        }
        Ok(path)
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

fn config_error() -> InstallError {
    InstallError::new(
        "INSTALL_LEGACY_CONFIG_UNVERIFIED",
        "The fixed installed product configuration is unavailable or selected by an ambiguous invocation",
    )
}

fn unverified_source() -> InstallError {
    source_error(InstalledSourceError::UnverifiedSource)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn legacy_guard_offline_advance_refuses_development_source() {
        assert_eq!(
            advance_native_legacy_receipt().await.unwrap_err().code,
            "INSTALL_LEGACY_SOURCE_UNVERIFIED"
        );
    }

    #[test]
    #[ignore = "requires native access to the read-only host kernel boot identity"]
    fn legacy_guard_maps_native_kernel_generation_without_record() {
        let first = observe_boot_generation().unwrap();
        let second = observe_boot_generation().unwrap();
        assert_eq!(first, second);
        let actual = read_native_boot_session().unwrap().digest();
        assert_eq!(first.generation_sha256, actual.generation_sha256);
        assert_eq!(
            first.platform,
            if cfg!(target_os = "macos") {
                LegacyBootPlatform::Macos
            } else {
                LegacyBootPlatform::Linux
            }
        );
    }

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
