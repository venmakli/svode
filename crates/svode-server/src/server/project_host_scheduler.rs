//! Scheduler driver for the isolated startup-protected placement. The
//! ordinary embedded transition does not select this executor.

use futures_util::stream::{FuturesUnordered, StreamExt};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use svode_core::routines::model::{RoutineAction, RoutineOwnerDescriptor};
#[cfg(unix)]
use svode_runtime::lifecycle::RuntimeMode;
use svode_runtime::{
    identity::ProjectAddress,
    project_open::KnownProject,
    project_runtime::{
        CurrentAutomaticRoutineRequest, PreparedCurrentAutomaticAcpDispatch,
        PreparedCurrentAutomaticPropertyDispatch,
    },
};

use super::{CurrentRoutineTaskStart, ProjectPlacement, Signal};
use crate::server::access::ProjectAccess;
#[cfg(unix)]
use crate::server::service;

impl ProjectPlacement {
    /// One loop of the existing server placement, not a per-window task or
    /// a future-slot Work. Activation remains the protected cutover's job.
    pub(in crate::server) async fn run_prepared_scheduler(
        &self,
        access: &ProjectAccess,
        stop: impl Future<Output = ()>,
    ) {
        tokio::pin!(stop);
        if !self.projects().routines().is_protected() {
            return;
        }
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Each registered project progresses independently, as in the old
        // scheduler. At most one check per project can be in flight; these
        // are short-lived futures, not another project/work registry.
        let mut pending = HashSet::new();
        let mut ticks = FuturesUnordered::new();
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => {
                    while ticks.next().await.is_some() {}
                    return;
                }
                _ = self.0.lifecycle.until_shutdown() => {
                    // Admission is now closed. Do not abandon an existing
                    // original handoff/settlement by dropping its future.
                    while ticks.next().await.is_some() {}
                    return;
                }
                completed = ticks.next(), if !ticks.is_empty() => {
                    if let Some(id) = completed {
                        pending.remove(&id);
                    }
                }
                _ = interval.tick() => {
                    for candidate in self.automatic_candidates() {
                        if pending.insert(candidate.address.project_id.clone()) {
                            ticks.push(async move {
                                self.tick_current_automation_project(access, &candidate).await;
                                candidate.address.project_id
                            });
                        }
                    }
                }
            }
        }
    }

    fn automatic_candidates(&self) -> Vec<KnownProject> {
        let lifecycle = &self.0.lifecycle;
        let candidates = match lifecycle.local_automation_context(self.identity()) {
            Ok(context) => context
                .candidates
                .into_iter()
                .map(|candidate| (candidate.address.project_id.clone(), candidate))
                .collect::<HashMap<_, _>>(),
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "routine scheduler cannot read the local project registry"
                );
                HashMap::new()
            }
        };
        #[cfg(unix)]
        let candidates = {
            let mut candidates = candidates;
            if lifecycle.status().guarantees.mode == RuntimeMode::Permanent
                && let Ok(config) = service::Config::read(self.identity().config_dir())
                && config.enabled()
                && let Ok(registry) = self.identity().projects()
            {
                for entry in registry.spaces {
                    if config.projects.contains(&entry.id) {
                        candidates
                            .entry(entry.id.clone())
                            .or_insert_with(|| KnownProject {
                                address: self.identity().local_project_address(entry.id),
                                path: entry.path,
                            });
                    }
                }
            }
            candidates
        };
        let mut candidates = candidates.into_values().collect::<Vec<_>>();
        candidates.sort_by(|a, b| a.address.project_id.cmp(&b.address.project_id));
        candidates
    }

    #[cfg(test)]
    pub(in crate::server) async fn tick_current_automation(&self, access: &ProjectAccess) {
        let mut ticks = FuturesUnordered::new();
        for candidate in self.automatic_candidates() {
            ticks.push(async move {
                self.tick_current_automation_project(access, &candidate)
                    .await
            });
        }
        while ticks.next().await.is_some() {}
    }

    async fn tick_current_automation_project(
        &self,
        access: &ProjectAccess,
        candidate: &KnownProject,
    ) {
        // Recheck the current registration and candidate eligibility
        // before preparing an unopened project. Actual dispatch makes
        // its own locked eligibility check at accepting Work.
        if !self
            .automatic_candidates()
            .iter()
            .any(|current| current == candidate)
        {
            return;
        }
        let path = std::path::Path::new(&candidate.path);
        // Only this candidate is about to be opened. Filtering every
        // candidate on each eligibility read would rescan every source
        // tree for every pair of projects in the tick.
        if !self.serves(path) {
            if !self.projects().startup_allows_path(path) {
                return;
            }
            if let Err(error) = access.open_automation_project(candidate).await {
                tracing::debug!(project = %candidate.address.project_id, %error, "routine scheduler paused");
                return;
            }
        }
        let address = &candidate.address;
        let approved = || self.service_automation_approved(address);
        let owners = match self
            .projects()
            .current_scheduler_owners(&self.0.lifecycle, address, &approved)
            .await
        {
            Ok(owners) => owners,
            Err(error) => {
                tracing::debug!(project = %address.project_id, %error, "routine scheduler source unavailable");
                return;
            }
        };
        for owner in owners {
            let plan = match self
                .projects()
                .check_current_scheduler_owner(
                    &self.0.lifecycle,
                    self.git_runtime(),
                    self.actor_access(),
                    self.setup(),
                    address,
                    &owner,
                    &approved,
                )
                .await
            {
                Ok(plan) => plan,
                Err(error) => {
                    tracing::warn!(owner = %owner.owner_path, %error, "routine scheduler owner check failed");
                    continue;
                }
            };
            if let Some(payload) = plan.invalidation {
                self.signals().publish(&Signal::routine(payload));
            }
            if let Some((event, action)) = plan.event {
                let request = CurrentAutomaticRoutineRequest::Event {
                    queue_key: &event.queue_key,
                };
                match action {
                    RoutineAction::RunAgent { .. } => {
                        Box::pin(self.dispatch_scheduler_acp(address, &owner, request)).await;
                    }
                    RoutineAction::UpdateProperties { .. } => {
                        match Box::pin(
                            self.prepare_current_automatic_property_dispatch(
                                address, &owner, request,
                            ),
                        )
                        .await
                        {
                            Ok(PreparedCurrentAutomaticPropertyDispatch::Admitted(handoff)) => {
                                if let Err(error) =
                                    Box::pin(self.execute_current_property_dispatch(handoff)).await
                                {
                                    tracing::warn!(%error, "routine property task settlement unconfirmed");
                                }
                            }
                            Ok(_) => {}
                            Err(error) => {
                                tracing::debug!(%error, "routine property dispatch not accepted")
                            }
                        }
                    }
                }
            }
            for routine_id in plan.schedules {
                Box::pin(self.dispatch_scheduler_acp(
                    address,
                    &owner,
                    CurrentAutomaticRoutineRequest::Scheduled {
                        routine_id: &routine_id,
                    },
                ))
                .await;
            }
        }
    }

    async fn dispatch_scheduler_acp(
        &self,
        address: &ProjectAddress,
        owner: &RoutineOwnerDescriptor,
        request: CurrentAutomaticRoutineRequest<'_>,
    ) {
        match self
            .prepare_current_automatic_acp_dispatch(address, owner, request)
            .await
        {
            Ok(PreparedCurrentAutomaticAcpDispatch::ScopePrepared(handoff)) => {
                match self.start_current_routine_task(handoff).await {
                    // The existing task owns the original Work and receipt.
                    // Dropping its handle detaches observation, not execution.
                    Ok(CurrentRoutineTaskStart::Accepted { .. }) => {}
                    Ok(CurrentRoutineTaskStart::Refused(refusal)) => {
                        if let Err(error) = refusal.settle_no_send_refusal().await {
                            tracing::debug!(%error, "routine pre-prompt refusal settlement unconfirmed");
                        }
                    }
                    Err(error) => tracing::warn!(%error, "routine original handoff not accepted"),
                }
            }
            Ok(_) => {}
            Err(error) => tracing::debug!(%error, "routine dispatch not accepted"),
        }
    }
}
