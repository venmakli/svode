//! A recovery-only claim for the registered configuration conflict. It
//! retains the startup cut and cannot enter ordinary repository admission.

use super::*;
use svode_core::space_config::{self, SpaceConfigError, Unreadable};

pub struct ProtectedConfigRepair<'a> {
    runtime: &'a ProjectRuntime,
    gate: &'a StartupGate,
    address: &'a ProjectAddress,
    registration: Registration,
    before: RegistrationCut,
    anchor: Arc<RoutineDiscoveryCut>,
    lease: ProjectLease,
    file: same_file::Handle,
    database: DatabaseIncarnation,
    _lifecycle: tokio::sync::OwnedMutexGuard<()>,
    _scan: tokio::sync::MutexGuard<'a, ()>,
}

impl ProjectRuntime {
    pub async fn begin_protected_config_repair<'a>(
        &'a self,
        address: &'a ProjectAddress,
        path: &Path,
        root: &Path,
        lease: ProjectLease,
    ) -> Result<Option<ProtectedConfigRepair<'a>>, RuntimeError> {
        let Some(gate) = &self.startup else {
            return Ok(None);
        };
        let denied = || RuntimeError::AddressDenied;
        let lifecycle = self.lifecycle_gate(root).lock_owned().await;
        let scan = gate.scan.lock().await;
        let (before, registration, anchor) = {
            let inventory = gate.inventory.lock().unwrap();
            let cut = inventory.registrations.as_ref().ok_or_else(denied)?;
            let entry = cut
                .available
                .iter()
                .find(|entry| {
                    address == &gate.host.local_project_address(entry.id.clone())
                        && path == Path::new(&entry.path)
                        && root == entry.root
                })
                .ok_or_else(denied)?;
            if !gate.allows_config_fallback(&inventory, entry, Some(&lease))
                || cut.trees.contains_key(&entry.id)
            {
                return Err(denied());
            }
            (
                cut.clone(),
                entry.clone(),
                inventory.anchor.clone().ok_or_else(denied)?,
            )
        };
        let database = DatabaseIncarnation::existing_recovery_store(root).ok_or_else(denied)?;
        let repair = ProtectedConfigRepair {
            runtime: self,
            gate,
            address,
            registration,
            before,
            anchor,
            lease,
            file: same_file::Handle::from_path(root.join(crate::git::config_repair::CONFIG_PATH))
                .map_err(|_| denied())?,
            database,
            _lifecycle: lifecycle,
            _scan: scan,
        };
        repair.current().then_some(Some(repair)).ok_or_else(denied)
    }
}

impl ProtectedConfigRepair<'_> {
    fn source_current(&self) -> bool {
        let entry = &self.registration;
        self.gate
            .recovery_claim(entry)
            .is_some_and(|claim| claim.matches_generation(&self.lease.observe_generation()))
            && self.lease.validate(Path::new(&entry.path)).is_ok()
            && self.lease.validate(&entry.root).is_ok()
            && crate::git::config_repair::exact_file(&entry.root).is_ok()
            && same_file::Handle::from_path(entry.root.join(crate::git::config_repair::CONFIG_PATH))
                .is_ok_and(|file| file == self.file)
            && self.database.matches_existing_recovery_store(&entry.root)
    }

    pub(crate) fn file_current(&self, file: &same_file::Handle) -> bool {
        &self.file == file && self.current()
    }

    pub(crate) fn current(&self) -> bool {
        let inventory = self.gate.inventory.lock().unwrap();
        inventory.registrations.as_ref() == Some(&self.before)
            && self
                .gate
                .allows_config_fallback(&inventory, &self.registration, Some(&self.lease))
            && self.source_current()
            && matches!(
                space_config::read(&self.registration.root),
                Err(SpaceConfigError::Unreadable(Unreadable::Conflict))
            )
    }

    pub(crate) async fn finish(self, resolved_contents: &[u8]) -> Result<(), RuntimeError> {
        let denied = |_| RuntimeError::AddressDenied;
        let cut = self.gate.registrations().map_err(denied)?;
        let current = || {
            self.source_current()
                && std::fs::read(
                    self.registration
                        .root
                        .join(crate::git::config_repair::CONFIG_PATH),
                )
                .is_ok_and(|bytes| bytes == resolved_contents)
        };
        if !current() || !cut.after_config_repair(&self.before, &self.registration) {
            return Err(RuntimeError::AddressDenied);
        }
        let target = self
            .gate
            .target(self.address, &cut, &self.lease)
            .map_err(denied)?;
        if target
            .spaces
            .iter()
            .any(|space| space.readiness == SpaceReadiness::Broken)
        {
            return Err(RuntimeError::AddressDenied);
        }
        // Under the existing scan lock, publish only this project's proven
        // change to the complete cut, after all existing stores are verified.
        if !Box::pin(self.gate.observe_exact_source(
            self.address,
            self.runtime.routines(),
            &cut,
            &self.lease,
            &target,
            self.lease.observe_generation(),
            Some((&self.anchor, &|| {})),
            true,
            Some(&current),
        ))
        .await
        .map_err(denied)?
            || !self.runtime.startup_allows_path(&self.registration.root)
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }
}
