//! Complete isolated startup scan. It consumes the same StartupGate and
//! physical claims as the single-source operations; the report is diagnostic,
//! never an independent admission or shutdown credential.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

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
    /// Exact attempted markers whose recovery returned an error. A
    /// confirmed retained marker remains blocked, not a cleared outcome.
    pub failed_markers: Vec<uuid::Uuid>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StartupRecoveryMarker {
    pub intent_id: uuid::Uuid,
    pub project_id: String,
    pub space_id: String,
    pub action: RoutineActionType,
    /// Current projects protected by the marker's logical or physical
    /// identity. An empty list is a known orphan, still a shutdown fence.
    pub affected_projects: Vec<ProjectAddress>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StartupRecoveryReport {
    pub state: StartupRecoveryState,
    pub projects: Vec<StartupRecoveryProject>,
    /// None is unknown complete registration/anchor/clean-source readback,
    /// not verified empty. Some may coexist with scoped unavailable stores.
    pub prior: Option<Vec<StartupRecoveryMarker>>,
}

impl StartupRecoveryReport {
    fn unknown(mut self) -> Self {
        self.state = StartupRecoveryState::Unknown;
        self.prior = None;
        for project in &mut self.projects {
            project.state = StartupRecoveryState::Unknown;
        }
        self
    }
}

impl StartupGate {
    /// Recheck every already clean source/lease/store generation against
    /// the original complete registration snapshot. This is also usable
    /// within the native namespace transaction; it takes no second one.
    pub(super) fn verify_complete_sources(
        &self,
        registrations: &RegistrationCut,
    ) -> Result<(), RoutineDiscoveryError> {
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
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    fn prior_markers_for_cut(
        &self,
        registrations: &RegistrationCut,
        inventory: &Inventory,
        markers: Vec<RoutineDiscoveryMarker>,
    ) -> Result<Vec<RoutineDiscoveryMarker>, RoutineDiscoveryError> {
        let prior: Vec<_> = markers
            .into_iter()
            .filter(|marker| self.is_prior(marker, registrations, inventory))
            .collect();
        // A previously clean project cannot be reopened as a recovery
        // source by this driver, including on a later retry.
        if inventory
            .clean
            .values()
            .any(|clean| prior.iter().any(|marker| clean.target.affected_by(marker)))
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(prior)
    }

    fn begin_complete_cut(
        &self,
        registrations: &RegistrationCut,
    ) -> Result<Arc<RoutineDiscoveryCut>, RoutineDiscoveryError> {
        self.verify_complete_sources(registrations)?;
        let (anchor, markers) = self.owner.read_prior_recovery_inventory(&self.host)?;
        self.verify_complete_sources(registrations)?;
        let mut inventory = self.inventory.lock().unwrap();
        let prior = self.prior_markers_for_cut(registrations, &inventory, markers)?;
        if let Some(previous) = &inventory.anchor {
            previous.same_incarnation(&anchor)?;
            if prior != inventory.prior {
                return Err(RoutineDiscoveryError::Unverified);
            }
            if inventory.registrations.as_ref() == Some(registrations) {
                return Ok(previous.clone());
            }
        }
        // Retain the actual initial incarnation and exact prior set, even
        // if later readback fails. No registration/admission publication.
        let anchor = Arc::new(anchor);
        inventory.anchor = Some(anchor.clone());
        inventory.prior = prior;
        Ok(anchor)
    }

    fn current_prior_snapshot(
        &self,
        registrations: &RegistrationCut,
        anchor: &RoutineDiscoveryCut,
    ) -> Result<(RoutineDiscoveryCut, Vec<RoutineDiscoveryMarker>), RoutineDiscoveryError> {
        self.verify_complete_sources(registrations)?;
        let (current, markers) = self.owner.read_prior_recovery_inventory(&self.host)?;
        anchor.same_incarnation(&current)?;
        self.verify_complete_sources(registrations)?;
        let prior =
            self.prior_markers_for_cut(registrations, &self.inventory.lock().unwrap(), markers)?;
        Ok((current, prior))
    }

    fn fresh_prior_snapshot(
        &self,
        registrations: &RegistrationCut,
        anchor: &RoutineDiscoveryCut,
    ) -> Result<(RoutineDiscoveryCut, Vec<RoutineDiscoveryMarker>), RoutineDiscoveryError> {
        let (current, prior) = self.current_prior_snapshot(registrations, anchor)?;
        if self.inventory.lock().unwrap().prior != prior {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok((current, prior))
    }

    fn fresh_prior_markers(
        &self,
        registrations: &RegistrationCut,
        anchor: &RoutineDiscoveryCut,
    ) -> Result<Vec<RoutineDiscoveryMarker>, RoutineDiscoveryError> {
        self.fresh_prior_snapshot(registrations, anchor)
            .map(|(_, markers)| markers)
    }

    fn confirm_marker_readback(
        &self,
        registrations: &RegistrationCut,
        anchor: &RoutineDiscoveryCut,
        marker: &RoutineDiscoveryMarker,
        positive: bool,
    ) -> Result<(), RoutineDiscoveryError> {
        let (_, after) = self.current_prior_snapshot(registrations, anchor)?;
        let mut inventory = self.inventory.lock().unwrap();
        // Only this invocation's positively verified exact removal may
        // change the prior set. A matching current anchor alone is not
        // clearance of another marker or an uncertain post-effect result.
        let removed = positive
            && !after
                .iter()
                .any(|item| item.intent_id() == marker.intent_id());
        if !inventory
            .prior
            .iter()
            .filter(|item| !(removed && item.intent_id() == marker.intent_id()))
            .eq(after.iter())
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        inventory.prior = after;
        Ok(())
    }

    async fn recover_complete_project(
        &self,
        runtime: &ProjectRuntime,
        registrations: &RegistrationCut,
        registration: &Registration,
        anchor: &RoutineDiscoveryCut,
        project: &mut StartupRecoveryProject,
        observe_boot: Option<
            &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
        >,
        remote: Option<(&RepositoryAccessState, &GitCli)>,
    ) -> Result<(), RoutineDiscoveryError> {
        let markers = self.fresh_prior_markers(registrations, anchor)?;
        let address = &project.address;
        if !registrations.separated(self, registration, &self.inventory.lock().unwrap())
            || (registrations.partial()
                && markers
                    .iter()
                    .any(|marker| registrations.affects(marker, registration)))
        {
            // Partial discovery must not clear a marker or reopen a
            // source which could belong to the unavailable registration.
            project.state = StartupRecoveryState::Blocked;
            return Ok(());
        }
        if self.inventory.lock().unwrap().clean.contains_key(address) {
            project.state = StartupRecoveryState::Clean;
            return Ok(());
        }
        let Some(lease) = self.recovery_claim(registration) else {
            // Actual retention failed; the driver may still prove another
            // registered source independently, never this source's Work.
            return Ok(());
        };
        let claim = lease.observe_generation();
        let Ok(target) = self.target(address, registrations, &lease) else {
            return Ok(());
        };
        let current_source = || {
            !self.inventory.lock().unwrap().clean.contains_key(address)
                && self
                    .target(address, registrations, &lease)
                    .is_ok_and(|current| current == target)
                && self
                    .recovery_claim(registration)
                    .is_some_and(|current| current.matches_generation(&claim))
        };
        // A global proof failure observed inside a writer must survive
        // even if a later read happens to succeed. This is only this
        // invocation's failure latch, not another admission state.
        let global_unknown = AtomicBool::new(false);
        let mark_unknown = || global_unknown.store(true, Ordering::SeqCst);
        let current_startup = || {
            if global_unknown.load(Ordering::SeqCst)
                || self.verify_complete_sources(registrations).is_err()
            {
                mark_unknown();
                return false;
            }
            current_source()
        };

        for marker in markers {
            // A short-lived owner has no recovery authority. Never enter
            // settlement, even for an exactly matched prior action.
            let Some(observe_boot) = observe_boot else {
                return Err(RoutineDiscoveryError::Unverified);
            };
            if marker.project_id() != registration.id
                || marker.runtime().instance_id == self.host.identity().instance_id
                || marker.runtime().machine_id != self.host.identity().machine.id
            {
                continue;
            }
            // No recovery attempt on a removed/retargeted Space, logical
            // alias or replacement database. Such markers remain prior
            // protection, even when today's registered root has a store.
            let Some(source) = target.stores.iter().find(|source| {
                let space_id = match &source.key {
                    IndexKey::Root(_) => "root",
                    IndexKey::Space { space_id, .. } => space_id,
                };
                space_id == marker.owner().space_id && source.binding == *marker.physical_binding()
            }) else {
                continue;
            };
            let database = marker.database_incarnation();
            if !database.matches_existing_recovery_store(&source.dir) {
                continue;
            }
            // Each exact action is independently selected from the current
            // anchored inventory, after any earlier marker clearance.
            let (exact_cut, observed) = self.fresh_prior_snapshot(registrations, anchor)?;
            if !observed.iter().any(|current| current == &marker) {
                return Err(RoutineDiscoveryError::Unverified);
            }
            if !current_source() || !database.matches_existing_recovery_store(&source.dir) {
                return Ok(());
            }
            let result = self
                .recover_prior_marker(
                    runtime,
                    &lease,
                    &marker,
                    &exact_cut,
                    observe_boot,
                    remote,
                    current_startup,
                    Some(&mark_unknown),
                )
                .await;
            if result.is_err() {
                project.failed_markers.push(marker.intent_id());
            }
            if global_unknown.load(Ordering::SeqCst) {
                return Err(RoutineDiscoveryError::Unverified);
            }
            self.confirm_marker_readback(
                registrations,
                anchor,
                &marker,
                matches!(
                    result,
                    Ok(RoutineRunChangeResult::Applied | RoutineRunChangeResult::Settled)
                ),
            )?;
            if !current_source() || !database.matches_existing_recovery_store(&source.dir) {
                return Ok(());
            }
        }

        self.fresh_prior_markers(registrations, anchor)?;
        if !current_source() {
            return Ok(());
        }
        // Both ACP and property families have been examined. Use the same
        // exact non-index store readback; it records a source clean cut but
        // withholds the complete registration credential until final readback.
        let observed = self
            .observe_exact_source(
                address,
                runtime.routines(),
                registrations,
                &lease,
                &target,
                claim,
                Some((anchor, &mark_unknown)),
                project.failed_markers.is_empty(),
                None,
            )
            .await;
        if global_unknown.load(Ordering::SeqCst) {
            return Err(RoutineDiscoveryError::Unverified);
        }
        self.fresh_prior_markers(registrations, anchor)?;
        project.state = match observed {
            Ok(true) => StartupRecoveryState::Clean,
            Ok(false) => StartupRecoveryState::Blocked,
            Err(_) => StartupRecoveryState::Unknown,
        };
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

    fn published_clean_cut(
        &self,
        registrations: &RegistrationCut,
    ) -> Option<Arc<RoutineDiscoveryCut>> {
        let inventory = self.inventory.lock().unwrap();
        if !self.published_clean(&inventory, registrations) {
            return None;
        }
        inventory.anchor.clone()
    }

    fn finish_complete_cut(
        &self,
        registrations: &RegistrationCut,
        anchor: &Arc<RoutineDiscoveryCut>,
        report: &mut StartupRecoveryReport,
    ) -> Result<(), RoutineDiscoveryError> {
        self.verify_complete_sources(registrations)?;
        let before = self.owner.begin_routine_discovery_cut(&self.host)?;
        anchor.same_incarnation(&before)?;
        self.owner
            .finish_routine_discovery_cut(&self.host, &before, |markers| {
                self.verify_complete_sources(registrations)?;
                let mut inventory = self.inventory.lock().unwrap();
                let prior = self.prior_markers_for_cut(registrations, &inventory, markers)?;
                if prior != inventory.prior {
                    return Err(RoutineDiscoveryError::Unverified);
                }
                let diagnostics: Vec<_> = prior
                    .iter()
                    .map(|marker| StartupRecoveryMarker {
                        intent_id: marker.intent_id(),
                        project_id: marker.project_id().to_owned(),
                        space_id: marker.owner().space_id.clone(),
                        action: marker.action(),
                        affected_projects: registrations
                            .available
                            .iter()
                            .filter(|entry| registrations.affects(marker, entry))
                            .map(|entry| self.host.local_project_address(entry.id.clone()))
                            .chain(
                                registrations
                                    .unavailable
                                    .iter()
                                    .filter(|entry| entry.id == marker.project_id())
                                    .map(|entry| self.host.local_project_address(entry.id.clone())),
                            )
                            .collect(),
                    })
                    .collect();
                report.state = if report
                    .projects
                    .iter()
                    .any(|project| project.state == StartupRecoveryState::Unknown)
                {
                    StartupRecoveryState::Unknown
                } else if !diagnostics.is_empty()
                    || report
                        .projects
                        .iter()
                        .any(|project| project.state == StartupRecoveryState::Blocked)
                {
                    StartupRecoveryState::Blocked
                } else {
                    StartupRecoveryState::Clean
                };
                // The only complete publication in the driver, under the same
                // verified namespace transaction. This also covers genuine
                // empty registry/anchor (not missing files).
                report.prior = Some(diagnostics);
                inventory.prior = prior;
                // Keep the proven incarnation (also held by accepted MCP
                // snapshots). The fresh, exact readback above guards this
                // publication, even when current Work advanced the anchor.
                inventory.anchor = Some(anchor.clone());
                inventory.registrations = Some(registrations.clone());
                inventory.publication = Publication::CompleteDriver;
                Ok(())
            })
    }
}

impl ProjectRuntime {
    /// Explicit prepared server entry point. It derives every registered
    /// source and boot observation, never accepting a caller-selected run,
    /// source, claim candidate or proof. No serving/Work admission or
    /// normal project open is performed.
    pub async fn recover_complete_startup(
        &self,
        access: &RepositoryAccessState,
        cli: Option<&GitCli>,
    ) -> Result<StartupRecoveryReport, RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(RoutineDiscoveryError::Unverified)?;
        let observe = || {
            observe_local_boot_session(&gate.host)
                .map_err(RoutineBootRecoveryError::from)
                .map_err(RoutineDiscoveryError::from)
        };
        self.recover_complete_startup_inner(cli.map(|cli| (access, cli)), Some(&observe))
            .await
    }

    /// Bind the server catalogue to live project leases without running
    /// the legacy installer recovery pass or opening any database.
    pub async fn refresh_project_catalogue(
        &self,
    ) -> Result<StartupRecoveryReport, RoutineDiscoveryError> {
        self.recover_complete_startup_inner(None, None).await
    }

    pub(crate) async fn prove_clean_startup(&self) -> Result<(), RoutineDiscoveryError> {
        let report = self.refresh_project_catalogue().await?;
        if report.state != StartupRecoveryState::Clean
            || report.prior.as_ref().is_none_or(|prior| !prior.is_empty())
        {
            return Err(RoutineDiscoveryError::Unverified);
        }
        Ok(())
    }

    async fn recover_complete_startup_inner(
        &self,
        remote: Option<(&RepositoryAccessState, &GitCli)>,
        observe_boot: Option<
            &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
        >,
    ) -> Result<StartupRecoveryReport, RoutineDiscoveryError> {
        let gate = self
            .startup
            .as_ref()
            .ok_or(RoutineDiscoveryError::Unverified)?;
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
                    failed_markers: Vec::new(),
                })
                .chain(
                    complete
                        .iter()
                        .flat_map(|cut| &cut.unavailable)
                        .map(|entry| StartupRecoveryProject {
                            address: gate.host.local_project_address(entry.id.clone()),
                            state: StartupRecoveryState::Blocked,
                            failed_markers: Vec::new(),
                        }),
                )
                .collect(),
            prior: None,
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
        if observe_boot.is_none() {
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
                if inventory.anchor.is_some()
                    || inventory
                        .registrations
                        .as_ref()
                        .is_some_and(|previous| !cut.same_topology(previous, &inventory))
                {
                    return Ok(report.unknown());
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
                    report.prior = Some(Vec::new());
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
            report.prior = Some(Vec::new());
            return Ok(report);
        }
        if let Some(cut) = complete
            && let Some(anchor) = gate.published_clean_cut(cut)
        {
            for project in report.projects.iter_mut().take(candidates.len()) {
                project.state = StartupRecoveryState::Clean;
            }
            if gate.finish_complete_cut(cut, &anchor, &mut report).is_err() {
                gate.unknown();
                return Ok(report.unknown());
            }
            return Ok(report);
        }
        // A partial project result is never a complete startup credential.
        gate.unknown();
        if let Some(cut) = &observed {
            // Even if anchor discovery fails, a later retry is not
            // authority to forget or retarget a saved registration.
            let mut inventory = gate.inventory.lock().unwrap();
            if inventory
                .registrations
                .as_ref()
                .is_some_and(|previous| !cut.same_topology(previous, &inventory))
            {
                return Ok(report.unknown());
            }
            inventory.registrations.get_or_insert_with(|| cut.clone());
        }
        let anchor = complete.and_then(|registrations| gate.begin_complete_cut(registrations).ok());

        let mut retained_claims = Vec::with_capacity(candidates.len());
        for (entry, project) in candidates.iter().zip(&mut report.projects) {
            // A known registered claim can remain held even when the complete
            // installation inventory is unknown. It grants no store access.
            let claimed = gate
                .retain_registered_claim_locked(&project.address, entry.clone())
                .await;
            retained_claims.push(claimed.is_ok());
            if matches!(
                claimed,
                Err(RoutineDiscoveryError::Ownership(
                    crate::local::LocalError::ProjectOwned(_)
                ))
            ) {
                project.state = StartupRecoveryState::Blocked;
            }
            if let (Some(registrations), Some(anchor)) = (complete, &anchor)
                && gate.fresh_prior_markers(registrations, anchor).is_err()
            {
                return Ok(report.unknown());
            }
        }
        let (Some(registrations), Some(anchor)) = (complete, anchor) else {
            return Ok(report.unknown());
        };
        for ((entry, project), retained) in registrations
            .available
            .iter()
            .zip(&mut report.projects)
            .zip(retained_claims)
        {
            if !retained {
                // A failed reobservation cannot publish a known clean
                // source; its previous clean state is globally uncertain.
                if gate
                    .inventory
                    .lock()
                    .unwrap()
                    .clean
                    .contains_key(&project.address)
                {
                    return Ok(report.unknown());
                }
                continue;
            }
            if gate
                .recover_complete_project(
                    self,
                    registrations,
                    entry,
                    &anchor,
                    project,
                    observe_boot,
                    remote,
                )
                .await
                .is_err()
            {
                return Ok(report.unknown());
            }
        }
        if gate
            .finish_complete_cut(registrations, &anchor, &mut report)
            .is_err()
        {
            return Ok(report.unknown());
        }
        Ok(report)
    }

    #[cfg(test)]
    pub(crate) async fn recover_complete_startup_with_test_observation(
        &self,
        remote: Option<(&RepositoryAccessState, &GitCli)>,
        observe_boot: &(dyn Fn() -> Result<LocalBootObservation, RoutineDiscoveryError> + Sync),
    ) -> Result<StartupRecoveryReport, RoutineDiscoveryError> {
        self.recover_complete_startup_inner(remote, Some(observe_boot))
            .await
    }
}
