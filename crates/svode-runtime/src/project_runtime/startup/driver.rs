//! Publish a catalogue only from retained, independently verified project leases.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupRecoveryState {
    Clean,
    Blocked,
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StartupRecoveryProject {
    pub address: ProjectAddress,
    pub state: StartupRecoveryState,
}
#[derive(Debug, PartialEq, Eq)]
pub struct StartupRecoveryReport {
    pub state: StartupRecoveryState,
    pub projects: Vec<StartupRecoveryProject>,
}

impl StartupRecoveryReport {
    fn unknown(mut self) -> Self {
        self.state = StartupRecoveryState::Unknown;
        for project in &mut self.projects {
            project.state = StartupRecoveryState::Unknown;
        }
        self
    }
}

impl StartupGate {
    /// Recheck each retained project and lease generation against
    /// the original complete registration snapshot. This is also usable
    /// within the native namespace transaction; it takes no second one.
    pub(super) fn verify_complete_sources(
        &self,
        registrations: &RegistrationCut,
    ) -> Result<(), ProjectStartupError> {
        if self.observe_registrations()? != *registrations
            || !self
                .inventory
                .lock()
                .unwrap()
                .clean
                .iter()
                .all(|(address, clean)| {
                    if registrations.detached(&clean.target.registration) {
                        // Keep the witness of this exact generation. It
                        // cannot admit the detached registration.
                        self.retains_clean_claim(clean)
                    } else {
                        self.is_current(address, registrations, clean)
                    }
                })
        {
            return Err(ProjectStartupError::Unverified);
        }
        Ok(())
    }

    // A retry can prove the same published clean sources without closing
    // all live MCP observations in the middle of the synchronous readback.
    fn published_clean(&self, inventory: &Inventory, registrations: &RegistrationCut) -> bool {
        inventory.publication == Publication::CompleteDriver
            && inventory.changing.is_none()
            && inventory.registrations.as_ref() == Some(registrations)
            && registrations.available.iter().all(|entry| {
                self.allows_in_cut(
                    inventory,
                    registrations,
                    &self.host.local_project_address(entry.id.clone()),
                )
            })
    }
}
impl ProjectRuntime {
    pub(crate) async fn prove_clean_startup(&self) -> Result<(), ProjectStartupError> {
        let report = self.refresh_project_catalogue().await?;
        if report.state != StartupRecoveryState::Clean {
            return Err(ProjectStartupError::Unverified);
        }
        Ok(())
    }
    pub async fn refresh_project_catalogue(
        &self,
    ) -> Result<StartupRecoveryReport, ProjectStartupError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(ProjectStartupError::Unverified)?;
        let observed = gate.registration_snapshot().ok();
        let complete = observed.as_ref().filter(|cut| cut.verified());
        let candidates = complete
            .map(|cut| cut.available.as_slice())
            .unwrap_or_default();
        let mut report = StartupRecoveryReport {
            state: StartupRecoveryState::Unknown,
            projects: candidates
                .iter()
                .map(|entry| StartupRecoveryProject {
                    address: gate.host.local_project_address(entry.id.clone()),
                    state: StartupRecoveryState::Unknown,
                })
                .chain(
                    complete
                        .iter()
                        .flat_map(|cut| &cut.unavailable)
                        .map(|entry| StartupRecoveryProject {
                            address: gate.host.local_project_address(entry.id.clone()),
                            state: StartupRecoveryState::Blocked,
                        }),
                )
                .collect(),
        };
        // The same locks as the individual startup routes: all selected
        // lifecycle gates in a stable root order, then the existing scan
        // lock. No reentrant acquisition or state mutex across awaits.
        let mut roots: Vec<_> = candidates.iter().map(|entry| &entry.root).collect();
        roots.sort();
        let mut holds = Vec::with_capacity(roots.len());
        for root in roots {
            holds.push(self.lifecycle_gate(root).lock_owned().await);
        }
        let _scan = gate.scan.lock().await;
        let Some(cut) = complete else {
            gate.unknown();
            // A diagnostic-only catalogue still pins the saved addresses.
            // An external edit must not look like a verified removal.
            if let Some(cut) = observed {
                let mut inventory = gate.inventory.lock().unwrap();
                inventory.registrations.get_or_insert(cut);
            }
            return Ok(report.unknown());
        };
        {
            let mut inventory = gate.inventory.lock().unwrap();
            // Only an authorized topology transaction may change the saved
            // addresses. Retain the previous observation across a retry.
            if let Some(previous) = &inventory.registrations {
                // A returning path must match its retained physical generation
                // before replacing the last verified catalogue. Otherwise a copy
                // could prevent the original project from ever returning.
                if !cut.same_topology(previous, &inventory)
                    || inventory.clean.iter().any(|(address, clean)| {
                        let entry = &clean.target.registration;
                        previous.detached(entry)
                            && !cut.detached(entry)
                            && !gate.is_current(address, cut, clean)
                    })
                {
                    return Ok(report.unknown());
                }
            }
            if gate.published_clean(&inventory, cut)
                && gate.observe_registrations().as_ref().ok() == Some(cut)
            {
                for project in report.projects.iter_mut().take(candidates.len()) {
                    project.state = StartupRecoveryState::Clean;
                }
                report.state = if cut.partial() {
                    StartupRecoveryState::Blocked
                } else {
                    StartupRecoveryState::Clean
                };
                return Ok(report);
            }
            inventory.publication = Publication::Closed;
            inventory.registrations = Some(cut.clone());
        }
        for (entry, project) in candidates.iter().zip(&mut report.projects) {
            project.state = StartupRecoveryState::Blocked;
            if gate
                .retain_registered_claim_locked(&project.address, entry.clone())
                .await
                .is_err()
            {
                continue;
            }
            let Some(lease) = gate.recovery_claim(entry) else {
                continue;
            };
            let Ok(target) = gate.target(&project.address, cut, &lease) else {
                continue;
            };
            if gate
                .publish_project(
                    &project.address,
                    cut,
                    &lease,
                    &target,
                    lease.observe_generation(),
                )
                .is_ok()
            {
                project.state = StartupRecoveryState::Clean;
            }
        }
        if gate.verify_complete_sources(cut).is_err() {
            return Ok(report.unknown());
        }
        let mut inventory = gate.inventory.lock().unwrap();
        inventory.publication = Publication::CompleteDriver;
        report.state = if report
            .projects
            .iter()
            .all(|project| project.state == StartupRecoveryState::Clean)
        {
            StartupRecoveryState::Clean
        } else {
            StartupRecoveryState::Blocked
        };
        Ok(report)
    }
}
