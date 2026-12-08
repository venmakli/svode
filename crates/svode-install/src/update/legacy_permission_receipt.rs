//! The receipt-bearing legacy preparation transaction, including the
//! protected advancement and exact completion owner. No serving admission.

mod advance;

use super::*;
use crate::legacy_permissions::{
    LegacyStablePermissionObservation, ObservedEntry, authorize, changed, observe, tighten,
};
use crate::legacy_retirement;

// The runtime cannot choose a fresh or stored origin; this owner chooses it
// under the actual installation transaction. The fresh type stays opaque to
// the installer (the native caller retains official acquisition provenance).
pub enum LegacyCatalogOrigin<'a, T> {
    First(&'a T),
    Stored(&'a StoredLegacyTransitionCatalog),
}

impl<T: AsRef<VerifiedDesktopReleaseCatalog>> LegacyCatalogOrigin<'_, T> {
    pub fn catalog(&self) -> &VerifiedDesktopReleaseCatalog {
        match self {
            Self::First(receipt) => receipt.as_ref(),
            Self::Stored(receipt) => receipt.catalog(),
        }
    }
}

/// Local observation scope, not an admission witness. All locations come
/// from the exact supported legacy plan and its own staged/recorded paths,
/// never supplied by a provider.
pub struct LegacyReceiptScope {
    legacy_source_sha256: String,
    inventory: LegacyRetiredInventory,
    old_executables: Vec<PathBuf>,
}

impl LegacyReceiptScope {
    pub fn legacy_source_sha256(&self) -> &str {
        &self.legacy_source_sha256
    }

    pub fn inventory(&self) -> &LegacyRetiredInventory {
        &self.inventory
    }

    pub fn old_executables(&self) -> &[PathBuf] {
        &self.old_executables
    }
}

/// Narrow in-process native effect seam. Each callback runs with the same
/// installation/idle locks held; it must never reenter Layout operations.
pub trait LegacyReceiptProvider {
    type Acquired: AsRef<VerifiedDesktopReleaseCatalog>;

    fn acquire(&mut self, scope: &LegacyReceiptScope) -> Result<Self::Acquired, InstallError>;

    fn observe(
        &mut self,
        origin: LegacyCatalogOrigin<'_, Self::Acquired>,
        scope: &LegacyReceiptScope,
    ) -> Result<(LegacyTransitionBinding, CandidateTreeObservation), InstallError>;
}

/// Additional native effect of the actual B0/B1 owner. Resolve the fixed
/// installed product config of the same verified native account afresh;
/// never obtain a path from a client request or the saved binding.
pub trait LegacyConfigTargetProvider: LegacyReceiptProvider {
    fn resolve_config_target(&mut self) -> Result<PathBuf, InstallError>;
}

/// Prepared receipt status only. No variant grants serving, rollback,
/// reboot, cessation or permission to retire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyReceiptPreparation {
    Normalized {
        binding: LegacyTransitionBinding,
        inventory: LegacyRetiredInventory,
    },
    LaterPending {
        progress: LegacyTransitionProgress,
    },
}

struct LockedReceipt {
    transaction: File,
    idle: File,
    identity: LegacyLayoutIdentity,
    existing: Option<LegacyTransition>,
    slot: JournalSlot,
}

struct ReceiptIntent<'a> {
    binding: &'a LegacyTransitionBinding,
    catalog: &'a VerifiedDesktopReleaseCatalog,
}

struct PermissionPreflight {
    observed: LegacyStablePermissionObservation,
    pending: Option<ObservedEntry>,
    inventory: LegacyRetiredInventory,
}

fn normalizable(transition: &LegacyTransition) -> bool {
    transition.progress == LegacyTransitionProgress::Retiring
        && transition.candidate.is_none()
        && transition.stable_retirement.is_none()
        && transition.launcher_replacement.is_none()
        && transition.boot_baseline.is_none()
}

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
        binding.validate()?;
        let locked = self.lock_receipt(desktop)?;
        if let Some(transition) = &locked.existing {
            if !normalizable(transition) {
                return Err(receipt_changed());
            }
            transition.require_exact(binding, &locked.identity, &transition.expected_retired)?;
        }
        let preflight = self.receipt_preflight(&locked, desktop, &verify_pins)?;
        self.normalize_locked_receipt(
            locked,
            preflight,
            ReceiptIntent { binding, catalog },
            desktop,
            &mut verify_source,
            &verify_pins,
        )
    }

    /// Select first-only acquisition or exact offline recovery and perform
    /// the existing permission preparation. Provider invocation is inside
    /// the one Layout lock, after read-only recognition of the old pins.
    pub fn prepare_legacy_receipt(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut impl LegacyReceiptProvider,
    ) -> Result<LegacyReceiptPreparation, InstallError> {
        self.prepare_legacy_receipt_with_pins(
            desktop,
            provider,
            LegacyStablePermissionObservation::verify_released_predecessor,
        )
    }

    fn prepare_legacy_receipt_with_pins<P: LegacyReceiptProvider>(
        &self,
        desktop: &DesktopRuntime<'_>,
        provider: &mut P,
        verify_pins: impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<LegacyReceiptPreparation, InstallError> {
        let locked = self.lock_receipt(desktop)?;
        if locked.existing.as_ref().is_some_and(|transition| {
            transition.migration_lineage_sha256.is_none()
                || transition.selection.is_some()
                    && transition
                        .completion
                        .as_ref()
                        .is_none_or(|completion| !completion.is_reserved())
        }) {
            return Err(receipt_changed());
        }
        if let Some(transition) = &locked.existing
            && !normalizable(transition)
        {
            let observed = self.require_stored_source(
                &locked,
                desktop,
                transition,
                transition,
                provider,
                &verify_pins,
            )?;
            // This acquisition/preflight entrypoint has no B1 observer.
            // Selected state belongs exclusively to offline advance.
            if observed.has_selected_pointer() {
                return Err(crate::legacy_transition::selection_unverified());
            }
            return Ok(LegacyReceiptPreparation::LaterPending {
                progress: transition.progress,
            });
        }
        // Stored bytes retain a distinct origin. A receipt-less journal
        // was rejected by lock_receipt, even if an old fixture created it.
        let stored = locked
            .existing
            .as_ref()
            .map(|transition| {
                let receipt = transition
                    .catalog_receipt
                    .as_ref()
                    .ok_or_else(receipt_changed)?;
                receipt.require_image_location(
                    desktop.version,
                    desktop.binaries,
                    desktop.payload,
                )?;
                receipt.reopen(
                    &transition.binding,
                    &locked.identity,
                    &transition.expected_retired,
                    transition.progress,
                )
            })
            .transpose()?;

        let preflight = self.receipt_preflight(&locked, desktop, &verify_pins)?;
        let scope = self.preflight_scope(&locked, desktop, &preflight)?;
        self.require_receipt_preflight(&locked, desktop, &preflight)?;
        let fresh = if stored.is_none() {
            Some(provider.acquire(&scope)?)
        } else {
            None
        };
        // After a possibly slow acquisition, check the exact old snapshot,
        // layout, and pending entry again. No mutation preceded the provider.
        self.require_receipt_preflight(&locked, desktop, &preflight)?;
        let origin = || match (&fresh, &stored) {
            (Some(receipt), None) => LegacyCatalogOrigin::First(receipt),
            (None, Some(receipt)) => LegacyCatalogOrigin::Stored(receipt),
            _ => unreachable!("one selected catalog origin"),
        };
        // A fresh source proof gives the binding; the native provider must
        // recompute the same binding on every subsequent observation.
        let seed = provider.observe(origin(), &scope)?;
        self.require_receipt_preflight(&locked, desktop, &preflight)?;
        let binding = seed.0.clone();
        if binding.legacy_source_sha256 != scope.legacy_source_sha256
            || binding.candidate_content_sha256 != preflight.observed.candidate_content_sha256
        {
            return Err(receipt_changed());
        }
        let selected = origin();
        let catalog = selected.catalog();
        let mut seed = Some(seed);
        let inventory = self.normalize_locked_receipt(
            locked,
            preflight,
            ReceiptIntent {
                binding: &binding,
                catalog,
            },
            desktop,
            &mut |observation| {
                // Parent snapshots the exact stable namespace before and
                // after each callback. A later observation can only use
                // the already selected, immutable catalog origin.
                if let Some(initial) = seed.take() {
                    return Ok(initial);
                }
                let verified = provider.observe(origin(), &scope)?;
                if verified.0.candidate_content_sha256 != observation.candidate_content_sha256 {
                    return Err(receipt_changed());
                }
                Ok(verified)
            },
            &verify_pins,
        )?;
        Ok(LegacyReceiptPreparation::Normalized { binding, inventory })
    }

    fn lock_receipt(&self, desktop: &DesktopRuntime<'_>) -> Result<LockedReceipt, InstallError> {
        self.lock_receipt_inner(desktop, false)
    }

    fn lock_receipt_inner(
        &self,
        desktop: &DesktopRuntime<'_>,
        allow_completed: bool,
    ) -> Result<LockedReceipt, InstallError> {
        parse_version(desktop.version)?;
        if !desktop.binaries.is_absolute() || !desktop.payload.is_absolute() {
            return Err(update_changed());
        }
        let transaction = self.installation_lock()?;
        self.check_not_project()?;
        let idle = self
            .try_idle_installation()?
            .ok_or_else(update_in_progress)?;
        let (slot, journal) = match self.classify_installation_journal(&idle)? {
            classification if allow_completed && classification.initial_completed_receipt() => (
                JournalSlot::Completed,
                self.read_journal_at(&idle, JournalSlot::Completed)?,
            ),
            classification => (JournalSlot::Pending, classification.pending()?),
        };
        let existing = match journal {
            None => None,
            Some(PendingJournal::Ordinary(_)) => return Err(update_in_progress()),
            Some(PendingJournal::Legacy(record)) => {
                let transition = record.legacy_transition;
                if transition.catalog_receipt.is_none() {
                    return Err(receipt_changed());
                }
                Some(transition)
            }
        };
        let identity =
            self.legacy_layout_identity_with_root(&transaction, &idle, existing.is_none())?;
        if existing
            .as_ref()
            .is_some_and(|transition| transition.layout != identity)
        {
            return Err(receipt_changed());
        }
        Ok(LockedReceipt {
            transaction,
            idle,
            identity,
            existing,
            slot,
        })
    }

    fn receipt_preflight(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<PermissionPreflight, InstallError> {
        let pending = locked
            .existing
            .as_ref()
            .map(|transition| self.exact_permission_journal(&locked.idle, transition, false))
            .transpose()?;
        let observed = observe(
            self,
            desktop,
            &locked.transaction,
            &locked.idle,
            pending.as_ref(),
        )?;
        verify_pins(&observed)?;
        let inventory = legacy_retirement::projected_inventory(
            self,
            desktop.binaries,
            locked.existing.is_some(),
        )?;
        if locked
            .existing
            .as_ref()
            .is_some_and(|transition| transition.expected_retired != inventory)
        {
            return Err(receipt_changed());
        }
        let preflight = PermissionPreflight {
            observed,
            pending,
            inventory,
        };
        self.require_receipt_preflight(locked, desktop, &preflight)?;
        Ok(preflight)
    }

    fn require_receipt_preflight(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        preflight: &PermissionPreflight,
    ) -> Result<(), InstallError> {
        if self.legacy_layout_identity_with_root(
            &locked.transaction,
            &locked.idle,
            locked.existing.is_none(),
        )? != locked.identity
            || observe(
                self,
                desktop,
                &locked.transaction,
                &locked.idle,
                preflight.pending.as_ref(),
            )? != preflight.observed
        {
            return Err(changed());
        }
        match &locked.existing {
            Some(transition) => {
                let pending = self.exact_permission_journal(&locked.idle, transition, false)?;
                if preflight.pending.as_ref() != Some(&pending) {
                    return Err(changed());
                }
            }
            None if self.read_pending_journal_at(&locked.idle)?.is_some() => return Err(changed()),
            None => {}
        }
        Ok(())
    }

    fn preflight_scope(
        &self,
        locked: &LockedReceipt,
        desktop: &DesktopRuntime<'_>,
        preflight: &PermissionPreflight,
    ) -> Result<LegacyReceiptScope, InstallError> {
        let paths = legacy_retirement::recognize_for_permission_preflight(
            self,
            desktop.binaries,
            locked.existing.is_some(),
        )?;
        let locations =
            legacy_retirement::known_source_paths(&locked.identity.path, &paths, None, None)?;
        Ok(LegacyReceiptScope {
            legacy_source_sha256: crate::legacy_catalog::source_fingerprint(&preflight.inventory)?,
            inventory: preflight.inventory.clone(),
            old_executables: locations,
        })
    }

    fn normalize_locked_receipt(
        &self,
        locked: LockedReceipt,
        preflight: PermissionPreflight,
        intent: ReceiptIntent<'_>,
        desktop: &DesktopRuntime<'_>,
        verify_source: &mut impl FnMut(
            &LegacyStablePermissionObservation,
        ) -> Result<
            (LegacyTransitionBinding, CandidateTreeObservation),
            InstallError,
        >,
        verify_pins: &impl Fn(&LegacyStablePermissionObservation) -> Result<(), InstallError>,
    ) -> Result<LegacyRetiredInventory, InstallError> {
        let ReceiptIntent { binding, catalog } = intent;
        binding.validate()?;
        self.require_receipt_preflight(&locked, desktop, &preflight)?;
        let LockedReceipt {
            transaction,
            idle,
            identity,
            existing,
            slot: JournalSlot::Pending,
        } = locked
        else {
            return Err(receipt_changed());
        };
        let PermissionPreflight {
            mut observed,
            pending,
            inventory,
        } = preflight;
        if let Some(transition) = &existing {
            transition.require_exact(binding, &identity, &inventory)?;
        }
        let capture =
            |pending: Option<&ObservedEntry>| observe(self, desktop, &transaction, &idle, pending);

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
                transition.bind_catalog_receipt(Some(receipt.clone()))?;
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
        self.exact_receipt_journal(idle, JournalSlot::Pending, expected, sync)
    }

    // Only the private receipt owner can read the completed slot. Keep
    // both-slot and ambiguous-state refusal in the same classifier.
    fn read_receipt_journal_at(
        &self,
        idle: &File,
        slot: JournalSlot,
    ) -> Result<Option<PendingJournal>, InstallError> {
        let classification = self.classify_installation_journal(idle)?;
        match (slot, classification) {
            (JournalSlot::Pending, classification) => classification.pending(),
            (JournalSlot::Completed, classification)
                if classification.initial_completed_receipt() =>
            {
                self.read_journal_at(idle, slot)
            }
            _ => Err(receipt_changed()),
        }
    }

    fn exact_receipt_journal(
        &self,
        idle: &File,
        slot: JournalSlot,
        expected: &LegacyTransition,
        sync: bool,
    ) -> Result<ObservedEntry, InstallError> {
        use crate::legacy_permissions::observe_journal;
        let before = observe_journal(self.root(), idle, slot, false)?;
        match self.read_receipt_journal_at(idle, slot)? {
            Some(PendingJournal::Legacy(record)) if record.legacy_transition == *expected => {}
            _ => return Err(receipt_changed()),
        }
        if observe_journal(self.root(), idle, slot, sync)? != before {
            return Err(receipt_changed());
        }
        Ok(before)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    mod completion;
    mod config_binding;
    mod continuity;
    mod selection;
    use crate::candidate_tree::tests::{
        Fixture, receipt_desktop, receipt_fixture, receipt_intent, replace_fixture_catalog_bytes,
    };
    use crate::legacy_catalog::test_predecessor;
    use std::os::unix::fs::{PermissionsExt, symlink};

    // Each fixture subprocess creates an ordinary umask0002 legacy tree;
    // never change process umask in a concurrently executing test harness.
    fn child(name: &str) -> bool {
        child_at(module_path!(), name)
    }

    fn child_at(module: &str, name: &str) -> bool {
        const CHILD: &str = "SVODE_TEST_RECEIPT_BOOTSTRAP_CHILD";
        let name = format!("{}::{name}", module.split_once("::").unwrap().1);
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
                legacy_lineage_sha256: None,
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
            let journal = crate::legacy_permissions::observe_journal(
                self.layout.root(),
                &idle,
                JournalSlot::Pending,
                false,
            )
            .unwrap();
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
            historical_restart_origin: None,
            historical_standby_adjustment: None,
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

    use std::sync::atomic::{AtomicUsize, Ordering};

    // Only the test fixture may mint this origin. Real runtime acquisition
    // retains its own opaque official receipt; no production origin can be
    // reconstructed from these locally provided test catalog bytes.
    struct FixtureAcquired(VerifiedDesktopReleaseCatalog);
    impl AsRef<VerifiedDesktopReleaseCatalog> for FixtureAcquired {
        fn as_ref(&self) -> &VerifiedDesktopReleaseCatalog {
            &self.0
        }
    }

    struct FixtureProvider<'a> {
        fixture: &'a Bootstrap,
        acquisitions: &'a AtomicUsize,
        recovered: &'a AtomicUsize,
        unavailable: bool,
        refuse_observation: bool,
        wrong_account: bool,
        wrong_host: bool,
        config_path: PathBuf,
    }

    impl<'a> FixtureProvider<'a> {
        fn new(
            fixture: &'a Bootstrap,
            acquisitions: &'a AtomicUsize,
            recovered: &'a AtomicUsize,
        ) -> Self {
            Self {
                fixture,
                acquisitions,
                recovered,
                unavailable: false,
                refuse_observation: false,
                wrong_account: false,
                wrong_host: false,
                config_path: fixture
                    .layout
                    .root()
                    .parent()
                    .unwrap()
                    .join("app.svode.desktop"),
            }
        }

        fn prepare(&mut self) -> Result<LegacyReceiptPreparation, InstallError> {
            self.fixture.layout.prepare_legacy_receipt_with_pins(
                &self.fixture.desktop(),
                self,
                test_predecessor::verify,
            )
        }
    }

    impl LegacyConfigTargetProvider for FixtureProvider<'_> {
        fn resolve_config_target(&mut self) -> Result<PathBuf, InstallError> {
            Ok(self.config_path.clone())
        }
    }

    impl LegacyReceiptProvider for FixtureProvider<'_> {
        type Acquired = FixtureAcquired;

        fn acquire(&mut self, scope: &LegacyReceiptScope) -> Result<Self::Acquired, InstallError> {
            self.acquisitions.fetch_add(1, Ordering::SeqCst);
            assert!(
                scope
                    .old_executables()
                    .contains(&self.fixture.layout.root().join("bin/svode"))
            );
            assert!(
                scope
                    .old_executables()
                    .contains(&self.fixture.active.join("bin/svode"))
            );
            // Deliberately give a contender time to enter the actual same
            // Layout transaction while its first caller is still acquiring.
            std::thread::sleep(Duration::from_millis(75));
            if self.unavailable {
                return Err(InstallError::new(
                    "INSTALL_LEGACY_RECEIPT_UNVERIFIED",
                    "fixture unavailable",
                ));
            }
            let catalog = &self.fixture.candidate.catalog;
            crate::release_catalog::verify_desktop_release_catalog(
                catalog.original_bytes(),
                catalog.version(),
                catalog.target(),
                catalog.catalog_asset(),
                catalog.archive_asset(),
            )
            .map(FixtureAcquired)
        }

        fn observe(
            &mut self,
            origin: LegacyCatalogOrigin<'_, Self::Acquired>,
            scope: &LegacyReceiptScope,
        ) -> Result<(LegacyTransitionBinding, CandidateTreeObservation), InstallError> {
            if self.refuse_observation {
                return Err(InstallError::new(
                    "INSTALL_LEGACY_SOURCE_UNVERIFIED",
                    "fixture native refusal",
                ));
            }
            if matches!(origin, LegacyCatalogOrigin::Stored(_)) {
                self.recovered.fetch_add(1, Ordering::SeqCst);
            }
            // Real descriptor-based native full-tree comparison against the
            // selected origin, including exact stored bytes on resume.
            let tree = crate::candidate_tree::compare_candidate_tree(
                origin.catalog(),
                &self.fixture.candidate.root,
                crate::candidate_tree::CandidateTreeOwnership::CurrentAccount,
            )?;
            let mut binding = self.fixture.binding.clone();
            binding.legacy_source_sha256 = scope.legacy_source_sha256().to_owned();
            binding.candidate_content_sha256 = self.fixture.desktop().immutable_image_sha256()?;
            if self.wrong_account {
                binding.account_identity_sha256 = "9".repeat(64);
            }
            if self.wrong_host {
                binding.host_identity_sha256 = "8".repeat(64);
            }
            if let LegacyCatalogOrigin::Stored(stored) = origin {
                stored.require_same_tree(&tree)?;
            }
            Ok((binding, tree))
        }
    }

    #[test]
    fn legacy_receipt_provider_serializes_first_and_offline_waiters() {
        if !child("legacy_receipt_provider_serializes_first_and_offline_waiters") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let barrier = std::sync::Barrier::new(2);
        let (first, second) = std::thread::scope(|threads| {
            let call = || {
                barrier.wait();
                FixtureProvider::new(&fixture, &acquisitions, &recovered)
                    .prepare()
                    .unwrap()
            };
            let a = threads.spawn(call);
            let b = threads.spawn(call);
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_eq!(first, second);
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
        assert!(recovered.load(Ordering::SeqCst) > 0);
        let LegacyReceiptPreparation::Normalized { binding, inventory } = first else {
            panic!("normalized intent");
        };
        fixture.exact_normalized(&inventory);
        let before = fs::read(fixture.journal()).unwrap();
        let inode = fs::metadata(fixture.journal()).unwrap().ino();
        let mut restarted = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        restarted.unavailable = true;
        assert_eq!(
            restarted.prepare().unwrap(),
            LegacyReceiptPreparation::Normalized { binding, inventory }
        );
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
        assert_eq!(fs::metadata(fixture.journal()).unwrap().ino(), inode);
    }

    #[test]
    fn legacy_receipt_provider_failure_before_receipt_never_changes() {
        if !child("legacy_receipt_provider_failure_before_receipt_never_changes") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        provider.unavailable = true;
        assert!(provider.prepare().is_err());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
        assert_eq!(mode(fixture.layout.root()), 0o775);
        assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
        assert!(!fixture.journal().exists());
        provider.unavailable = false;
        provider.refuse_observation = true;
        assert!(provider.prepare().is_err());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 2);
        assert_eq!(mode(fixture.layout.root()), 0o775);
        assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
        assert!(!fixture.journal().exists());
        provider.refuse_observation = false;
        assert!(provider.prepare().is_ok());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn legacy_receipt_provider_never_fetches_for_unrecognized_or_existing_unverified_intents() {
        if !child(
            "legacy_receipt_provider_never_fetches_for_unrecognized_or_existing_unverified_intents",
        ) {
            return;
        }
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let fixture = Bootstrap::synthetic();
        let mut provider = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        let absent = Layout::at(fixture.layout.root().with_file_name("absent"));
        assert!(
            absent
                .prepare_legacy_receipt_with_pins(
                    &fixture.desktop(),
                    &mut provider,
                    test_predecessor::verify
                )
                .is_err()
        );
        fs::create_dir(absent.root()).unwrap();
        assert!(
            absent
                .prepare_legacy_receipt_with_pins(
                    &fixture.desktop(),
                    &mut provider,
                    test_predecessor::verify
                )
                .is_err()
        );
        // Exact complete namespace but a wrong immutable old pin.
        fs::write(
            fixture.layout.root().join("bin/svode"),
            b"unknown predecessor",
        )
        .unwrap();
        assert!(provider.prepare().is_err());
        let fixture = Bootstrap::synthetic();
        let mut provider = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        fs::write(fixture.journal(), b"{ malformed receipt").unwrap();
        assert!(provider.prepare().is_err());
        fs::remove_file(fixture.journal()).unwrap();
        let ordinary = Pending {
            candidate: "desktop-0.0.12-ab".into(),
            previous: None,
            standalone: None,
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
            historical_restart_origin: None,
            historical_standby_adjustment: None,
        };
        fs::write(fixture.journal(), serde_json::to_vec(&ordinary).unwrap()).unwrap();
        assert!(provider.prepare().is_err());
        fs::remove_file(fixture.journal()).unwrap();
        fs::set_permissions(fixture.layout.root(), fs::Permissions::from_mode(0o755)).unwrap();
        let (_, inventory) = receipt_intent(&fixture.desktop());
        fixture
            .layout
            .begin_legacy_transition(&fixture.binding, &inventory)
            .unwrap();
        assert!(provider.prepare().is_err());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn legacy_receipt_provider_stored_mismatch_never_falls_back() {
        if !child("legacy_receipt_provider_stored_mismatch_never_falls_back") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        assert!(provider.prepare().is_ok());
        let before = fs::read(fixture.journal()).unwrap();
        provider.wrong_account = true;
        assert!(provider.prepare().is_err());
        provider.wrong_account = false;
        provider.refuse_observation = true;
        assert!(provider.prepare().is_err());
        provider.refuse_observation = false;
        // A changed physical source cannot match the old catalog and receipt.
        fs::write(fixture.bin.join("svode-desktop"), b"changed image").unwrap();
        assert!(provider.prepare().is_err());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
    }

    #[test]
    fn legacy_receipt_provider_identifies_later_without_normalizing_or_fetching() {
        if !child("legacy_receipt_provider_identifies_later_without_normalizing_or_fetching") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        let LegacyReceiptPreparation::Normalized { binding, inventory } =
            provider.prepare().unwrap()
        else {
            panic!("normalized intent");
        };
        fixture
            .layout
            .prepare_legacy_candidate(&binding, &inventory, &fixture.desktop())
            .unwrap();
        let before = fs::read(fixture.journal()).unwrap();
        assert_eq!(
            provider.prepare().unwrap(),
            LegacyReceiptPreparation::LaterPending {
                progress: LegacyTransitionProgress::Retiring
            }
        );
        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
        // This existing fixture-only owner establishes later retirement;
        // the new receipt provider must merely identify and reobserve it.
        fixture
            .layout
            .retire_legacy_stable_namespace(&binding, &inventory, || Ok(()))
            .unwrap();
        let before = fs::read(fixture.journal()).unwrap();
        assert_eq!(
            provider.prepare().unwrap(),
            LegacyReceiptPreparation::LaterPending {
                progress: LegacyTransitionProgress::RetiredTopology
            }
        );
        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
        provider.wrong_account = true;
        assert!(provider.prepare().is_err());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }

    // Observe the exact current journal only inside the fixture's already
    // leased transaction or between invocations. No fixture reenters Layout.
    fn transition(fixture: &Bootstrap) -> LegacyTransition {
        let pending: LegacyPendingRecord =
            serde_json::from_slice(&fs::read(fixture.journal()).unwrap()).unwrap();
        pending.legacy_transition
    }

    fn boot_generation(value: char) -> crate::LegacyBootGeneration {
        crate::LegacyBootGeneration {
            platform: if cfg!(target_os = "macos") {
                crate::LegacyBootPlatform::Macos
            } else {
                crate::LegacyBootPlatform::Linux
            },
            generation_sha256: value.to_string().repeat(64),
        }
    }

    struct OfflineFixture<'a, F> {
        provider: FixtureProvider<'a>,
        before: F,
    }

    impl<F: FnMut(&LegacyReceiptScope) -> Result<(), InstallError>> LegacyReceiptProvider
        for OfflineFixture<'_, F>
    {
        type Acquired = FixtureAcquired;

        fn acquire(&mut self, _: &LegacyReceiptScope) -> Result<Self::Acquired, InstallError> {
            panic!("offline retirement must never acquire")
        }

        fn observe(
            &mut self,
            origin: LegacyCatalogOrigin<'_, Self::Acquired>,
            scope: &LegacyReceiptScope,
        ) -> Result<(LegacyTransitionBinding, CandidateTreeObservation), InstallError> {
            assert!(matches!(&origin, LegacyCatalogOrigin::Stored(_)));
            (self.before)(scope)?;
            self.provider.observe(origin, scope)
        }
    }

    impl<F: FnMut(&LegacyReceiptScope) -> Result<(), InstallError>> LegacyConfigTargetProvider
        for OfflineFixture<'_, F>
    {
        fn resolve_config_target(&mut self) -> Result<PathBuf, InstallError> {
            self.provider.resolve_config_target()
        }
    }

    fn advance_fixture<P: LegacyConfigTargetProvider>(
        fixture: &Bootstrap,
        provider: &mut P,
        generation: &crate::LegacyBootGeneration,
    ) -> Result<LegacyBootBoundary, InstallError> {
        Layout::at(fixture.layout.root().to_owned()).advance_legacy_receipt_with_pins(
            &fixture.desktop(),
            provider,
            || Ok(generation.clone()),
            test_predecessor::verify,
        )
    }

    fn interrupted() -> InstallError {
        InstallError::new("FIXTURE_INTERRUPTED", "No fresh source observation")
    }

    fn assert_retired_pending(
        fixture: &Bootstrap,
        original: &LegacyTransition,
        b0: &crate::LegacyBootGeneration,
    ) {
        let now = transition(fixture);
        assert_eq!(now.catalog_receipt, original.catalog_receipt);
        assert_eq!(now.binding, original.binding);
        assert_eq!(now.expected_retired, original.expected_retired);
        assert_eq!(now.progress, LegacyTransitionProgress::RetiredTopology);
        assert_eq!(now.boot_baseline.as_ref(), Some(b0));
        assert!(!fixture.layout.root().join("current").exists());
        assert!(!fixture.layout.root().join("standalone").exists());
        assert!(!fixture.active.exists());
        let candidate = now.candidate.as_ref().unwrap();
        assert!(fixture.layout.runtime_dir(&candidate.id).is_dir());
        assert!(
            fixture
                .layout
                .root()
                .join(".legacy-retired/runtime-desktop-0.0.11-abc")
                .is_dir()
        );
        for name in crate::LAUNCHERS {
            assert_eq!(
                fs::read(fixture.layout.root().join("bin").join(name)).unwrap(),
                fs::read(fixture.bin.join(crate::LAUNCHER_BINARY)).unwrap()
            );
        }
        assert!(fixture.layout.guard_ordinary_pending().is_err());
        assert!(fixture.journal().is_file());
    }

    #[test]
    fn legacy_receipt_advance_exact_stage_retire_boot_and_offline_reopens() {
        if !child("legacy_receipt_advance_exact_stage_retire_boot_and_offline_reopens") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut initial = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        initial.prepare().unwrap();
        let original = transition(&fixture);
        let b0 = boot_generation('a');
        let saw_candidate = std::cell::Cell::new(false);
        let saw_moved = std::cell::Cell::new(false);
        let saw_stage = std::cell::Cell::new(false);
        let mut provider =
            OfflineFixture {
                provider: initial,
                before: |scope: &LegacyReceiptScope| {
                    let record = transition(&fixture);
                    assert_eq!(record.catalog_receipt, original.catalog_receipt);
                    assert!(
                        scope
                            .old_executables()
                            .contains(&fixture.layout.root().join("bin/svode"))
                    );
                    assert!(
                        scope
                            .old_executables()
                            .contains(&fixture.active.join("bin/svode"))
                    );
                    if let Some(candidate) = &record.candidate {
                        assert!(
                            scope.old_executables().contains(
                                &fixture
                                    .layout
                                    .runtime_dir(&candidate.id)
                                    .join("bin/svode-server")
                            )
                        );
                        saw_candidate.set(true);
                    }
                    if fixture
                        .layout
                        .root()
                        .join(".legacy-retired/runtime-desktop-0.0.11-abc")
                        .is_dir()
                    {
                        assert!(
                            scope.old_executables().contains(
                                &fixture
                                    .layout
                                    .root()
                                    .join(".legacy-retired/runtime-desktop-0.0.11-abc/bin/svode")
                            )
                        );
                        saw_moved.set(true);
                    }
                    if let Some(replacement) = &record.launcher_replacement {
                        assert!(scope.old_executables().contains(
                            &fixture.layout.root().join(&replacement.stage).join("svode")
                        ));
                        saw_stage.set(true);
                    }
                    Ok(())
                },
            };
        let data = fixture._home.path().join("unrelated");
        fs::write(&data, b"untouched data").unwrap();
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &b0).unwrap(),
            LegacyBootBoundary::AwaitingRestart
        );
        assert!(saw_candidate.get() && saw_moved.get() && saw_stage.get());
        assert_retired_pending(&fixture, &original, &b0);
        assert_ne!(
            transition(&fixture).continuity_seal.as_deref().unwrap(),
            UNSEALED_CONTINUITY
        );
        let before = fs::read(fixture.journal()).unwrap();
        let pending_inode = fs::metadata(fixture.journal()).unwrap().ino();
        let calls = recovered.load(Ordering::SeqCst);
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &b0).unwrap(),
            LegacyBootBoundary::AwaitingRestart
        );
        assert!(recovered.load(Ordering::SeqCst) > calls);
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &boot_generation('b')).unwrap(),
            LegacyBootBoundary::ChangedGeneration
        );
        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
        assert_eq!(
            fs::metadata(fixture.journal()).unwrap().ino(),
            pending_inode
        );
        assert_eq!(fs::read(data).unwrap(), b"untouched data");
        assert_retired_pending(&fixture, &original, &b0);
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn legacy_receipt_advance_retries_bound_stage_and_partial_retirement() {
        if !child("legacy_receipt_advance_retries_bound_stage_and_partial_retirement") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut initial = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        initial.prepare().unwrap();
        let original = transition(&fixture);
        let b0 = boot_generation('a');
        let stop = std::cell::Cell::new(0);
        let mut provider = OfflineFixture {
            provider: initial,
            before: |_: &LegacyReceiptScope| {
                let now = transition(&fixture);
                assert_eq!(now.catalog_receipt, original.catalog_receipt);
                let moved = fixture
                    .layout
                    .root()
                    .join(".legacy-retired/runtime-desktop-0.0.11-abc")
                    .exists();
                let exchanged = now
                    .launcher_replacement
                    .as_ref()
                    .is_some_and(|replacement| {
                        fixture.layout.root().join(&replacement.stage).exists()
                            && fs::read(fixture.layout.root().join("bin/svode")).unwrap()
                                == fs::read(fixture.bin.join(crate::LAUNCHER_BINARY)).unwrap()
                    });
                if (stop.get() == 0 && now.candidate.is_some())
                    || (stop.get() == 1 && moved)
                    || (stop.get() == 2 && exchanged)
                {
                    return Err(interrupted());
                }
                Ok(())
            },
        };
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &b0)
                .unwrap_err()
                .code,
            "FIXTURE_INTERRUPTED"
        );
        let staged = transition(&fixture);
        assert!(staged.candidate.is_some() && staged.stable_retirement.is_none());
        assert!(fixture.layout.root().join("current").is_symlink());
        assert!(fixture.active.is_dir());
        stop.set(1);
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &b0)
                .unwrap_err()
                .code,
            "FIXTURE_INTERRUPTED"
        );
        let partial = transition(&fixture);
        assert_eq!(partial.candidate, staged.candidate);
        assert!(partial.stable_retirement.is_some() && partial.boot_baseline.is_none());
        assert!(!fixture.active.exists());
        assert!(
            fixture
                .layout
                .root()
                .join(".legacy-retired/runtime-desktop-0.0.11-abc")
                .is_dir()
        );
        assert!(fixture.layout.root().join("current").is_symlink());
        stop.set(2);
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &b0)
                .unwrap_err()
                .code,
            "FIXTURE_INTERRUPTED"
        );
        let exchange = transition(&fixture);
        let replacement = exchange.launcher_replacement.as_ref().unwrap();
        assert_eq!(exchange, partial);
        assert!(fixture.layout.root().join(&replacement.stage).is_dir());
        assert!(!fixture.layout.root().join(".legacy-retired/bin").exists());
        stop.set(3);
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &b0).unwrap(),
            LegacyBootBoundary::AwaitingRestart
        );
        assert_eq!(transition(&fixture).candidate, staged.candidate);
        assert_retired_pending(&fixture, &original, &b0);
        assert_ne!(
            transition(&fixture).continuity_seal.as_deref().unwrap(),
            UNSEALED_CONTINUITY
        );
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn legacy_receipt_advance_boot_post_write_failure_keeps_original_b0() {
        if !child("legacy_receipt_advance_boot_post_write_failure_keeps_original_b0") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut initial = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        initial.prepare().unwrap();
        let original = transition(&fixture);
        let b0 = boot_generation('a');
        let mut provider = OfflineFixture {
            provider: initial,
            before: |_: &LegacyReceiptScope| Ok(()),
        };
        let mut boots = 0;
        let result = fixture.layout.advance_legacy_receipt_with_pins(
            &fixture.desktop(),
            &mut provider,
            || {
                boots += 1;
                if boots == 3 {
                    Err(interrupted())
                } else {
                    Ok(b0.clone())
                }
            },
            test_predecessor::verify,
        );
        assert_eq!(result.unwrap_err().code, "FIXTURE_INTERRUPTED");
        assert_eq!(boots, 3);
        assert_retired_pending(&fixture, &original, &b0);
        assert_eq!(
            transition(&fixture).continuity_seal.as_deref(),
            Some(UNSEALED_CONTINUITY)
        );
        let before = fs::read(fixture.journal()).unwrap();
        assert!(advance_fixture(&fixture, &mut provider, &boot_generation('b')).is_err());
        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &b0).unwrap(),
            LegacyBootBoundary::AwaitingRestart
        );
        assert_ne!(
            transition(&fixture).continuity_seal.as_deref().unwrap(),
            UNSEALED_CONTINUITY
        );
        let sealed = fs::read(fixture.journal()).unwrap();
        assert_ne!(sealed, before);
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &boot_generation('b')).unwrap(),
            LegacyBootBoundary::ChangedGeneration
        );
        assert_eq!(fs::read(fixture.journal()).unwrap(), sealed);
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn legacy_receipt_advance_refuses_replacement_around_boot_read() {
        if !child("legacy_receipt_advance_refuses_replacement_around_boot_read") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut initial = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        initial.prepare().unwrap();
        let original = transition(&fixture);
        let b0 = boot_generation('a');
        let mut provider = OfflineFixture {
            provider: initial,
            before: |_: &LegacyReceiptScope| Ok(()),
        };
        let result = fixture.layout.advance_legacy_receipt_with_pins(
            &fixture.desktop(),
            &mut provider,
            || {
                let record = transition(&fixture);
                assert_eq!(record.progress, LegacyTransitionProgress::RetiredTopology);
                assert!(record.boot_baseline.is_none());
                let candidate = fixture.layout.runtime_dir(&record.candidate.unwrap().id);
                let original_dir = fixture._home.path().join("old-candidate-root");
                fs::rename(&candidate, &original_dir).unwrap();
                fs::create_dir(&candidate).unwrap();
                fs::set_permissions(&candidate, fs::Permissions::from_mode(0o755)).unwrap();
                for entry in fs::read_dir(original_dir).unwrap() {
                    let entry = entry.unwrap();
                    fs::rename(entry.path(), candidate.join(entry.file_name())).unwrap();
                }
                // The image bytes and record remain exactly the same but the
                // candidate directory's physical identity changed in the sample.
                Ok(b0.clone())
            },
            test_predecessor::verify,
        );
        assert_eq!(
            result.unwrap_err().code,
            "INSTALL_LEGACY_BOOT_OBSERVATION_CHANGED"
        );
        let now = transition(&fixture);
        assert_eq!(now.catalog_receipt, original.catalog_receipt);
        assert!(now.boot_baseline.is_none());
        assert!(!fixture.layout.root().join("current").exists());
        assert!(fixture.layout.guard_ordinary_pending().is_err());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn legacy_receipt_advance_never_adopts_unbound_candidate() {
        if !child("legacy_receipt_advance_never_adopts_unbound_candidate") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut initial = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        initial.prepare().unwrap();
        let original = transition(&fixture);
        let b0 = boot_generation('a');
        let calls = std::cell::Cell::new(0);
        let mut provider = OfflineFixture {
            provider: initial,
            before: |_: &LegacyReceiptScope| {
                calls.set(calls.get() + 1);
                if fs::read_dir(fixture.layout.root().join("runtimes"))
                    .unwrap()
                    .count()
                    > 1
                {
                    assert!(transition(&fixture).candidate.is_none());
                    return Err(interrupted());
                }
                Ok(())
            },
        };
        assert_eq!(
            advance_fixture(&fixture, &mut provider, &b0)
                .unwrap_err()
                .code,
            "FIXTURE_INTERRUPTED"
        );
        assert_eq!(transition(&fixture), original);
        assert!(fixture.layout.root().join("current").is_symlink() && fixture.active.is_dir());
        let before = calls.get();
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        assert_eq!(calls.get(), before);
        assert_eq!(transition(&fixture), original);
        assert_eq!(
            fs::read_dir(fixture.layout.root().join("runtimes"))
                .unwrap()
                .count(),
            2
        );
        assert!(!fixture.layout.root().join(".legacy-retired").exists());
    }

    #[test]
    fn legacy_receipt_advance_refuses_unverified_intents_and_next_effect() {
        if !child("legacy_receipt_advance_refuses_unverified_intents_and_next_effect") {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut initial = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        let b0 = boot_generation('a');
        let calls = std::cell::Cell::new(0);
        let mut provider = OfflineFixture {
            provider: FixtureProvider::new(&fixture, &acquisitions, &recovered),
            before: |_: &LegacyReceiptScope| {
                calls.set(calls.get() + 1);
                Ok(())
            },
        };
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        fs::write(fixture.journal(), b"{ malformed").unwrap();
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        let ordinary = Pending {
            candidate: "desktop-0.0.12-ab".into(),
            previous: None,
            standalone: None,
            phase: Phase::Waiting,
            confirmation: None,
            error: None,
            historical_restart_origin: None,
            historical_standby_adjustment: None,
        };
        fs::write(fixture.journal(), serde_json::to_vec(&ordinary).unwrap()).unwrap();
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        fs::remove_file(fixture.journal()).unwrap();
        fs::set_permissions(fixture.layout.root(), fs::Permissions::from_mode(0o755)).unwrap();
        let (_, inventory) = receipt_intent(&fixture.desktop());
        fixture
            .layout
            .begin_legacy_transition(&fixture.binding, &inventory)
            .unwrap();
        let unreceipted = fs::read(fixture.journal()).unwrap();
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        assert_eq!(fs::read(fixture.journal()).unwrap(), unreceipted);
        fs::remove_file(fixture.journal()).unwrap();
        fs::set_permissions(fixture.layout.root(), fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(calls.get(), 0);
        initial.prepare().unwrap();
        let original = transition(&fixture);
        let before = fs::read(fixture.journal()).unwrap();
        provider.provider.wrong_account = true;
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        provider.provider.wrong_account = false;
        provider.provider.refuse_observation = true;
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        provider.provider.refuse_observation = false;
        // Unknown root entry, loosened old mode and changed source all fail
        // before candidate staging, without any permission repair.
        let unknown = fixture.layout.root().join("unrecognized");
        fs::write(&unknown, b"untouched").unwrap();
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        fs::remove_file(&unknown).unwrap();
        fs::set_permissions(
            fixture.active.join("runtime.json"),
            fs::Permissions::from_mode(0o664),
        )
        .unwrap();
        let count = calls.get();
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        assert_eq!(calls.get(), count);
        assert_eq!(mode(&fixture.active.join("runtime.json")), 0o664);
        fs::set_permissions(
            fixture.active.join("runtime.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        fs::write(fixture.bin.join("svode-desktop"), b"changed source").unwrap();
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        assert_eq!(fs::read(fixture.journal()).unwrap(), before);
        assert_eq!(transition(&fixture), original);
        assert!(fixture.active.is_dir() && fixture.layout.root().join("current").is_symlink());
        assert_eq!(
            fs::read_dir(fixture.layout.root().join("runtimes"))
                .unwrap()
                .count(),
            1
        );
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn legacy_receipt_advance_refuses_journal_or_topology_replacement_during_observation() {
        if !child(
            "legacy_receipt_advance_refuses_journal_or_topology_replacement_during_observation",
        ) {
            return;
        }
        let fixture = Bootstrap::synthetic();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut initial = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        initial.prepare().unwrap();
        let original = transition(&fixture);
        let b0 = boot_generation('a');
        let mut provider = OfflineFixture {
            provider: initial,
            before: |_: &LegacyReceiptScope| {
                // Byte-identical replacement is not the same held pending entry.
                let replacement = fixture._home.path().join("replacement-journal");
                fs::copy(fixture.journal(), &replacement).unwrap();
                fs::rename(replacement, fixture.journal()).unwrap();
                Ok(())
            },
        };
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        assert_eq!(transition(&fixture), original);
        assert!(fixture.active.is_dir());
        let initial = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        let changed = std::cell::Cell::new(false);
        let mut provider = OfflineFixture {
            provider: initial,
            before: |_: &LegacyReceiptScope| {
                let now = transition(&fixture);
                if let Some(candidate) = &now.candidate
                    && !changed.get()
                {
                    // A content-identical source receipt does not authorize a
                    // replaced immutable staged runtime.
                    fs::write(
                        fixture.layout.runtime_dir(&candidate.id).join("bin/svode"),
                        b"tampered",
                    )
                    .unwrap();
                    changed.set(true);
                }
                Ok(())
            },
        };
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        assert!(changed.get());
        let now = transition(&fixture);
        assert_eq!(now.catalog_receipt, original.catalog_receipt);
        assert!(now.candidate.is_some() && now.stable_retirement.is_none());
        assert!(fixture.active.is_dir());
        assert!(fixture.layout.root().join("current").is_symlink());
        assert!(advance_fixture(&fixture, &mut provider, &b0).is_err());
        assert_eq!(transition(&fixture), now);
    }

    #[test]
    #[ignore = "requires the exact retained official legacy app or DEB root"]
    fn legacy_receipt_advance_actual_released_pins() {
        if !child("legacy_receipt_advance_actual_released_pins") {
            return;
        }
        let fixture = actual_released_fixture();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut initial = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        fixture
            .layout
            .prepare_legacy_receipt(&fixture.desktop(), &mut initial)
            .unwrap();
        let original = transition(&fixture);
        let b0 = boot_generation('a');
        let mut provider = OfflineFixture {
            provider: initial,
            before: |_: &LegacyReceiptScope| Ok(()),
        };
        assert_eq!(
            fixture
                .layout
                .advance_legacy_receipt(&fixture.desktop(), &mut provider, || Ok(b0.clone()))
                .unwrap(),
            crate::LegacyReceiptAdvance::AwaitingRestart
        );
        assert_retired_pending(&fixture, &original, &b0);
        assert_ne!(
            transition(&fixture).continuity_seal.as_deref().unwrap(),
            UNSEALED_CONTINUITY
        );
        let bytes = fs::read(fixture.journal()).unwrap();
        assert_eq!(
            fixture
                .layout
                .advance_legacy_receipt(&fixture.desktop(), &mut provider, || Ok(boot_generation(
                    'b'
                )))
                .unwrap(),
            crate::LegacyReceiptAdvance::PreparedSelected
        );
        assert_ne!(fs::read(fixture.journal()).unwrap(), bytes);
        let selected = transition(&fixture);
        let stage = selected.selection.as_ref().unwrap();
        assert_ne!(stage.selection_seal, UNSEALED_CONTINUITY);
        assert_eq!(selected.catalog_receipt, original.catalog_receipt);
        assert!(fixture.layout.guard_ordinary_pending().is_err());
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
    }

    #[test]
    #[ignore = "requires the exact retained official legacy app or DEB root"]
    fn legacy_receipt_bootstrap_actual_released_pins() {
        if !child("legacy_receipt_bootstrap_actual_released_pins") {
            return;
        }
        let fixture = actual_released_fixture();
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
    #[test]
    #[ignore = "requires the exact retained official legacy app or DEB root"]
    fn legacy_receipt_provider_actual_released_pins() {
        if !child("legacy_receipt_provider_actual_released_pins") {
            return;
        }
        let fixture = actual_released_fixture();
        let acquisitions = AtomicUsize::new(0);
        let recovered = AtomicUsize::new(0);
        let mut provider = FixtureProvider::new(&fixture, &acquisitions, &recovered);
        let result = fixture
            .layout
            .prepare_legacy_receipt(&fixture.desktop(), &mut provider)
            .unwrap();
        let LegacyReceiptPreparation::Normalized { ref inventory, .. } = result else {
            panic!("normalized intent");
        };
        fixture.exact_normalized(inventory);
        provider.unavailable = true;
        assert_eq!(
            fixture
                .layout
                .prepare_legacy_receipt(&fixture.desktop(), &mut provider)
                .unwrap(),
            result
        );
        assert_eq!(acquisitions.load(Ordering::SeqCst), 1);
        assert!(recovered.load(Ordering::SeqCst) > 0);
    }

    fn actual_released_fixture() -> Bootstrap {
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
        Bootstrap::new(|launchers, copied| {
            for name in crate::LAUNCHERS {
                let path = launchers.join(name);
                fs::copy(source.join(launcher), &path).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o775)).unwrap();
            }
            copy_tree(&source.join(payload), copied);
        })
    }
}
