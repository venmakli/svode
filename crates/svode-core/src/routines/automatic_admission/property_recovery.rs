//! Startup recovery of the exact previously admitted property action. No
//! action receipt, current Routine definition, Page read or replay exists
//! here. The same automatic journal and run/queue settlement own the write.

use super::*;
use crate::routines::{
    boot_witness::LocalBootObservation, model::RoutineActionType, operational::DiscoveryRunIdentity,
};
use std::path::Path;

struct PriorProperty {
    action: AdmittedPropertyAction,
    journal: JournalRow,
}

impl PriorProperty {
    fn same_as(&self, other: &Self) -> bool {
        self.journal == other.journal && self.action.same_as(&other.action)
    }
}

/// Both pre-row and admitted property recovery require the actual original
/// Space and durable event timestamp, independent of current Page contents.
pub(super) fn event_source_matches(
    event: &super::super::observation::CollectionEventPayload,
    observed_at: &str,
    space: &Path,
) -> bool {
    let repository = Path::new(&event.repository_path);
    repository.is_absolute()
        && repository
            .canonicalize()
            .is_ok_and(|actual| actual == space)
        && observed_at == event.observed_at
        && date(observed_at).is_ok()
}

/// Strict admitted snapshot, not an action token. Both local claim and
/// already-won remote claim must still agree with the exact event journal.
async fn snapshot(
    connection: &mut SqliteConnection,
    expected: &DiscoveryRunIdentity<'_>,
    space: &Path,
    observation: LocalBootObservation,
) -> Result<Option<PriorProperty>, RoutineStoreError> {
    let Some((record, _)) =
        operational::read_discovery_inventory_row(connection, expected.run_id).await?
    else {
        return Ok(None);
    };
    if !operational::matches_discovery_identity(&record, expected)
        || expected.action != RoutineActionType::UpdateProperties
        || expected.execution_scope_id.is_some()
        || !expected
            .property_owner_boot_witness
            .is_some_and(|witness| witness.matches_prior_boot(expected.physical, observation))
        || record.terminal_exit_code.is_some()
        || record.scope_cessation_at.is_some()
        || record.launch_refusal.is_some()
    {
        return Ok(None);
    }
    let Some(journal) = journal_by_run(connection, expected.run_id).await? else {
        return Ok(None);
    };
    if !known_previous_automatic_run(connection, &journal, &record, true).await? {
        return Ok(None);
    }
    let event_state = match record.terminal_status {
        None => "active",
        Some(RoutineRunTerminalStatus::Done) => "completed",
        Some(_) => "failed",
    };
    let Some(action) = property_snapshot_on(
        connection,
        &journal,
        &record,
        expected.runtime,
        &journal.phase,
        event_state,
    )
    .await?
    else {
        return Ok(None);
    };
    // The event and original Space must agree, without inspecting its live
    // Page, guessed mutation result or a replacement Routine definition.
    if journal.run_key.is_empty()
        || action.queue_key.is_empty()
        || action.event_key.is_empty()
        || record.created_at != operational::timestamp(date(&record.created_at)?)
        || record.updated_at != operational::timestamp(date(&record.updated_at)?)
        || record.updated_at < record.created_at
        || record.terminal_status.is_none() && record.session_status.as_deref() != Some("running")
    {
        return Ok(None);
    }
    // The queue writer changes only state. Its immutable observed time
    // must still match the stored event payload at every readback.
    let observed: String =
        sqlx::query_scalar("SELECT observed_at FROM routine_event_queue WHERE queue_key = ?")
            .bind(&action.queue_key)
            .fetch_one(&mut *connection)
            .await?;
    if !event_source_matches(&action.event, &observed, space) {
        return Ok(None);
    }
    if let Some(attempt) = &journal.attempt {
        if attempt.claimed_at() != date(&record.created_at)?.timestamp()
            || event_run_key(
                attempt.repository_id(),
                &record.routine_id,
                &action.event_key,
            ) != journal.run_key
        {
            return Ok(None);
        }
    }
    Ok(Some(PriorProperty { action, journal }))
}

/// Interrupted is *not* an ordinary definitive property settlement. It
/// qualifies only in this startup transaction after the exact bound old
/// witness, changed boot, owner and source, and permitted failed event
/// snapshot have been independently checked.
async fn definitive_prior_settlement(
    connection: &mut SqliteConnection,
    prior: &PriorProperty,
) -> Result<bool, RoutineStoreError> {
    let record = &prior.action.record;
    if record.terminal_status == Some(RoutineRunTerminalStatus::Interrupted) {
        return Ok(record.reason_code == Some(RoutineRunReasonCode::OwnerLost)
            && record.terminal_reason.is_none()
            && prior.journal.phase == "action_permitted"
            && record.terminal_observed_at.as_deref() == Some(&record.updated_at));
    }
    definitive_property_settlement(connection, record).await
}

pub(in crate::routines) async fn recover_marked_property_after_boot(
    pool: &SqlitePool,
    expected: &DiscoveryRunIdentity<'_>,
    space: &Path,
    observation: LocalBootObservation,
    observed_at: DateTime<Utc>,
    recheck: impl Fn() -> Result<(), RoutineStoreError>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck()?;
    let Some(prior) = snapshot(&mut transaction, expected, space, observation).await? else {
        return Ok(
            if operational::run_by_id(&mut transaction, expected.run_id)
                .await?
                .is_none()
            {
                NotFound
            } else {
                InvalidTransition
            },
        );
    };
    recheck()?;
    let result = if prior.action.record.terminal_status.is_some() {
        if !definitive_prior_settlement(&mut transaction, &prior).await? {
            return Ok(InvalidTransition);
        }
        Settled
    } else if prior.journal.phase == "admitted" {
        // The existing definitive failure-before-action/queue writer.
        settle_before_action(&mut transaction, &prior.action.record, observed_at).await?;
        Applied
    } else {
        // The existing terminal/queue writer. A prior committed permission
        // means mutation/rollback may have taken place; no result is guessed.
        let result = operational::apply_run_change(
            &mut transaction,
            &prior.action.record,
            observed_at,
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Interrupted,
                reason: Some(RoutineRunReasonCode::OwnerLost),
                detail: None,
                refusal: None,
            },
            false,
        )
        .await?;
        if result != Applied {
            return Ok(result);
        }
        Applied
    };
    let confirmed = snapshot(&mut transaction, expected, space, observation)
        .await?
        .ok_or_else(|| invalid("prior property settlement not confirmed"))?;
    if !definitive_prior_settlement(&mut transaction, &confirmed).await? {
        return Err(invalid("prior property terminal event not confirmed"));
    }
    if result == Settled {
        if !confirmed.same_as(&prior) {
            return Err(invalid("prior property terminal history changed"));
        }
    } else {
        // Compare every immutable field and the exact event/journal to the
        // original admitted snapshot. Ignored/rewritten SQL does not clear.
        let before = &prior.action.record;
        let expected_outcome = if prior.journal.phase == "admitted" {
            (
                RoutineRunTerminalStatus::Failed,
                RoutineRunReasonCode::DispatchFailed,
            )
        } else {
            (
                RoutineRunTerminalStatus::Interrupted,
                RoutineRunReasonCode::OwnerLost,
            )
        };
        let mut immutable = confirmed.action.record.clone();
        let (status, reason) = expected_outcome;
        let detail = (prior.journal.phase == "admitted").then_some(BEFORE_ACTION_FAILURE_DETAIL);
        if immutable.terminal_reason.as_deref() != detail
            || immutable.terminal_status != Some(status)
            || immutable.reason_code.as_ref() != Some(&reason)
            || immutable.terminal_observed_at.as_deref()
                != Some(operational::timestamp(observed_at).as_str())
            || confirmed.journal != prior.journal
            || confirmed.action.queue_key != prior.action.queue_key
            || confirmed.action.event_key != prior.action.event_key
            || confirmed.action.payload_json != prior.action.payload_json
        {
            return Err(invalid("prior property settlement evidence changed"));
        }
        immutable.terminal_status = before.terminal_status;
        immutable.terminal_reason = before.terminal_reason.clone();
        immutable.reason_code = before.reason_code.clone();
        immutable.terminal_observed_at = before.terminal_observed_at.clone();
        immutable.updated_at = before.updated_at.clone();
        immutable.session_status = before.session_status.clone();
        if immutable != *before {
            return Err(invalid("prior property immutable admission changed"));
        }
    }
    recheck()?;
    transaction.commit().await?;
    // A lost receipt after commit never authorizes clearance. Retry has to
    // establish the same positive startup proof from the original store.
    recheck()?;
    let mut readback = pool.begin().await?;
    let current = snapshot(&mut readback, expected, space, observation)
        .await?
        .ok_or_else(|| invalid("prior property settlement readback missing"))?;
    if !current.same_as(&confirmed) || !definitive_prior_settlement(&mut readback, &current).await?
    {
        return Err(invalid("prior property settlement readback changed"));
    }
    readback.commit().await?;
    recheck()?;
    Ok(result)
}
