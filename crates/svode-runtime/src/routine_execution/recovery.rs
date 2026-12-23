//! Reconciliation under the ordinary project claim, for the coordinated
//! reader/writer switch. A disconnected renderer is not an ended executor.
use crate::{
    identity::RuntimeHost,
    local::{LocalOwner, ProjectLease},
};
use chrono::{DateTime, Utc};
use svode_core::routines::{
    RoutineStoreError,
    lifecycle::{ExecutionEvidence, RunState},
    model::{ResolvedRoutineOwner, RoutineRunRecord},
    store_state::RoutineStoreState,
};

/// The caller supplies evidence for the original attempt from the current
/// executor. An absent session alone must be reported as Unverified.
pub(crate) async fn reconcile_run(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    stores: &RoutineStoreState,
    source: &ResolvedRoutineOwner,
    id: &str,
    observed_at: DateTime<Utc>,
    current: impl FnOnce(&RoutineRunRecord) -> ExecutionEvidence,
) -> Result<(RoutineRunRecord, RunState), RoutineStoreError> {
    let store = stores
        .hold_verified_discovery_store(&source.index_key, &source.space_path)
        .await?;
    reconcile_held_run(host, owner, lease, &store, source, id, observed_at, current).await
}

pub(crate) async fn reconcile_held_run(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    store: &svode_core::routines::store_state::VerifiedDiscoveryStore<'_>,
    source: &ResolvedRoutineOwner,
    id: &str,
    observed_at: DateTime<Utc>,
    current: impl FnOnce(&RoutineRunRecord) -> ExecutionEvidence,
) -> Result<(RoutineRunRecord, RunState), RoutineStoreError> {
    let unavailable =
        || RoutineStoreError::General(format!("Cannot verify Routine execution {id}"));
    let record = store.read_run(id).await?.ok_or_else(unavailable)?;
    let Some(admission) = &record.admission else {
        let state = record.run_state(ExecutionEvidence::Unverified);
        return Ok((record, state));
    };
    let verify = || {
        let address = host.local_project_address(admission.project_id.clone());
        let space_id = &admission.owner.space_id;
        let space = host
            .resolve_space(&address, (space_id != "root").then_some(space_id.as_str()))
            .map_err(|_| unavailable())?;
        if admission.runtime.machine_id != address.machine_id
            || admission.owner != source.descriptor
            || space.project_path != source.project_path
            || space.space_path != source.space_path
        {
            return Err(unavailable());
        }
        owner
            .physical_project_keys(host, lease, &space.project_path, &space.space_path)
            .map_err(|_| unavailable())?;
        Ok(())
    };
    verify()?;
    let evidence = if record.terminal_status.is_some() {
        ExecutionEvidence::Unverified
    } else if admission.runtime.instance_id == host.identity().instance_id {
        current(&record)
    } else {
        // The replacement owns the project and the original instance has
        // relinquished its lock. An I/O error cannot establish this.
        if owner
            .instance_alive(admission.runtime.instance_id)
            .map_err(|_| unavailable())?
        {
            return Err(unavailable());
        }
        ExecutionEvidence::OwnerLost
    };
    match record.run_state(evidence) {
        RunState::Interrupt(interruption) => {
            let settled = store
                .reconcile_attempt(&record, interruption, observed_at, verify)
                .await?;
            let state = settled.run_state(ExecutionEvidence::Unverified);
            Ok((settled, state))
        }
        RunState::Unverified => Err(unavailable()),
        state => Ok((record, state)),
    }
}
