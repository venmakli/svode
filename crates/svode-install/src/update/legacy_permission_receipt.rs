//! The receipt-bearing pre-retirement permission transaction. No runtime
//! selection, old path retirement, app-config repair or admission here.

use super::*;
use crate::legacy_permissions::{
    LegacyStablePermissionObservation, ObservedEntry, authorize, changed, observe, observe_pending,
    tighten,
};
use crate::legacy_retirement;

impl Layout {
    /// Prepare only the exact supported first legacy namespace. The native
    /// owner supplies the independently acquired catalog (or the exact
    /// reopened receipt catalog on retry), and freshly observes the actual
    /// installed source, host/account and absence of known live old work
    /// in every callback. No network operation is performed here.
    ///
    /// The only pre-receipt mode change is the sanctioned 0775 root closure
    /// needed to make the existing pending journal private. All other
    /// observed group-write removals follow durable receipt readback.
    /// Even success says nothing about cessation or permission to serve.
    pub fn normalize_legacy_stable_permissions_with_receipt(
        &self,
        binding: &LegacyTransitionBinding,
        desktop: &DesktopRuntime<'_>,
        catalog: &VerifiedDesktopReleaseCatalog,
        verify_source: impl FnMut(
            &LegacyStablePermissionObservation,
        ) -> Result<
            (LegacyTransitionBinding, CandidateTreeObservation),
            InstallError,
        >,
    ) -> Result<LegacyRetiredInventory, InstallError> {
        self.normalize_legacy_permissions_receipted(
            binding,
            desktop,
            catalog,
            verify_source,
            LegacyStablePermissionObservation::verify_released_predecessor,
        )
    }

    fn normalize_legacy_permissions_receipted(
        &self,
        binding: &LegacyTransitionBinding,
        desktop: &DesktopRuntime<'_>,
        catalog: &VerifiedDesktopReleaseCatalog,
        mut verify_source: impl FnMut(
            &LegacyStablePermissionObservation,
        ) -> Result<
            (LegacyTransitionBinding, CandidateTreeObservation),
            InstallError,
        >,
        verify_pins: impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<LegacyRetiredInventory, InstallError> {
        parse_version(desktop.version)?;
        binding.validate()?;
        if !desktop.binaries.is_absolute() || !desktop.payload.is_absolute() {
            return Err(update_changed());
        }
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let existing = match self.read_pending_journal_at(&idle)? {
            None => None,
            Some(PendingJournal::Ordinary(_)) => return Err(update_in_progress()),
            Some(PendingJournal::Legacy(record)) => {
                let transition = record.legacy_transition;
                if transition.progress != LegacyTransitionProgress::Retiring
                    || transition.catalog_receipt.is_none()
                    || transition.candidate.is_some()
                    || transition.stable_retirement.is_some()
                    || transition.launcher_replacement.is_some()
                    || transition.boot_baseline.is_some()
                {
                    return Err(receipt_changed());
                }
                Some(transition)
            }
        };
        // A receipt in a now-shared root is not an authorized bootstrap.
        let identity =
            self.legacy_layout_identity_with_root(&transaction, &idle, existing.is_none())?;
        if let Some(transition) = &existing {
            // Refuse changed host/account/source intent or physical layout
            // before invoking the native re-observation callback.
            transition.require_exact(binding, &identity, &transition.expected_retired)?;
        }
        let pending = existing
            .as_ref()
            .map(|transition| self.exact_permission_journal(&idle, transition, false))
            .transpose()?;
        let capture =
            |pending: Option<&ObservedEntry>| observe(self, desktop, &transaction, &idle, pending);
        let mut observed = capture(pending.as_ref())?;
        verify_pins(&observed)?;
        let inventory =
            legacy_retirement::projected_inventory(self, desktop.binaries, existing.is_some())?;
        if capture(pending.as_ref())? != observed {
            return Err(changed());
        }

        let mut fresh_receipt = |observation: &LegacyStablePermissionObservation| {
            verify_pins(observation)?;
            let (fresh_binding, tree) = verify_source(observation)?;
            if &fresh_binding != binding {
                return Err(receipt_changed());
            }
            LegacyCatalogReceipt::new(binding, &identity, &inventory, desktop, catalog, &tree)
        };
        let receipt = fresh_receipt(&observed)?;
        if capture(pending.as_ref())? != observed {
            return Err(changed());
        }
        let transition = match existing {
            Some(transition) => {
                transition.require_exact(binding, &identity, &inventory)?;
                if transition.catalog_receipt.as_ref() != Some(&receipt) {
                    return Err(receipt_changed());
                }
                transition
            }
            None => {
                let mut transition =
                    LegacyTransition::new(binding.clone(), identity.clone(), inventory.clone());
                transition.catalog_receipt = Some(receipt.clone());
                transition
            }
        };
        transition.validate()?;
        let mut verify_exact = |observation: &LegacyStablePermissionObservation| {
            if fresh_receipt(observation)? != receipt {
                return Err(receipt_changed());
            }
            Ok(())
        };

        // The only exception to journal-first ordering: existing mode
        // repair of the exact owned root under the same verified parent.
        // A refusal/crash here cannot change a child or create a receipt.
        if pending.is_none() {
            if observed.entries[0].needs_tightening() {
                if observed.entries[0].identity.mode & 0o7777 != 0o775 {
                    return Err(changed());
                }
                observed.entries[0] =
                    tighten(self, &transaction, &idle, &observed, &observed.entries[0])?;
                authorize(&observed, &|| capture(None), &mut verify_exact)?;
            }
            if self.legacy_layout_identity(&transaction, &idle)? != identity
                || capture(None)? != observed
                || self.read_pending_journal_at(&idle)?.is_some()
            {
                return Err(changed());
            }
            self.write_legacy_transition_with(&transaction, &idle, transition.clone(), true)?;
        }
        // An interrupted successful rename may have left a matching record
        // before directory sync. Revalidate and cross the durable barrier
        // without rewriting any existing receipt or acquiring it again.
        let durable_pending = self.exact_permission_journal(&idle, &transition, true)?;
        if pending
            .as_ref()
            .is_some_and(|pending| pending != &durable_pending)
        {
            return Err(receipt_changed());
        }
        let capture_receipt = || -> Result<LegacyStablePermissionObservation, InstallError> {
            if self.legacy_layout_identity(&transaction, &idle)? != identity
                || self.exact_permission_journal(&idle, &transition, false)? != durable_pending
            {
                return Err(receipt_changed());
            }
            capture(Some(&durable_pending))
        };
        // Creating the journal changes only the root's directory metadata.
        // Do not accept any change of the actual old entries on that account.
        let after_journal = capture_receipt()?;
        if pending.is_none() {
            let root = &mut observed.entries[0].identity;
            let actual = &after_journal.entries[0].identity;
            // Linux leaves the directory link count alone for a new
            // regular entry; native APFS counts this one new child. The
            // recognizer and descriptor scan have already proved the
            // exact root names, including only the new receipt.
            if actual.links != root.links && Some(actual.links) != root.links.checked_add(1) {
                return Err(changed());
            }
            root.modified = actual.modified;
            root.changed = actual.changed;
            root.size = actual.size;
            root.links = actual.links;
        }
        if after_journal != observed {
            return Err(changed());
        }
        authorize(&observed, &capture_receipt, &mut verify_exact)?;
        for index in 1..observed.entries.len() {
            if !observed.entries[index].needs_tightening() {
                continue;
            }
            observed.entries[index] = tighten(
                self,
                &transaction,
                &idle,
                &observed,
                &observed.entries[index],
            )?;
            // A fresh pin/source/known-live callback and exact stable
            // namespace + receipt re-observation after every individual
            // mode change, before the next one can start.
            authorize(&observed, &capture_receipt, &mut verify_exact)?;
        }
        if observed.entries.iter().any(ObservedEntry::needs_tightening) {
            return Err(changed());
        }
        let strict_inventory = legacy_retirement::inventory(&legacy_retirement::inspect(
            self,
            desktop.binaries,
            None,
        )?)?;
        if strict_inventory != inventory || capture_receipt()? != observed {
            return Err(changed());
        }
        Ok(strict_inventory)
    }

    fn exact_permission_journal(
        &self,
        idle: &File,
        expected: &LegacyTransition,
        sync: bool,
    ) -> Result<ObservedEntry, InstallError> {
        let before = observe_pending(self.root(), idle, false)?;
        match self.read_pending_journal_at(idle)? {
            Some(PendingJournal::Legacy(record)) if record.legacy_transition == *expected => {}
            _ => return Err(receipt_changed()),
        }
        if observe_pending(self.root(), idle, sync)? != before {
            return Err(receipt_changed());
        }
        Ok(before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate_tree::tests::{
        Fixture, receipt_desktop, receipt_fixture, receipt_intent, replace_fixture_catalog_bytes,
    };
    use crate::legacy_catalog::test_predecessor;
    use std::os::unix::fs::{PermissionsExt, symlink};

    // Each fixture subprocess creates an ordinary umask0002 legacy tree;
    // never change process umask in a concurrently executing test harness.
    fn child(name: &str) -> bool {
        const CHILD: &str = "SVODE_TEST_RECEIPT_BOOTSTRAP_CHILD";
        let name = format!("{}::{name}", module_path!().split_once("::").unwrap().1);
        if std::env::var(CHILD).as_deref() == Ok(&name) {
            // SAFETY: one isolated fixture subprocess.
            unsafe { libc::umask(0o002) };
            return true;
        }
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &name, "--include-ignored"])
                .env(CHILD, &name)
                .status()
                .unwrap()
                .success()
        );
        false
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    struct Bootstrap {
        _home: tempfile::TempDir,
        candidate: Fixture,
        layout: Layout,
        bin: PathBuf,
        payload: PathBuf,
        active: PathBuf,
        binding: LegacyTransitionBinding,
    }

    impl Bootstrap {
        fn new(old: impl FnOnce(&Path, &Path)) -> Self {
            let candidate = receipt_fixture();
            let (bin, payload) = receipt_desktop(&candidate);
            let home = tempfile::tempdir().unwrap();
            fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let layout = Layout::at(fs::canonicalize(home.path()).unwrap().join(".svode"));
            let relative = Path::new("runtimes/desktop-0.0.11-abc");
            let active = layout.root().join(relative);
            fs::create_dir_all(active.join("bin")).unwrap();
            fs::create_dir_all(layout.root().join("bin")).unwrap();
            symlink(relative, layout.root().join("current")).unwrap();
            for name in legacy_retirement::ORIGINAL_BINARIES {
                symlink(bin.join(name), active.join("bin").join(name)).unwrap();
            }
            let record = RuntimeRecord {
                kind: RuntimeKind::Desktop,
                version: "0.0.11".into(),
                binaries: Some(bin.clone()),
                ssh_bridge: false,
            };
            fs::write(
                active.join("runtime.json"),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
            old(&layout.root().join("bin"), &active.join(crate::PAYLOAD));
            let (binding, _) = receipt_intent(&DesktopRuntime {
                binaries: &bin,
                payload: &payload,
                version: "0.0.12",
            });
            let result = Self {
                _home: home,
                candidate,
                layout,
                bin,
                payload,
                active,
                binding,
            };
            assert_eq!(mode(result.layout.root()), 0o775);
            assert_eq!(mode(&result.active.join("runtime.json")), 0o664);
            result
        }

        fn synthetic() -> Self {
            Self::new(test_predecessor::write)
        }

        fn desktop(&self) -> DesktopRuntime<'_> {
            DesktopRuntime {
                binaries: &self.bin,
                payload: &self.payload,
                version: "0.0.12",
            }
        }

        fn journal(&self) -> PathBuf {
            self.layout.root().join(PENDING)
        }

        fn actual(
            &self,
        ) -> Result<(LegacyTransitionBinding, CandidateTreeObservation), InstallError> {
            Ok((self.binding.clone(), self.candidate.compare()?))
        }

        fn run(
            &self,
            catalog: &VerifiedDesktopReleaseCatalog,
            verify: impl FnMut(
                &LegacyStablePermissionObservation,
            ) -> Result<
                (LegacyTransitionBinding, CandidateTreeObservation),
                InstallError,
            >,
        ) -> Result<LegacyRetiredInventory, InstallError> {
            self.layout.normalize_legacy_permissions_receipted(
                &self.binding,
                &self.desktop(),
                catalog,
                verify,
                test_predecessor::verify,
            )
        }

        fn exact_normalized(&self, inventory: &LegacyRetiredInventory) {
            let _transaction = self.layout.installation_lock().unwrap();
            let idle = self.layout.try_idle_installation().unwrap().unwrap();
            let journal = observe_pending(self.layout.root(), &idle, false).unwrap();
            let actual = observe(
                &self.layout,
                &self.desktop(),
                &_transaction,
                &idle,
                Some(&journal),
            )
            .unwrap();
            assert!(actual.entries.iter().all(|entry| !entry.needs_tightening()));
            assert_eq!(
                legacy_retirement::inventory(
                    &legacy_retirement::inspect(&self.layout, &self.bin, None).unwrap()
                )
                .unwrap(),
                *inventory
            );
            assert!(self.layout.root().join("current").is_symlink());
            assert!(!self.layout.root().join(".legacy-retired").exists());
        }

        fn assert_no_effect(&self) {
            assert_eq!(mode(self.layout.root()), 0o775);
            assert_eq!(mode(&self.active.join("runtime.json")), 0o664);
            assert!(!self.journal().exists());
        }
    }

    #[test]
    fn legacy_receipt_bootstrap_native_umask_order_and_offline_retry() {
        if !child("legacy_receipt_bootstrap_native_umask_order_and_offline_retry") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let outside = fixture._home.path().join("user-data");
        fs::write(&outside, b"untouched user bytes").unwrap();
        let mut calls = 0;
        let mut prior: Option<Vec<u8>> = None;
        let inventory = fixture
            .run(&fixture.candidate.catalog, |observed| {
                calls += 1;
                if fixture.journal().exists() {
                    assert_eq!(mode(fixture.layout.root()), 0o755);
                    assert_eq!(mode(&fixture.journal()), 0o600);
                    let bytes = fs::read(fixture.journal()).unwrap();
                    if let Some(prior) = &prior {
                        assert_eq!(&bytes, prior);
                    } else {
                        assert!(
                            observed
                                .entries
                                .iter()
                                .skip(1)
                                .any(ObservedEntry::needs_tightening)
                        );
                        prior = Some(bytes);
                    }
                } else {
                    assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
                }
                fixture.actual()
            })
            .unwrap();
        assert!(calls > 3);
        fixture.exact_normalized(&inventory);
        let stored = fixture
            .layout
            .inspect_legacy_transition_receipt()
            .unwrap()
            .unwrap();
        assert_eq!(stored.recorded_inventory(), &inventory);
        assert_eq!(stored.recorded_binding(), &fixture.binding);
        assert_eq!(
            stored.catalog().original_bytes(),
            fixture.candidate.catalog.original_bytes()
        );
        let before = fs::metadata(fixture.journal()).unwrap();
        let bytes = fs::read(fixture.journal()).unwrap();
        let restarted = Layout::at(fixture.layout.root().to_owned());
        assert_eq!(
            restarted
                .normalize_legacy_permissions_receipted(
                    stored.recorded_binding(),
                    &fixture.desktop(),
                    stored.catalog(),
                    |_| fixture.actual(),
                    test_predecessor::verify,
                )
                .unwrap(),
            inventory
        );
        assert_eq!(fs::metadata(fixture.journal()).unwrap().ino(), before.ino());
        assert_eq!(fs::read(fixture.journal()).unwrap(), bytes);
        assert_eq!(mode(&outside), 0o664);
        assert_eq!(fs::read(outside).unwrap(), b"untouched user bytes");
    }

    #[test]
    fn legacy_receipt_bootstrap_refuses_unverified_inputs_before_any_effect() {
        if !child("legacy_receipt_bootstrap_refuses_unverified_inputs_before_any_effect") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let old_launcher = fixture.layout.launcher("svode");
        let bytes = fs::read(&old_launcher).unwrap();
        fs::write(&old_launcher, b"wrong predecessor").unwrap();
        assert!(
            fixture
                .run(&fixture.candidate.catalog, |_| panic!("wrong old pins"))
                .is_err()
        );
        fixture.assert_no_effect();
        fs::write(old_launcher, bytes).unwrap();
        assert!(
            fixture
                .run(&fixture.candidate.catalog, |_| Err(receipt_changed()))
                .is_err()
        );
        fixture.assert_no_effect();
        assert!(
            fixture
                .run(&fixture.candidate.catalog, |_| {
                    let (mut binding, tree) = fixture.actual()?;
                    binding.account_identity_sha256 = "e".repeat(64);
                    Ok((binding, tree))
                })
                .is_err()
        );
        fixture.assert_no_effect();
        let mut another_catalog = receipt_fixture();
        let mut bytes = another_catalog.catalog.original_bytes().to_vec();
        bytes.push(b' ');
        replace_fixture_catalog_bytes(&mut another_catalog, &bytes);
        assert!(
            fixture
                .run(&another_catalog.catalog, |_| fixture.actual())
                .is_err()
        );
        fixture.assert_no_effect();
    }

    #[test]
    fn legacy_receipt_bootstrap_interrupted_root_then_receipt_then_partial_modes() {
        if !child("legacy_receipt_bootstrap_interrupted_root_then_receipt_then_partial_modes") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        assert!(
            fixture
                .run(&fixture.candidate.catalog, |_| {
                    if mode(fixture.layout.root()) == 0o755 {
                        return Err(receipt_changed());
                    }
                    fixture.actual()
                })
                .is_err()
        );
        assert_eq!(mode(fixture.layout.root()), 0o755);
        assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
        assert!(!fixture.journal().exists());
        assert!(
            fixture
                .run(&fixture.candidate.catalog, |_| {
                    if fixture.journal().exists() {
                        return Err(receipt_changed());
                    }
                    fixture.actual()
                })
                .is_err()
        );
        assert!(fixture.journal().exists());
        assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
        let initial_bytes = fs::read(fixture.journal()).unwrap();
        let stored = fixture
            .layout
            .inspect_legacy_transition_receipt()
            .unwrap()
            .unwrap();
        assert!(
            fixture
                .run(stored.catalog(), |_| {
                    if mode(&fixture.layout.root().join("bin")) == 0o755 {
                        return Err(receipt_changed());
                    }
                    fixture.actual()
                })
                .is_err()
        );
        assert_eq!(mode(&fixture.layout.root().join("bin")), 0o755);
        assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
        assert_eq!(fs::read(fixture.journal()).unwrap(), initial_bytes);
        let stored = fixture
            .layout
            .inspect_legacy_transition_receipt()
            .unwrap()
            .unwrap();
        let inventory = fixture.run(stored.catalog(), |_| fixture.actual()).unwrap();
        assert_eq!(&inventory, stored.recorded_inventory());
        assert_eq!(fs::read(fixture.journal()).unwrap(), initial_bytes);
        fixture.exact_normalized(&inventory);
    }

    #[test]
    fn legacy_receipt_bootstrap_refuses_changed_receipt_and_reappearance() {
        if !child("legacy_receipt_bootstrap_refuses_changed_receipt_and_reappearance") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        // Stop at the journal boundary, before changing any child.
        let _ = fixture
            .run(&fixture.candidate.catalog, |_| {
                if fixture.journal().exists() {
                    return Err(receipt_changed());
                }
                fixture.actual()
            })
            .unwrap_err();
        let stored = fixture
            .layout
            .inspect_legacy_transition_receipt()
            .unwrap()
            .unwrap();
        let initial = fs::read(fixture.journal()).unwrap();
        let foreign_root = fixture._home.path().join("other");
        let other = Layout::at(foreign_root);
        fs::create_dir(other.root()).unwrap();
        // A receipt-bearing root must remain private. Never repair trust in
        // a record that could have been altered through the shared root.
        fs::set_permissions(fixture.layout.root(), fs::Permissions::from_mode(0o775)).unwrap();
        assert!(
            fixture
                .run(stored.catalog(), |_| panic!("shared receipt"))
                .is_err()
        );
        assert_eq!(mode(fixture.layout.root()), 0o775);
        fs::set_permissions(fixture.layout.root(), fs::Permissions::from_mode(0o755)).unwrap();
        let unexpected = fixture.layout.root().join("unrecognized-entry");
        fs::write(&unexpected, b"unknown extra").unwrap();
        assert!(
            fixture
                .run(stored.catalog(), |_| panic!("extra entry"))
                .is_err()
        );
        assert_eq!(fs::read(&unexpected).unwrap(), b"unknown extra");
        fs::remove_file(unexpected).unwrap();
        let mut different = receipt_fixture();
        let mut bytes = different.catalog.original_bytes().to_vec();
        bytes.push(b' ');
        replace_fixture_catalog_bytes(&mut different, &bytes);
        assert!(
            fixture
                .run(&different.catalog, |_| fixture.actual())
                .is_err()
        );
        assert_eq!(fs::read(fixture.journal()).unwrap(), initial);
        let mut calls = 0;
        let mut changed = false;
        assert!(
            fixture
                .run(stored.catalog(), |_| {
                    calls += 1;
                    if calls == 2 {
                        let copy = other.root().join("copied");
                        fs::write(&copy, &initial).unwrap();
                        fs::set_permissions(&copy, fs::Permissions::from_mode(0o600)).unwrap();
                        fs::rename(copy, fixture.journal()).unwrap();
                        changed = true;
                    }
                    fixture.actual()
                })
                .is_err()
        );
        assert!(changed);
        assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
        assert_eq!(fs::read(fixture.journal()).unwrap(), initial);
    }

    #[test]
    fn legacy_receipt_bootstrap_refuses_replaced_physical_layout() {
        if !child("legacy_receipt_bootstrap_refuses_replaced_physical_layout") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        fixture
            .run(&fixture.candidate.catalog, |_| {
                if fixture.journal().exists() {
                    return Err(receipt_changed());
                }
                fixture.actual()
            })
            .unwrap_err();
        let stored = fixture
            .layout
            .inspect_legacy_transition_receipt()
            .unwrap()
            .unwrap();
        let receipt = fs::read(fixture.journal()).unwrap();
        let old = fixture.layout.root().with_file_name("old-namespace");
        fs::rename(fixture.layout.root(), &old).unwrap();
        fs::create_dir(fixture.layout.root()).unwrap();
        fs::set_permissions(fixture.layout.root(), fs::Permissions::from_mode(0o755)).unwrap();
        // Preserve every old entry inode and byte, but move them into a
        // different root inode. The recorded receipt still binds the old root.
        for entry in fs::read_dir(&old).unwrap() {
            let entry = entry.unwrap();
            fs::rename(entry.path(), fixture.layout.root().join(entry.file_name())).unwrap();
        }
        assert!(
            fixture
                .run(stored.catalog(), |_| panic!(
                    "different layout reached verifier"
                ))
                .is_err()
        );
        assert_eq!(fs::read(fixture.journal()).unwrap(), receipt);
        assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
    }

    #[test]
    fn legacy_receipt_bootstrap_refuses_existing_unreceipted_or_ordinary_and_exclusive_replacement()
    {
        if !child(
            "legacy_receipt_bootstrap_refuses_existing_unreceipted_or_ordinary_and_exclusive_replacement",
        ) {
            return;
        }
        let fixture = Bootstrap::synthetic();
        fs::set_permissions(fixture.layout.root(), fs::Permissions::from_mode(0o755)).unwrap();
        let (_, inventory) = receipt_intent(&fixture.desktop());
        fixture
            .layout
            .begin_legacy_transition(&fixture.binding, &inventory)
            .unwrap();
        let initial = fs::read(fixture.journal()).unwrap();
        assert!(
            fixture
                .run(&fixture.candidate.catalog, |_| panic!("no receipt"))
                .is_err()
        );
        assert_eq!(fs::read(fixture.journal()).unwrap(), initial);
        fs::remove_file(fixture.journal()).unwrap();
        let ordinary = Pending {
            candidate: "standalone-next".to_owned(),
            previous: None,
            standalone: None,
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
        };
        fixture.layout.write_pending(&ordinary).unwrap();
        let bytes = fs::read(fixture.journal()).unwrap();
        assert!(
            fixture
                .run(&fixture.candidate.catalog, |_| panic!("ordinary record"))
                .is_err()
        );
        assert!(
            fixture
                .layout
                .write_pending_journal_at_with(
                    &open(fixture.layout.root()).unwrap(),
                    &PendingJournal::Ordinary(Pending {
                        candidate: "replacement".into(),
                        ..ordinary
                    }),
                    true
                )
                .is_err()
        );
        assert_eq!(fs::read(fixture.journal()).unwrap(), bytes);
        assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
    }

    #[test]
    #[ignore = "requires the exact retained official legacy app or DEB root"]
    fn legacy_receipt_bootstrap_actual_released_pins() {
        if !child("legacy_receipt_bootstrap_actual_released_pins") {
            return;
        }
        let (source, launcher, payload) = if cfg!(target_os = "macos") {
            (
                "SVODE_TEST_OFFICIAL_LEGACY_MAC_APP",
                "Contents/MacOS/svode-launcher",
                "Contents/Resources/plugins/svode",
            )
        } else {
            (
                "SVODE_TEST_OFFICIAL_LEGACY_LINUX_DEB_ROOT",
                "usr/bin/svode-launcher",
                "usr/lib/Svode/plugins/svode",
            )
        };
        let source =
            PathBuf::from(std::env::var_os(source).expect("retained isolated official fixture"));
        fn copy_tree(source: &Path, to: &Path) {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_tree(&entry.path(), &target);
                } else {
                    assert!(entry.file_type().unwrap().is_file());
                    fs::copy(entry.path(), &target).unwrap();
                    fs::set_permissions(
                        &target,
                        fs::Permissions::from_mode(mode(&entry.path()) | 0o020),
                    )
                    .unwrap();
                }
            }
        }
        let fixture = Bootstrap::new(|launchers, copied| {
            for name in crate::LAUNCHERS {
                let path = launchers.join(name);
                fs::copy(source.join(launcher), &path).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o775)).unwrap();
            }
            copy_tree(&source.join(payload), copied);
        });
        let inventory = fixture
            .layout
            .normalize_legacy_stable_permissions_with_receipt(
                &fixture.binding,
                &fixture.desktop(),
                &fixture.candidate.catalog,
                |_| fixture.actual(),
            )
            .unwrap();
        fixture.exact_normalized(&inventory);
    }
}
