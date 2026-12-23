//! Durable automatic trigger admission; no scheduler or action execution.
//!
//! The operational store, not a lease timeout or a network response, grants
//! a one-time permission to start an action. A shared claim crosses SQLite
//! and Git, so an intent is committed before the CAS can be attempted.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::git::access::{RoutineClaimAttempt, RoutineClaimPermit, RoutineClaimProof};

use super::RoutineStoreError;
use super::dispatch::{event_run_key, scheduled_run_key};
use super::model::{
    RoutineAction, RoutineActionTarget, RoutineDefinition, RoutineExecutionAgent,
    RoutineExecutionOwner, RoutineExecutionTrigger, RoutineOwnerKind, RoutineRunAdmission,
    RoutineRunInitiator, RoutineRunLaunch, RoutineRunReasonCode, RoutineRunRecord,
    RoutineRunTerminalStatus, RoutineSkipReason, RoutineSkipRecord, RoutineTrigger,
};
use super::operational::{
    self, NewAdmittedRoutineRun, QueuedRoutineEvent, RoutineRunAdmitResult, RoutineRunChange,
    RoutineRunChangeResult, RoutineScheduleState,
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) mod remote_marked;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) mod remote_recovery;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use remote_marked::{
    MarkedRemoteAction, MarkedRemoteLoss, MarkedRemoteObservation, MarkedRemoteSubmission,
    MarkedRemoteSubmitted,
};
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use remote_recovery::PriorRemoteRecovery;

/// The scheduler's already evaluated coordination transition. This is
/// compared to the actual operational row under the same transaction as
/// admission; evaluating cron, authorization and action readiness stays
/// before this boundary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum AutomaticCoordination {
    Schedule {
        expected: RoutineScheduleState,
        next: RoutineScheduleState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        discarded: Option<RoutineSkipRecord>,
    },
    Event {
        queue_key: String,
        event_key: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AutomaticAdmission {
    repository_id: String,
    run_key: String,
    coordination: AutomaticCoordination,
    routine_run_id: String,
    routine_id: String,
    definition_fingerprint: String,
    definition: RoutineDefinition,
    admission: RoutineRunAdmission,
    launch_id: Option<String>,
    accepted_at: String,
    // Additive operational evidence: older claim intents retain their
    // exact serialization and comparison semantics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_event: Option<QueuedRoutineEvent>,
}

/// The local scheduler lease policy used by both ordinary and marked
/// automatic admission. Expiry is arbitration metadata, never cessation.
pub fn local_automatic_lease_expiry(leased_at: DateTime<Utc>) -> DateTime<Utc> {
    leased_at + chrono::TimeDelta::minutes(5)
}

fn invalid(message: &str) -> RoutineStoreError {
    RoutineStoreError::General(message.into())
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, RoutineStoreError> {
    serde_json::from_str(value).map_err(|error| RoutineStoreError::General(error.to_string()))
}

fn encode<T: Serialize>(value: &T) -> Result<String, RoutineStoreError> {
    serde_json::to_string(value).map_err(|error| RoutineStoreError::General(error.to_string()))
}

fn date(value: &str) -> Result<DateTime<Utc>, RoutineStoreError> {
    value
        .parse()
        .map_err(|_| invalid("invalid automatic admission timestamp"))
}

impl AutomaticCoordination {
    /// Evaluate the original saved schedule, without initializing, repairing,
    /// skipping or advancing its state. Only a nominal due occurrence is an
    /// automatic dispatch intent; all other scheduler work remains separate.
    pub fn due_schedule(
        definition: &RoutineDefinition,
        fingerprint: &str,
        expected: &RoutineScheduleState,
        now: DateTime<Utc>,
    ) -> Result<Option<(Self, RoutineExecutionTrigger)>, RoutineStoreError> {
        let RoutineTrigger::Schedule {
            cron,
            time_basis,
            missed_runs,
        } = &definition.trigger
        else {
            return Ok(None);
        };
        if definition.enabled != Some(true) || expected.definition_fingerprint != fingerprint {
            return Ok(None);
        }
        let checkpoint = date(&expected.checkpoint_at)?;
        if date(&expected.next_run_at)? <= checkpoint || checkpoint >= now {
            return Ok(None);
        }
        let evaluation = super::schedule::evaluate(cron, time_basis, checkpoint, now, *missed_runs)
            .map_err(RoutineStoreError::General)?;
        let Some(due) = evaluation.due else {
            return Ok(None);
        };
        let next = RoutineScheduleState {
            definition_fingerprint: fingerprint.into(),
            checkpoint_at: operational::timestamp(now),
            next_run_at: operational::timestamp(evaluation.next_at),
        };
        Ok(Some((
            Self::Schedule {
                expected: expected.clone(),
                next,
                discarded: evaluation.latest_policy_skip,
            },
            RoutineExecutionTrigger::from(&due),
        )))
    }
}

impl AutomaticAdmission {
    pub fn new(
        repository_id: &str,
        coordination: AutomaticCoordination,
        run: NewAdmittedRoutineRun<'_>,
    ) -> Result<Self, RoutineStoreError> {
        operational::validate_admission(&run)?;
        if run.operation_key.is_some()
            || run.definition.enabled != Some(true)
            || repository_id.is_empty()
        {
            return Err(invalid("invalid automatic admission"));
        }
        let run_key = Self::coordination_key(repository_id, &coordination, &run)?;
        Ok(Self {
            repository_id: repository_id.into(),
            run_key,
            coordination,
            routine_run_id: run.routine_run_id.into(),
            routine_id: run.routine_id.into(),
            definition_fingerprint: run.definition_fingerprint.into(),
            definition: run.definition.clone(),
            admission: run.admission.clone(),
            launch_id: run.launch_id.map(str::to_owned),
            accepted_at: operational::timestamp(run.accepted_at),
            selected_event: None,
        })
    }

    /// Retain the selected pending head and its immutable original
    /// payload for the same coordination transaction (including remote
    /// prepare/recovery/resolve). This is evidence to compare, not an
    /// action permit or a way to activate a supplied event.
    pub fn with_selected_event(
        mut self,
        selected: Option<&QueuedRoutineEvent>,
    ) -> Result<Self, RoutineStoreError> {
        if let Some(event) = selected {
            let AutomaticCoordination::Event {
                queue_key,
                event_key,
            } = &self.coordination
            else {
                return Err(invalid("selected event has no event coordination"));
            };
            if &event.queue_key != queue_key
                || &event.event_key != event_key
                || event.owner_path != self.owner_path()
                || event.routine_id != self.routine_id
                || event.definition_fingerprint != self.definition_fingerprint
            {
                return Err(invalid("selected event does not match automatic admission"));
            }
        }
        self.selected_event = selected.cloned();
        Ok(self)
    }

    pub fn selected_event(&self) -> Option<&QueuedRoutineEvent> {
        self.selected_event.as_ref()
    }

    /// The current dispatcher selected an unbound automatic intent.
    /// Its actual action owner binds only the native boot/scope/property
    /// ownership evidence. No new run, actor, occurrence, definition,
    /// repository, event head or payload may be substituted.
    pub fn bind_prepared_run(
        &self,
        repository_id: &str,
        coordination: AutomaticCoordination,
        run: NewAdmittedRoutineRun<'_>,
    ) -> Result<Self, RoutineStoreError> {
        let mut unbound = run.admission.clone();
        unbound.boot_witness = None;
        unbound.execution_scope_id = None;
        unbound.property_owner_boot_witness = None;
        if Self::new(
            repository_id,
            coordination.clone(),
            NewAdmittedRoutineRun {
                admission: &unbound,
                ..run.clone()
            },
        )?
        .with_selected_event(self.selected_event())?
            != *self
        {
            return Err(invalid(
                "bound automatic run differs from current selection",
            ));
        }
        Self::new(repository_id, coordination, run)?.with_selected_event(self.selected_event())
    }

    fn coordination_key(
        repository_id: &str,
        coordination: &AutomaticCoordination,
        run: &NewAdmittedRoutineRun<'_>,
    ) -> Result<String, RoutineStoreError> {
        match (
            coordination,
            &run.admission.trigger,
            &run.definition.trigger,
        ) {
            (
                AutomaticCoordination::Schedule {
                    expected,
                    next,
                    discarded,
                },
                RoutineExecutionTrigger::Schedule {
                    nominal_civil_time,
                    due_at,
                },
                RoutineTrigger::Schedule {
                    time_basis,
                    missed_runs,
                    ..
                },
            ) if expected.definition_fingerprint == run.definition_fingerprint
                && next.definition_fingerprint == run.definition_fingerprint
                && date(&expected.checkpoint_at)? < date(due_at)?
                && date(due_at)? <= date(&next.checkpoint_at)?
                && date(&next.checkpoint_at)? < date(&next.next_run_at)? =>
            {
                if let Some(skip) = discarded {
                    let skipped_at = operational::skip_time(skip)?;
                    let reason_matches = match missed_runs {
                        super::model::MissedRuns::Skip => {
                            skip.reason == RoutineSkipReason::MissedSchedulePolicy
                        }
                        super::model::MissedRuns::RunOnce => {
                            skip.reason == RoutineSkipReason::CoalescedSchedule
                        }
                    };
                    if !reason_matches
                        || skipped_at <= date(&expected.checkpoint_at)?
                        || skipped_at >= date(due_at)?
                    {
                        return Err(invalid("invalid discarded schedule occurrence"));
                    }
                }
                Ok(scheduled_run_key(
                    repository_id,
                    run.routine_id,
                    &time_basis.identity(),
                    nominal_civil_time,
                ))
            }
            (
                AutomaticCoordination::Event {
                    queue_key,
                    event_key,
                },
                RoutineExecutionTrigger::Event { .. },
                RoutineTrigger::Event { .. },
            ) if !queue_key.is_empty() && !event_key.is_empty() => {
                Ok(event_run_key(repository_id, run.routine_id, event_key))
            }
            _ => Err(invalid("invalid automatic coordination transition")),
        }
    }

    pub fn run(&self) -> Result<NewAdmittedRoutineRun<'_>, RoutineStoreError> {
        Ok(NewAdmittedRoutineRun {
            routine_run_id: &self.routine_run_id,
            routine_id: &self.routine_id,
            definition_fingerprint: &self.definition_fingerprint,
            definition: &self.definition,
            admission: &self.admission,
            operation_key: None,
            launch_id: self.launch_id.as_deref(),
            accepted_at: date(&self.accepted_at)?,
        })
    }

    fn validate(&self) -> Result<(), RoutineStoreError> {
        if Self::new(&self.repository_id, self.coordination.clone(), self.run()?)?
            .with_selected_event(self.selected_event())?
            != *self
        {
            return Err(invalid("inconsistent automatic claim intent"));
        }
        Ok(())
    }

    pub fn coordination(&self) -> &AutomaticCoordination {
        &self.coordination
    }

    pub fn run_key(&self) -> &str {
        &self.run_key
    }

    pub fn repository_id(&self) -> &str {
        &self.repository_id
    }

    pub fn routine_id(&self) -> &str {
        &self.routine_id
    }

    pub fn definition_fingerprint(&self) -> &str {
        &self.definition_fingerprint
    }

    fn owner_path(&self) -> &str {
        &self.admission.owner.owner_path
    }

    fn queue_key(&self) -> Option<&str> {
        match &self.coordination {
            AutomaticCoordination::Schedule { .. } => None,
            AutomaticCoordination::Event { queue_key, .. } => Some(queue_key),
        }
    }

    fn verify_attempt(&self, attempt: &RoutineClaimAttempt) -> Result<(), RoutineStoreError> {
        if !attempt.valid()
            || attempt.repository_id() != self.repository_id()
            || attempt.routine_id() != self.routine_id()
            || attempt.run_key() != self.run_key()
            || attempt.definition_hash() != self.definition_fingerprint()
            || attempt.claimed_at() != date(&self.accepted_at)?.timestamp()
        {
            return Err(invalid(
                "remote claim candidate does not match the automatic admission",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
struct JournalRow {
    run_key: String,
    owner_path: String,
    routine_id: String,
    attempt: Option<RoutineClaimAttempt>,
    intent: Option<AutomaticAdmission>,
    run_id: Option<String>,
    event_queue_key: Option<String>,
    phase: String,
}

const JOURNAL_PROJECTION: &str = "run_key, owner_path, routine_id, attempt_json, intent_json, routine_run_id, event_queue_key, phase";

fn journal_row(row: sqlx::sqlite::SqliteRow) -> Result<JournalRow, RoutineStoreError> {
    let row = JournalRow {
        run_key: row.try_get("run_key")?,
        owner_path: row.try_get("owner_path")?,
        routine_id: row.try_get("routine_id")?,
        attempt: row
            .try_get::<Option<String>, _>("attempt_json")?
            .as_deref()
            .map(decode)
            .transpose()?,
        intent: row
            .try_get::<Option<String>, _>("intent_json")?
            .as_deref()
            .map(decode)
            .transpose()?,
        run_id: row.try_get("routine_run_id")?,
        event_queue_key: row.try_get("event_queue_key")?,
        phase: row.try_get("phase")?,
    };
    if let Some(attempt) = &row.attempt
        && (!attempt.valid()
            || attempt.run_key() != row.run_key
            || attempt.routine_id() != row.routine_id)
    {
        return Err(invalid("inconsistent automatic claim candidate"));
    }
    if let Some(intent) = &row.intent {
        intent.validate()?;
        if row.run_key != intent.run_key
            || row.owner_path != intent.owner_path()
            || row.routine_id != intent.routine_id
            || row.event_queue_key.as_deref() != intent.queue_key()
        {
            return Err(invalid("inconsistent automatic journal scope"));
        }
        intent.verify_attempt(
            row.attempt
                .as_ref()
                .ok_or_else(|| invalid("missing claim candidate"))?,
        )?;
    }
    Ok(row)
}

impl JournalRow {
    fn verify_run(&self, record: &RoutineRunRecord) -> Result<(), RoutineStoreError> {
        let Some(metadata) = &record.admission else {
            return Err(invalid("automatic admission lacks its run metadata"));
        };
        let expected_event = match metadata.trigger {
            RoutineExecutionTrigger::Schedule { .. } => false,
            RoutineExecutionTrigger::Event { .. } => true,
            RoutineExecutionTrigger::Manual => {
                return Err(invalid("automatic admission has a manual run"));
            }
        };
        if self.run_id.as_deref() != Some(record.routine_run_id.as_str())
            || self.owner_path != record.owner_path
            || self.owner_path != metadata.owner.owner_path
            || self.routine_id != record.routine_id
            || !matches!(metadata.initiator, RoutineRunInitiator::Automatic { .. })
            || record.operation_key.is_some()
            || self.event_queue_key.is_some() != expected_event
            || !matches!(self.phase.as_str(), "admitted" | "action_permitted")
            || self
                .attempt
                .as_ref()
                .is_some_and(|attempt| attempt.definition_hash() != record.definition_fingerprint)
        {
            return Err(invalid("inconsistent automatic run scope"));
        }
        Ok(())
    }
}

async fn journal_by_key(
    connection: &mut SqliteConnection,
    run_key: &str,
) -> Result<Option<JournalRow>, RoutineStoreError> {
    sqlx::query(&format!(
        "SELECT {JOURNAL_PROJECTION} FROM routine_automatic_admissions WHERE run_key = ?"
    ))
    .bind(run_key)
    .fetch_optional(connection)
    .await?
    .map(journal_row)
    .transpose()
}

async fn journal_by_run(
    connection: &mut SqliteConnection,
    run_id: &str,
) -> Result<Option<JournalRow>, RoutineStoreError> {
    sqlx::query(&format!(
        "SELECT {JOURNAL_PROJECTION} FROM routine_automatic_admissions WHERE routine_run_id = ?"
    ))
    .bind(run_id)
    .fetch_optional(connection)
    .await?
    .map(journal_row)
    .transpose()
}

pub(super) async fn has_pending_intent(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
) -> Result<bool, RoutineStoreError> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM routine_automatic_admissions WHERE owner_path = ? AND routine_id = ? AND phase IN ('prepared', 'intent'))",
    ).bind(owner_path).bind(routine_id).fetch_one(connection).await?)
}

/// The same journal must not contain an automatic claim/intent belonging
/// to a proposed marked run. Even a pending CAS has no committed run row
/// yet, so absence from routine_runs alone is not sufficient evidence.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn conflicts_with_marked_no_effect(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
    run_id: &str,
    launch_id: Option<&str>,
    exact_pending_key: Option<&str>,
) -> Result<bool, RoutineStoreError> {
    let rows = sqlx::query(&format!(
        "SELECT {JOURNAL_PROJECTION} FROM routine_automatic_admissions WHERE (? IS NULL OR run_key IS NOT ?) AND (routine_run_id = ? OR phase IN ('prepared', 'intent') OR (owner_path = ? AND routine_id = ? AND phase IN ('admitted', 'action_permitted') AND NOT EXISTS (SELECT 1 FROM routine_runs WHERE routine_runs.routine_run_id = routine_automatic_admissions.routine_run_id)))"
    ))
    .bind(exact_pending_key)
    .bind(exact_pending_key)
    .bind(run_id)
    .bind(owner_path)
    .bind(routine_id)
    .fetch_all(connection)
    .await?;
    for row in rows {
        let row = journal_row(row)?;
        // Same candidate, or a same-scope admitted/permit journal whose
        // referenced run is missing: neither proves a distinct known run.
        if row.run_id.is_some() {
            return Ok(true);
        }
        let intent = row
            .intent
            .as_ref()
            .ok_or_else(|| invalid("missing automatic intent"))?;
        if (row.owner_path == owner_path && row.routine_id == routine_id)
            || intent.routine_run_id == run_id
            || launch_id.is_some_and(|id| intent.launch_id.as_deref() == Some(id))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn verify_scope(row: &JournalRow, request: &AutomaticAdmission) -> Result<(), RoutineStoreError> {
    if row.owner_path != request.owner_path() || row.routine_id != request.routine_id {
        return Err(invalid("automatic claim key belongs to a different scope"));
    }
    Ok(())
}

pub(super) async fn coordination_is_current(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
) -> Result<bool, RoutineStoreError> {
    match &request.coordination {
        AutomaticCoordination::Schedule { expected, .. } => Ok(operational::schedule_state_on(
            connection,
            request.owner_path(),
            &request.routine_id,
        )
        .await?
        .as_ref()
            == Some(expected)),
        AutomaticCoordination::Event {
            queue_key,
            event_key,
        } => {
            if let Some(selected) = request.selected_event()
                && operational::next_pending_event_on(connection, request.owner_path())
                    .await?
                    .as_ref()
                    != Some(selected)
            {
                return Ok(false);
            }
            let RoutineExecutionTrigger::Event { event, entry_path } = &request.admission.trigger
            else {
                return Err(invalid("missing event trigger"));
            };
            let RoutineTrigger::Event { match_, .. } = &request.definition.trigger else {
                return Err(invalid("missing event definition"));
            };
            let property_key = match_.as_ref().map(|m| m.field.as_str());
            let payload = sqlx::query_scalar::<_, String>(
                r#"SELECT payload_json FROM routine_event_queue
                   WHERE queue_key = ? AND event_key = ? AND owner_path = ? AND routine_id = ?
                     AND definition_fingerprint = ? AND event_type = ? AND entry_path = ?
                     AND property_key IS ? AND state = 'pending'
                     AND NOT EXISTS (
                        SELECT 1 FROM routine_event_queue active
                        WHERE active.owner_path = routine_event_queue.owner_path
                          AND active.routine_id = routine_event_queue.routine_id AND active.state = 'active'
                     )
                     AND NOT EXISTS (
                        SELECT 1 FROM routine_event_queue earlier
                        WHERE earlier.owner_path = routine_event_queue.owner_path
                          AND earlier.routine_id = routine_event_queue.routine_id AND earlier.state = 'pending'
                          AND (earlier.observed_at, earlier.queue_key) < (routine_event_queue.observed_at, routine_event_queue.queue_key)
                     )"#,
            ).bind(queue_key).bind(event_key).bind(request.owner_path()).bind(&request.routine_id)
                .bind(&request.definition_fingerprint).bind(event.as_str()).bind(entry_path).bind(property_key)
                .fetch_optional(connection).await?;
            match payload {
                None => Ok(false),
                Some(payload) => {
                    let payload: super::observation::CollectionEventPayload = decode(&payload)?;
                    Ok(payload.collection_path == request.owner_path()
                        && payload.item_path == *entry_path
                        && payload.event_type == event.as_str()
                        && payload.property_key.as_deref() == property_key
                        && payload.execution_run_id.is_none())
                }
            }
        }
    }
}

/// Activation adds only the exact admitted run id to the original
/// payload. Compare JSON values because SQLite's json_set need not
/// preserve the producer's whitespace or object serialization.
fn selected_event_payload_matches(
    request: &AutomaticAdmission,
    payload_json: &str,
    run_id: Option<&str>,
) -> Result<bool, RoutineStoreError> {
    let Some(selected) = request.selected_event() else {
        return Ok(true);
    };
    // Do not let an ambiguous/malformed typed event (for example,
    // duplicate recognized fields) pass a JSON value comparison.
    let _: super::observation::CollectionEventPayload = decode(payload_json)?;
    let mut expected: serde_json::Value = decode(&selected.payload_json)?;
    let object = expected
        .as_object_mut()
        .ok_or_else(|| invalid("invalid selected event payload"))?;
    if let Some(run_id) = run_id {
        object.insert(
            "executionRunId".into(),
            serde_json::Value::String(run_id.into()),
        );
    }
    Ok(decode::<serde_json::Value>(payload_json)? == expected)
}

/// Only the known claim winner may activate a queue entry. A known consumed
/// key on another machine (or a legacy local lease) advances coordination
/// without inventing either a local run or a skip.
async fn advance_coordination(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
    won: bool,
) -> Result<(), RoutineStoreError> {
    match &request.coordination {
        AutomaticCoordination::Schedule {
            expected,
            next,
            discarded,
        } => {
            operational::write_schedule_transition_on(
                connection,
                request.owner_path(),
                &request.routine_id,
                Some(expected),
                next,
                if won { discarded.as_ref() } else { None },
            )
            .await?;
        }
        AutomaticCoordination::Event { queue_key, .. } => {
            if won {
                if !operational::activate_event_on(connection, queue_key, &request.routine_run_id)
                    .await?
                {
                    return Err(invalid("automatic event is no longer pending"));
                }
            } else {
                operational::finish_event_on(connection, queue_key, "completed").await?;
            }
        }
    }
    Ok(())
}

async fn blocked(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
) -> Result<bool, RoutineStoreError> {
    Ok(
        has_pending_intent(connection, request.owner_path(), &request.routine_id).await?
            || operational::blocking_run(connection, request.owner_path(), &request.routine_id)
                .await?
                .is_some(),
    )
}

async fn admit(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    request: &AutomaticAdmission,
) -> Result<RoutineRunRecord, RoutineStoreError> {
    match operational::admit_run_in_transaction(transaction, request.run()?).await? {
        RoutineRunAdmitResult::Admitted(record) => Ok(record),
        _ => Err(invalid("automatic claim could not create its unique run")),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum AutomaticAdmitResult {
    /// A record and coordination are durable; another committed transition
    /// still has to permit the action.
    Admitted(Box<RoutineRunRecord>),
    Consumed,
    Blocked,
    Stale,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) mod current;
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub use current::{CurrentAutomaticAction, CurrentAutomaticResult};

pub async fn admit_local_automatic(
    pool: &SqlitePool,
    request: &AutomaticAdmission,
    expires_at: DateTime<Utc>,
) -> Result<AutomaticAdmitResult, RoutineStoreError> {
    validate_local_request(request, expires_at)?;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let result = admit_local_automatic_on(&mut transaction, request, expires_at).await?;
    transaction.commit().await?;
    Ok(result)
}

fn validate_local_request(
    request: &AutomaticAdmission,
    expires_at: DateTime<Utc>,
) -> Result<(), RoutineStoreError> {
    request.validate()?;
    if expires_at < date(&request.accepted_at)? {
        return Err(invalid("invalid automatic lease expiry"));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum AutomaticReadRefusal {
    PendingKey,
    Consumed,
    Blocked,
    Stale,
}

impl AutomaticReadRefusal {
    fn local(self) -> AutomaticAdmitResult {
        match self {
            Self::PendingKey | Self::Blocked => AutomaticAdmitResult::Blocked,
            Self::Consumed => AutomaticAdmitResult::Consumed,
            Self::Stale => AutomaticAdmitResult::Stale,
        }
    }

    fn remote(self) -> PrepareRemoteResult {
        match self {
            Self::PendingKey => PrepareRemoteResult::Pending,
            Self::Consumed => PrepareRemoteResult::Consumed,
            Self::Blocked => PrepareRemoteResult::Blocked,
            Self::Stale => PrepareRemoteResult::Stale,
        }
    }
}

async fn read_automatic_refusal(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    request: &AutomaticAdmission,
) -> Result<Option<AutomaticReadRefusal>, RoutineStoreError> {
    if let Some(row) = journal_by_key(transaction, request.run_key()).await? {
        verify_scope(&row, request)?;
        return Ok(Some(if row.intent.is_some() {
            AutomaticReadRefusal::PendingKey
        } else {
            AutomaticReadRefusal::Consumed
        }));
    }
    if blocked(transaction, request).await? {
        return Ok(Some(AutomaticReadRefusal::Blocked));
    }
    if !coordination_is_current(transaction, request).await? {
        return Ok(Some(AutomaticReadRefusal::Stale));
    }
    Ok(None)
}

async fn admit_local_automatic_on(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    request: &AutomaticAdmission,
    expires_at: DateTime<Utc>,
) -> Result<AutomaticAdmitResult, RoutineStoreError> {
    if let Some(refusal) = read_automatic_refusal(transaction, request).await? {
        return Ok(refusal.local());
    }
    admit_local_automatic_effect(transaction, request, expires_at).await
}

async fn admit_local_automatic_effect(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    request: &AutomaticAdmission,
    expires_at: DateTime<Utc>,
) -> Result<AutomaticAdmitResult, RoutineStoreError> {
    let claimed = operational::claim_local_run_on(
        transaction,
        request.run_key(),
        &request.routine_id,
        &request.accepted_at,
        &operational::timestamp(expires_at),
    )
    .await?;
    if !claimed {
        advance_coordination(transaction, request, false).await?;
        return Ok(AutomaticAdmitResult::Consumed);
    }
    let record = admit(transaction, request).await?;
    sqlx::query(
        "INSERT INTO routine_automatic_admissions (run_key, owner_path, routine_id, routine_run_id, event_queue_key, phase) VALUES (?, ?, ?, ?, ?, 'admitted')",
    ).bind(request.run_key()).bind(request.owner_path()).bind(&request.routine_id)
        .bind(&request.routine_run_id).bind(request.queue_key()).execute(&mut **transaction).await?;
    advance_coordination(transaction, request, true).await?;
    Ok(AutomaticAdmitResult::Admitted(Box::new(record)))
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn validate_marked_local_request(
    request: &AutomaticAdmission,
    expires_at: DateTime<Utc>,
) -> Result<(), RoutineStoreError> {
    validate_local_request(request, expires_at)?;
    validate_marked_automatic_request(request)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn validate_marked_automatic_request(
    request: &AutomaticAdmission,
) -> Result<(), RoutineStoreError> {
    let valid = match &request.admission.executor {
        RoutineExecutionAgent::Agent { agent: Some(_), .. } => {
            request.admission.boot_witness.is_some()
                && request.admission.execution_scope_id.is_some()
        }
        RoutineExecutionAgent::Runtime => {
            request.admission.boot_witness.is_none()
                && request.admission.execution_scope_id.is_none()
                && request
                    .admission
                    .property_owner_boot_witness
                    .as_ref()
                    .is_some_and(|witness| {
                        witness.matches_admission(
                            &request.admission,
                            &request.routine_id,
                            &request.routine_run_id,
                        )
                    })
                && request.admission.owner.kind == RoutineOwnerKind::Collection
                && matches!(request.coordination, AutomaticCoordination::Event { .. })
                && matches!(
                    request.definition.action,
                    RoutineAction::UpdateProperties {
                        target: RoutineActionTarget::TriggerItem,
                        ..
                    }
                )
                && super::parser::execution_fingerprint(&request.definition)
                    == request.definition_fingerprint
        }
        _ => false,
    };
    if !valid {
        return Err(invalid("invalid prepared marked automatic admission"));
    }
    Ok(())
}

/// The same local claim/coordination/admission transaction, with the
/// verified host recheck after acquiring SQLite's writer. A distinct
/// definite non-admission may clear only its own marker.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn admit_marked_local_automatic<
    F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
>(
    pool: &SqlitePool,
    request: &AutomaticAdmission,
    expires_at: DateTime<Utc>,
    clearance: operational::clearance_pending::TransactionClearance<'_>,
    recheck: impl FnOnce() -> F + Send,
) -> Result<
    (
        operational::clearance_pending::MarkedWriteResult<AutomaticAdmitResult>,
        bool,
        Option<AdmittedPropertyAction>,
    ),
    RoutineStoreError,
> {
    use operational::clearance_pending::{ClearanceCheck, MarkedWriteResult, unknown_clearance};
    validate_marked_local_request(request, expires_at)?;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck().await?;
    let refusal = read_automatic_refusal(&mut transaction, request).await?;
    let barrier = clearance.read(&mut transaction).await?;
    let known = !matches!(barrier, ClearanceCheck::Unknown);
    let result = if let Some(refusal) = refusal {
        MarkedWriteResult::Ordinary(refusal.local())
    } else {
        match barrier {
            ClearanceCheck::Clear => MarkedWriteResult::Ordinary(
                admit_local_automatic_effect(&mut transaction, request, expires_at).await?,
            ),
            blocked => {
                // Existing legacy consumed keys keep their typed result, but
                // never advance coordination while the additional fence holds.
                match legacy_lease_observation(&mut transaction, request).await? {
                    LegacyLease::Exact => {
                        MarkedWriteResult::Ordinary(AutomaticAdmitResult::Consumed)
                    }
                    LegacyLease::Unknown => return Err(unknown_clearance()),
                    LegacyLease::Absent => match blocked {
                        ClearanceCheck::Pending(record) => {
                            MarkedWriteResult::ClearancePending(record)
                        }
                        _ => return Err(unknown_clearance()),
                    },
                }
            }
        }
    };
    let candidate_absent = known
        && !matches!(
            &result,
            MarkedWriteResult::Ordinary(AutomaticAdmitResult::Admitted(_))
        )
        && marked_attempt_absent(&mut transaction, request).await?;
    let no_effect = candidate_absent
        && match &result {
            MarkedWriteResult::Ordinary(result) => {
                !matches!(result, AutomaticAdmitResult::Admitted(_))
                    && marked_nonadmission_is_known(&mut transaction, request, result, false)
                        .await?
            }
            MarkedWriteResult::ClearancePending(_) => true,
        };
    // Capture the *actual* committed event snapshot, not a later row read
    // that could substitute another payload between admission and execution.
    let property = if let MarkedWriteResult::Ordinary(AutomaticAdmitResult::Admitted(record)) =
        &result
        && request.admission.executor == RoutineExecutionAgent::Runtime
    {
        let journal = journal_by_run(&mut transaction, &record.routine_run_id)
            .await?
            .ok_or_else(|| invalid("missing marked property journal"))?;
        Some(
            property_action_on(
                &mut transaction,
                &journal,
                record,
                request.admission.runtime,
                "admitted",
            )
            .await?
            .ok_or_else(|| invalid("invalid marked property admission"))?,
        )
    } else {
        None
    };
    transaction.commit().await?;
    Ok((result, no_effect, property))
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
enum LegacyLease {
    Absent,
    Exact,
    Unknown,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn legacy_lease_observation(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
) -> Result<LegacyLease, RoutineStoreError> {
    let lease = sqlx::query_as::<_, (String, String, String)>(
        "SELECT routine_id, leased_at, expires_at FROM routine_automatic_leases WHERE run_key = ?",
    )
    .bind(request.run_key())
    .fetch_optional(connection)
    .await?;
    Ok(match lease {
        None => LegacyLease::Absent,
        Some((routine_id, leased_at, expires_at))
            if routine_id == request.routine_id() && date(&expires_at)? >= date(&leased_at)? =>
        {
            LegacyLease::Exact
        }
        _ => LegacyLease::Unknown,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn marked_attempt_absent(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
) -> Result<bool, RoutineStoreError> {
    operational::marked_candidate_absent(
        connection,
        request.owner_path(),
        request.routine_id(),
        &request.routine_run_id,
        Some(
            request
                .launch_id
                .as_deref()
                .unwrap_or(&request.routine_run_id),
        ),
    )
    .await
}

/// A consumed key cannot be cleared merely because no new run appeared:
/// read the actual journal and its associated old row, or the exact legacy
/// local lease consumed by the existing claim algorithm. Foreign/unknown
/// journal or blocking row keeps the candidate fenced.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn marked_nonadmission_is_known(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
    result: &AutomaticAdmitResult,
    allow_remote: bool,
) -> Result<bool, RoutineStoreError> {
    let same_source = |record: &RoutineRunRecord| {
        record.admission.as_ref().is_some_and(|admission| {
            admission.project_id == request.admission.project_id
                && admission.owner == request.admission.owner
                && admission.runtime == request.admission.runtime
        })
    };
    if let Some(row) = journal_by_key(connection, request.run_key()).await? {
        verify_scope(&row, request)?;
        let Some(run_id) = row.run_id.as_deref() else {
            return Ok(false);
        };
        let Some(record) = operational::run_by_id(connection, run_id).await? else {
            return Ok(false);
        };
        return Ok(same_source(&record)
            && row.event_queue_key.as_deref() == request.queue_key()
            && record
                .admission
                .as_ref()
                .is_some_and(|a| a.trigger == request.admission.trigger)
            && known_previous_automatic_run(connection, &row, &record, allow_remote).await?);
    }
    match result {
        AutomaticAdmitResult::Admitted(_) => Ok(false),
        AutomaticAdmitResult::Consumed => Ok(matches!(
            legacy_lease_observation(connection, request).await?,
            LegacyLease::Exact
        )),
        AutomaticAdmitResult::Blocked => {
            let Some(record) =
                operational::blocking_run(connection, request.owner_path(), request.routine_id())
                    .await?
            else {
                return Ok(false);
            };
            if !same_source(&record) {
                return Ok(false);
            }
            operational::validate_inventory_admission(&record)?;
            let journal = journal_by_run(connection, &record.routine_run_id).await?;
            match (record.admission.as_ref().map(|a| &a.trigger), journal) {
                (Some(RoutineExecutionTrigger::Manual), None) => Ok(true),
                (
                    Some(
                        RoutineExecutionTrigger::Schedule { .. }
                        | RoutineExecutionTrigger::Event { .. },
                    ),
                    Some(row),
                ) => known_previous_automatic_run(connection, &row, &record, allow_remote).await,
                _ => Ok(false),
            }
        }
        AutomaticAdmitResult::Stale => Ok(true),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn known_previous_automatic_run(
    connection: &mut SqliteConnection,
    row: &JournalRow,
    record: &RoutineRunRecord,
    allow_remote: bool,
) -> Result<bool, RoutineStoreError> {
    operational::validate_inventory_admission(record)?;
    row.verify_run(record)?;
    if row.intent.is_some() {
        return Ok(false);
    }
    if let Some(attempt) = &row.attempt {
        if !allow_remote
            || !remote_marked::recorded_winner_matches(
                connection,
                &row.owner_path,
                &row.routine_id,
                &row.run_key,
                attempt.definition_hash(),
                attempt.claimed_by(),
                attempt.claimed_at(),
            )
            .await?
        {
            return Ok(false);
        }
    } else {
        let lease = sqlx::query_as::<_, (String, String, String)>(
        "SELECT routine_id, leased_at, expires_at FROM routine_automatic_leases WHERE run_key = ?",
    )
    .bind(&row.run_key)
    .fetch_optional(&mut *connection)
    .await?;
        let Some((routine_id, leased_at, expires_at)) = lease else {
            return Ok(false);
        };
        if routine_id != record.routine_id
            || leased_at != record.created_at
            || date(&expires_at)? < date(&leased_at)?
        {
            return Ok(false);
        }
    }
    if row.event_queue_key.is_some() {
        let expected = match record.terminal_status {
            None => "active",
            Some(RoutineRunTerminalStatus::Done) => "completed",
            Some(_) => "failed",
        };
        if admitted_event_state(connection, row, &record.routine_run_id)
            .await?
            .as_deref()
            != Some(expected)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

#[derive(Debug)]
pub enum PrepareRemoteResult {
    Prepared,
    /// Already prepared/submitted; the caller must not replace its candidate.
    Pending,
    Consumed,
    Blocked,
    Stale,
}

pub async fn prepare_remote_automatic(
    pool: &SqlitePool,
    request: &AutomaticAdmission,
    attempt: &RoutineClaimAttempt,
) -> Result<PrepareRemoteResult, RoutineStoreError> {
    request.validate()?;
    request.verify_attempt(attempt)?;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let result = prepare_remote_on(&mut transaction, request, attempt).await?;
    transaction.commit().await?;
    Ok(result)
}

async fn prepare_remote_on(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    request: &AutomaticAdmission,
    attempt: &RoutineClaimAttempt,
) -> Result<PrepareRemoteResult, RoutineStoreError> {
    if let Some(refusal) = read_automatic_refusal(transaction, request).await? {
        return Ok(refusal.remote());
    }
    prepare_remote_effect(transaction, request, attempt).await
}

async fn prepare_remote_effect(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    request: &AutomaticAdmission,
    attempt: &RoutineClaimAttempt,
) -> Result<PrepareRemoteResult, RoutineStoreError> {
    sqlx::query(
        "INSERT INTO routine_automatic_admissions (run_key, owner_path, routine_id, attempt_json, intent_json, event_queue_key, phase) VALUES (?, ?, ?, ?, ?, ?, 'prepared')",
    ).bind(request.run_key()).bind(request.owner_path()).bind(&request.routine_id)
        .bind(encode(attempt)?).bind(encode(request)?).bind(request.queue_key()).execute(&mut **transaction).await?;
    Ok(PrepareRemoteResult::Prepared)
}

#[derive(Debug)]
pub struct PendingRemoteClaim {
    pub candidate: RoutineClaimAttempt,
    pub owner: RoutineExecutionOwner,
    /// If false, no CAS permission was ever granted. If true, absence in
    /// remote history cannot establish that the CAS will never arrive.
    pub may_have_submitted: bool,
}

pub(super) async fn has_marked_pending_claim(pool: &SqlitePool) -> Result<bool, RoutineStoreError> {
    let rows=sqlx::query(&format!("SELECT {JOURNAL_PROJECTION} FROM routine_automatic_admissions WHERE phase IN ('prepared','intent')")).fetch_all(pool).await?;
    for row in rows {
        let row = journal_row(row)?;
        let admission = row
            .intent
            .ok_or_else(|| invalid("missing claim intent"))?
            .admission;
        if admission.boot_witness.is_some() || admission.property_owner_boot_witness.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn pending_remote_claims(
    pool: &SqlitePool,
) -> Result<Vec<PendingRemoteClaim>, RoutineStoreError> {
    let rows = sqlx::query(&format!("SELECT {JOURNAL_PROJECTION} FROM routine_automatic_admissions WHERE phase IN ('prepared', 'intent') ORDER BY run_key"))
        .fetch_all(pool).await?;
    rows.into_iter()
        .map(|row| {
            let row = journal_row(row)?;
            Ok(PendingRemoteClaim {
                candidate: row
                    .attempt
                    .ok_or_else(|| invalid("missing claim candidate"))?,
                owner: row
                    .intent
                    .ok_or_else(|| invalid("missing claim intent"))?
                    .admission
                    .runtime,
                may_have_submitted: row.phase == "intent",
            })
        })
        .collect()
}

/// Exactly one caller can receive permission to contact the remote. A
/// crash after the commit but before the CAS stays ambiguous; the next
/// owner may observe retained history, never replay the CAS.
pub async fn permit_remote_cas(
    pool: &SqlitePool,
    candidate: &RoutineClaimAttempt,
    owner: RoutineExecutionOwner,
) -> Result<Option<RoutineClaimPermit>, RoutineStoreError> {
    permit_remote_cas_inner(pool, candidate, owner, None, async || Ok(())).await
}

async fn permit_remote_cas_inner<
    F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
>(
    pool: &SqlitePool,
    candidate: &RoutineClaimAttempt,
    owner: RoutineExecutionOwner,
    expected: Option<&AutomaticAdmission>,
    recheck: impl FnOnce() -> F + Send,
) -> Result<Option<RoutineClaimPermit>, RoutineStoreError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck().await?;
    let Some(row) = journal_by_key(&mut transaction, candidate.run_key()).await? else {
        return Ok(None);
    };
    if row.phase != "prepared"
        || row.attempt.as_ref() != Some(candidate)
        || row
            .intent
            .as_ref()
            .is_none_or(|request| request.admission.runtime != owner)
    {
        return Ok(None);
    }
    let request = row.intent.as_ref().unwrap();
    if expected.is_some_and(|expected| request != expected) {
        return Ok(None);
    }
    // A prepared v1 intent may predate recognition of a terminal scope
    // fence. Re-read the same blocker before granting external CAS; its
    // persisted intent does not itself establish cessation.
    if operational::blocking_run(&mut transaction, request.owner_path(), &request.routine_id)
        .await?
        .is_some()
        || !coordination_is_current(&mut transaction, request).await?
    {
        return Ok(None);
    }
    let updated = sqlx::query("UPDATE routine_automatic_admissions SET phase = 'intent' WHERE run_key = ? AND phase = 'prepared'")
        .bind(candidate.run_key()).execute(&mut *transaction).await?;
    if updated.rows_affected() != 1 {
        return Ok(None);
    }
    if expected.is_some()
        && !journal_by_key(&mut transaction, candidate.run_key())
            .await?
            .is_some_and(|row| {
                row.phase == "intent"
                    && row.attempt.as_ref() == Some(candidate)
                    && row.intent.as_ref() == expected
            })
    {
        return Err(invalid("remote permit transition not confirmed"));
    }
    transaction.commit().await?;
    Ok(Some(RoutineClaimPermit::new(candidate.clone())))
}

/// Identity whose instance termination has been independently established
/// by the physical owner. The caller supplies that evidence; this module
/// cannot infer it from time, a lease, or an unavailable connection.
#[derive(Debug, Clone, Copy)]
pub struct EndedRoutineOwner {
    pub owner: RoutineExecutionOwner,
}

/// Clear a prepared but never submitted intent only with exact ended-owner
/// evidence. Neither checkpoint nor queue is advanced, so normal future
/// eligibility evaluation may consider the still unclaimed trigger.
pub async fn recover_unsubmitted_claim(
    pool: &SqlitePool,
    candidate: &RoutineClaimAttempt,
    ended: EndedRoutineOwner,
) -> Result<bool, RoutineStoreError> {
    recover_unsubmitted_claim_inner(pool, candidate, ended, None, async || Ok(())).await
}

/// Exact live handoff, or the same request with the prior property's
/// immutable event snapshot. The recovery path never constructs a permit.
#[derive(Clone, Copy)]
struct ExpectedRemoteResolution<'a> {
    request: &'a AutomaticAdmission,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    prior_property_event: Option<&'a remote_recovery::PriorPropertyEvent>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl ExpectedRemoteResolution<'_> {
    async fn event_matches(
        self,
        connection: &mut SqliteConnection,
        state: &str,
        run: Option<&str>,
    ) -> Result<bool, RoutineStoreError> {
        match self.prior_property_event {
            Some(event) => event.matches(connection, self.request, state, run).await,
            None => Ok(true),
        }
    }
}

async fn recover_unsubmitted_claim_inner<
    F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
>(
    pool: &SqlitePool,
    candidate: &RoutineClaimAttempt,
    ended: EndedRoutineOwner,
    expected: Option<ExpectedRemoteResolution<'_>>,
    recheck: impl Fn() -> F + Send + Sync,
) -> Result<bool, RoutineStoreError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck().await?;
    let Some(row) = journal_by_key(&mut transaction, candidate.run_key()).await? else {
        return Ok(false);
    };
    if row.phase != "prepared"
        || row.attempt.as_ref() != Some(candidate)
        || row
            .intent
            .as_ref()
            .is_none_or(|request| request.admission.runtime != ended.owner)
    {
        return Ok(false);
    }
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(expected) = expected {
        if !remote_recovery::exact_pending_before_row(&mut transaction, &row, expected, candidate)
            .await?
            || !coordination_is_current(&mut transaction, expected.request).await?
        {
            return Ok(false);
        }
    }
    let deleted = sqlx::query("DELETE FROM routine_automatic_admissions WHERE run_key = ?")
        .bind(candidate.run_key())
        .execute(&mut *transaction)
        .await?;
    if deleted.rows_affected() != 1 {
        return Ok(false);
    }
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(expected) = expected {
        if !remote_recovery::exact_unsubmitted_no_effect(&mut transaction, expected).await? {
            return Err(invalid("exact recovered remote prepare not confirmed"));
        }
        recheck().await?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let _ = expected;
    transaction.commit().await?;
    Ok(true)
}

#[derive(Debug, Clone, Copy)]
pub enum RemoteClaimResolver {
    AdmittingOwner(RoutineExecutionOwner),
    Recovery(EndedRoutineOwner),
}

/// Only conclusive Git evidence can resolve a submitted intent. Unknown
/// or unavailable observations have no transition, no record and no skip.
/// The record and checkpoint/queue are made durable together once, even
/// if the exact winning attempt has moved into retained parent history.
pub async fn resolve_remote_automatic(
    pool: &SqlitePool,
    proof: &RoutineClaimProof,
    resolver: RemoteClaimResolver,
    observed_at: DateTime<Utc>,
) -> Result<AutomaticAdmitResult, RoutineStoreError> {
    let (result, _, _) =
        resolve_remote_automatic_inner(pool, proof, resolver, observed_at, None, async || Ok(()))
            .await?;
    Ok(result)
}

async fn resolve_remote_automatic_inner<
    F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
>(
    pool: &SqlitePool,
    proof: &RoutineClaimProof,
    resolver: RemoteClaimResolver,
    observed_at: DateTime<Utc>,
    expected: Option<ExpectedRemoteResolution<'_>>,
    recheck: impl Fn() -> F + Send + Sync,
) -> Result<(AutomaticAdmitResult, bool, Option<AdmittedPropertyAction>), RoutineStoreError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck().await?;
    let candidate = proof.candidate();
    let Some(row) = journal_by_key(&mut transaction, candidate.run_key()).await? else {
        return Err(invalid("claim evidence has no durable intent"));
    };
    if row.attempt.as_ref() != Some(candidate) {
        return Err(invalid("claim evidence belongs to a different attempt"));
    }
    if row.phase == "prepared" {
        return Err(invalid("claim evidence precedes CAS permission"));
    }
    if row.phase != "intent" {
        if expected.is_some() {
            return Err(invalid("marked remote intent already changed"));
        }
        return Ok((AutomaticAdmitResult::Consumed, false, None));
    }
    let recovering = matches!(resolver, RemoteClaimResolver::Recovery(_));
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if recovering && let Some(expected) = expected {
        if !remote_recovery::exact_pending_before_row(&mut transaction, &row, expected, candidate)
            .await?
        {
            return Err(invalid("exact prior remote pending intent changed"));
        }
    }
    let request = row.intent.ok_or_else(|| invalid("missing claim intent"))?;
    if expected.is_some_and(|expected| expected.request != &request) {
        return Err(invalid("marked remote intent changed"));
    }
    let owner = match resolver {
        RemoteClaimResolver::AdmittingOwner(owner) => owner,
        RemoteClaimResolver::Recovery(ended) => ended.owner,
    };
    if owner != request.admission.runtime {
        return Err(invalid("claim resolution belongs to another owner"));
    }
    if !coordination_is_current(&mut transaction, &request).await? {
        // No compatible writer may move this exact pending coordination.
        // Retain evidence rather than silently overwriting another state.
        return Err(invalid("pending claim coordination changed"));
    }
    let claimed_at = DateTime::from_timestamp(proof.claimed_at(), 0)
        .ok_or_else(|| invalid("invalid remote claim timestamp"))?;
    operational::record_remote_claim_on(
        &mut transaction,
        request.owner_path(),
        &request.routine_id,
        request.run_key(),
        proof.definition_hash(),
        proof.claimed_by(),
        &operational::timestamp(claimed_at),
    )
    .await?;
    let won = proof.won();
    let changed = sqlx::query("UPDATE routine_automatic_admissions SET intent_json = NULL, routine_run_id = ?, phase = ? WHERE run_key = ? AND phase = 'intent'")
        .bind(won.then_some(request.routine_run_id.as_str()))
        .bind(if won { "admitted" } else { "lost" })
        .bind(request.run_key()).execute(&mut *transaction).await?;
    if changed.rows_affected() != 1 {
        return Err(invalid("remote resolution transition not confirmed"));
    }
    if !won {
        advance_coordination(&mut transaction, &request, false).await?;
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        if let Some(expected) = expected
            && (!remote_marked::exact_resolved_loss(&mut transaction, &request, proof).await?
                || !expected
                    .event_matches(&mut transaction, "completed", None)
                    .await?)
        {
            return Err(invalid("exact remote loss not confirmed"));
        }
        if recovering && expected.is_some() {
            recheck().await?;
        }
        transaction.commit().await?;
        return Ok((AutomaticAdmitResult::Consumed, expected.is_some(), None));
    }
    let mut record = admit(&mut transaction, &request).await?;
    advance_coordination(&mut transaction, &request, true).await?;
    if recovering {
        settle_before_action(&mut transaction, &record, observed_at).await?;
        record = operational::run_by_id(&mut transaction, &request.routine_run_id)
            .await?
            .ok_or_else(|| invalid("settled automatic run missing"))?;
    }
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(expected) = expected
        && !(if recovering {
            record.terminal_observed_at.as_deref()
                == Some(operational::timestamp(observed_at).as_str())
                && remote_recovery::exact_recovered_win(&mut transaction, expected, proof, &record)
                    .await?
        } else {
            remote_marked::exact_resolved_win(&mut transaction, &request, proof, &record).await?
        })
    {
        return Err(invalid("exact remote winner not confirmed"));
    }
    // Capture the exact active event payload in the actual admission
    // transaction, before handing the marked property action to its owner.
    let property = if !recovering
        && expected.is_some()
        && request.admission.executor == RoutineExecutionAgent::Runtime
    {
        let journal = journal_by_run(&mut transaction, &record.routine_run_id)
            .await?
            .ok_or_else(|| invalid("missing marked remote property journal"))?;
        Some(
            property_action_on(&mut transaction, &journal, &record, owner, "admitted")
                .await?
                .ok_or_else(|| invalid("invalid marked remote property admission"))?,
        )
    } else {
        None
    };
    if recovering && expected.is_some() {
        recheck().await?;
    }
    transaction.commit().await?;
    Ok((
        AutomaticAdmitResult::Admitted(Box::new(record)),
        false,
        property,
    ))
}

/// Mark the last safe boundary before starting either an ACP process/prompt
/// or a property action. Only a successful committed true return is a fresh
/// permission; a lost response gives no permission to try again.
pub async fn permit_automatic_action(
    pool: &SqlitePool,
    run_id: &str,
    owner: RoutineExecutionOwner,
) -> Result<bool, RoutineStoreError> {
    permit_automatic_action_inner(pool, run_id, owner, None, None, async || Ok(())).await
}

/// Immutable handoff from this actual marked local admission. Used in
/// the existing permit and scope-binding transactions, not as a second
/// journal or reusable action token.
pub(super) struct ExpectedLocalAutomatic<'a> {
    pub request: &'a AutomaticAdmission,
    pub expires_at: DateTime<Utc>,
    pub record: &'a RoutineRunRecord,
}

fn exact_expected_record(
    request: &AutomaticAdmission,
    expected: &RoutineRunRecord,
    row: &JournalRow,
    record: &RoutineRunRecord,
) -> Result<bool, RoutineStoreError> {
    let run = request.run()?;
    if row.run_key != request.run_key
        || row.intent.is_some()
        || row.event_queue_key.as_deref() != request.queue_key()
        || record != expected
        || record.routine_run_id != run.routine_run_id
        || record.routine_id != run.routine_id
        || record.launch_id != run.launch_id.unwrap_or(run.routine_run_id)
        || record.definition_fingerprint != run.definition_fingerprint
        || record.definition_json != encode(run.definition)?
        || record.admission.as_ref() != Some(run.admission)
        || record.created_at != operational::timestamp(run.accepted_at)
    {
        return Ok(false);
    }
    row.verify_run(record)?;
    Ok(true)
}

impl ExpectedLocalAutomatic<'_> {
    async fn matches_identity(
        &self,
        connection: &mut SqliteConnection,
        row: &JournalRow,
        record: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        validate_local_request(self.request, self.expires_at)?;
        if row.attempt.is_some() || !exact_expected_record(self.request, self.record, row, record)?
        {
            return Ok(false);
        }
        let run = self.request.run()?;
        let expires_at = operational::timestamp(self.expires_at);
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM routine_automatic_leases WHERE run_key = ? AND routine_id = ? AND leased_at = ? AND expires_at = ?)",
        )
        .bind(self.request.run_key())
        .bind(run.routine_id)
        .bind(&self.request.accepted_at)
        .bind(expires_at)
        .fetch_one(connection)
        .await?)
    }
    async fn matches(
        &self,
        connection: &mut SqliteConnection,
        row: &JournalRow,
        record: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        if !self.matches_identity(connection, row, record).await? {
            return Ok(false);
        }
        if let Some(event) = self.request.selected_event() {
            let payload = sqlx::query_scalar::<_, String>(
                "SELECT payload_json FROM routine_event_queue WHERE queue_key=? AND event_key=? AND owner_path=? AND routine_id=? AND definition_fingerprint=? AND state='active'",
            )
            .bind(&event.queue_key).bind(&event.event_key).bind(&event.owner_path)
            .bind(&event.routine_id).bind(&event.definition_fingerprint)
            .fetch_optional(&mut *connection).await?;
            let Some(payload) = payload else {
                return Ok(false);
            };
            if !selected_event_payload_matches(
                self.request,
                &payload,
                Some(&record.routine_run_id),
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

pub(super) enum ExpectedMarkedAutomatic<'a> {
    Local(ExpectedLocalAutomatic<'a>),
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    Remote(remote_marked::ExpectedRemoteAutomatic<'a>),
}

impl ExpectedMarkedAutomatic<'_> {
    async fn matches(
        &self,
        connection: &mut SqliteConnection,
        row: &JournalRow,
        record: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        match self {
            Self::Local(expected) => expected.matches(connection, row, record).await,
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            Self::Remote(expected) => expected.matches(connection, row, record).await,
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn permit_marked_local_automatic_action<
    F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
>(
    pool: &SqlitePool,
    expected: ExpectedLocalAutomatic<'_>,
    recheck: impl FnOnce() -> F + Send,
) -> Result<bool, RoutineStoreError> {
    validate_marked_local_request(expected.request, expected.expires_at)?;
    if !matches!(
        expected.request.admission.executor,
        RoutineExecutionAgent::Agent { .. }
    ) {
        return Ok(false);
    }
    permit_automatic_action_inner(
        pool,
        &expected.record.routine_run_id,
        expected.request.admission.runtime,
        None,
        Some(ExpectedMarkedAutomatic::Local(expected)),
        recheck,
    )
    .await
}

/// Recheck the same exact action permission in the existing binding or
/// property transaction. A different journal/key cannot inherit the effect.
pub(super) async fn exact_marked_action_permitted(
    connection: &mut SqliteConnection,
    record: &RoutineRunRecord,
    expected: &ExpectedMarkedAutomatic<'_>,
) -> Result<bool, RoutineStoreError> {
    let Some(row) = journal_by_run(connection, &record.routine_run_id).await? else {
        return Ok(false);
    };
    Ok(row.phase == "action_permitted" && expected.matches(connection, &row, record).await?)
}

/// Read the actual already-bound run under the same committed local
/// action permit, using the original admitted request/lease. Pending
/// scheduler selection is deliberately not consulted after admission.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub async fn verify_scoped_marked_local_automatic_action(
    pool: &SqlitePool,
    request: &AutomaticAdmission,
    expires_at: DateTime<Utc>,
    bound: &RoutineRunRecord,
) -> Result<bool, RoutineStoreError> {
    let mut transaction = pool.begin().await?;
    let current = operational::run_by_id(&mut transaction, &bound.routine_run_id).await?;
    let exact = if let Some(current) =
        current.filter(|current| current == bound && scoped_action_pending(current))
    {
        exact_marked_action_permitted(
            &mut transaction,
            &current,
            &ExpectedMarkedAutomatic::Local(ExpectedLocalAutomatic {
                request,
                expires_at,
                record: bound,
            }),
        )
        .await?
            && remote_marked::resolved_coordination_state(&mut transaction, request, true, "active")
                .await?
    } else {
        false
    };
    transaction.commit().await?;
    Ok(exact)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn scoped_action_pending(record: &RoutineRunRecord) -> bool {
    record.execution_scope.is_some()
        && record.terminal_status.is_none()
        && record.first_prompt_at.is_none()
        && record.scope_cessation_at.is_none()
}

async fn permit_automatic_action_inner<
    F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
>(
    pool: &SqlitePool,
    run_id: &str,
    owner: RoutineExecutionOwner,
    property: Option<&AdmittedPropertyAction>,
    expected: Option<ExpectedMarkedAutomatic<'_>>,
    recheck: impl FnOnce() -> F + Send,
) -> Result<bool, RoutineStoreError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck().await?;
    let Some(row) = journal_by_run(&mut transaction, run_id).await? else {
        return Ok(false);
    };
    if row.phase != "admitted" {
        return Ok(false);
    }
    let Some(record) = operational::run_by_id(&mut transaction, run_id).await? else {
        return Err(invalid("automatic admission lacks its run"));
    };
    row.verify_run(&record)?;
    if record.terminal_status.is_some()
        || record.admission.as_ref().is_none_or(|a| a.runtime != owner)
    {
        return Ok(false);
    }
    // A witnessed property owner cannot use the ordinary saved-row
    // action gate. Only its original marked handoff supplies expected
    // immutable identity to this actual writer transaction.
    if expected.is_none()
        && record
            .admission
            .as_ref()
            .is_some_and(|admission| admission.property_owner_boot_witness.is_some())
    {
        return Ok(false);
    }
    if row.event_queue_key.is_some()
        && admitted_event_state(&mut transaction, &row, &record.routine_run_id)
            .await?
            .as_deref()
            != Some("active")
    {
        return Err(invalid("automatic run lost its admitted event"));
    }
    if let Some(expected) = property
        && !property_action_on(&mut transaction, &row, &record, owner, "admitted")
            .await?
            .is_some_and(|current| current.same_as(expected))
    {
        return Ok(false);
    }
    if let Some(expected) = &expected
        && !expected.matches(&mut transaction, &row, &record).await?
    {
        return Ok(false);
    }
    let updated = sqlx::query("UPDATE routine_automatic_admissions SET phase = 'action_permitted' WHERE routine_run_id = ? AND phase = 'admitted'")
        .bind(run_id).execute(&mut *transaction).await?;
    if updated.rows_affected() != 1 {
        return Ok(false);
    }
    if let Some(expected) = &expected {
        let confirmed = operational::run_by_id(&mut transaction, run_id)
            .await?
            .ok_or_else(|| invalid("marked action row disappeared"))?;
        if !exact_marked_action_permitted(&mut transaction, &confirmed, expected).await? {
            return Err(invalid("marked action permission not confirmed"));
        }
    }
    transaction.commit().await?;
    Ok(true)
}

/// Exact durable runtime event action and its still-active queue payload.
/// No caller data or current Routine definition can substitute for this
/// accepted snapshot. It is not permission to execute.
pub struct AdmittedPropertyAction {
    record: RoutineRunRecord,
    definition: RoutineDefinition,
    event: super::observation::CollectionEventPayload,
    queue_key: String,
    event_key: String,
    payload_json: String,
}

impl AdmittedPropertyAction {
    pub fn record(&self) -> &RoutineRunRecord {
        &self.record
    }
    pub fn definition(&self) -> &RoutineDefinition {
        &self.definition
    }
    pub fn event(&self) -> &super::observation::CollectionEventPayload {
        &self.event
    }

    fn same_as(&self, other: &Self) -> bool {
        self.record == other.record
            && self.queue_key == other.queue_key
            && self.event_key == other.event_key
            && self.payload_json == other.payload_json
    }
}

/// A one-use in-process receipt from the exact committed permit. Dropping
/// or losing it never allows a later read of the row to remake it.
pub struct PermittedPropertyAction(AdmittedPropertyAction, Option<Box<MarkedPropertyIdentity>>);

/// Immutable exact claim/marker identity carried through the original
/// one-use property receipt. Never reconstructable from an admitted row.
enum MarkedPropertyClaim {
    // The ordinary receipt also exists on hosts where the prepared marked
    // constructor is not enabled yet.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux", windows)),
        allow(dead_code)
    )]
    Local {
        expires_at: DateTime<Utc>,
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        repository_witness: Option<uuid::Uuid>,
    },
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    Remote {
        proof: Box<RoutineClaimProof>,
        repository_witness: uuid::Uuid,
    },
}
struct MarkedPropertyIdentity {
    request: AutomaticAdmission,
    claim: MarkedPropertyClaim,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    database: super::store_state::DatabaseIncarnation,
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    intent_id: uuid::Uuid,
}

impl MarkedPropertyIdentity {
    fn expect<'a>(&'a self, action: &'a AdmittedPropertyAction) -> ExpectedMarkedAutomatic<'a> {
        match &self.claim {
            MarkedPropertyClaim::Local { expires_at, .. } => {
                ExpectedMarkedAutomatic::Local(ExpectedLocalAutomatic {
                    request: &self.request,
                    expires_at: *expires_at,
                    record: action.record(),
                })
            }
            #[cfg(any(target_os = "macos", target_os = "linux", windows))]
            MarkedPropertyClaim::Remote { proof, .. } => {
                ExpectedMarkedAutomatic::Remote(remote_marked::ExpectedRemoteAutomatic {
                    request: &self.request,
                    proof,
                    record: action.record(),
                })
            }
        }
    }

    // At terminal readback the exact active event has settled; check the
    // same durable claim identity and let the exact terminal queue snapshot
    // below prove its new state, not the earlier active state.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn settled_matches(
        &self,
        action: &AdmittedPropertyAction,
        connection: &mut SqliteConnection,
        row: &JournalRow,
        record: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        match self.expect(action) {
            ExpectedMarkedAutomatic::Local(expected) => {
                expected.matches_identity(connection, row, record).await
            }
            ExpectedMarkedAutomatic::Remote(expected) => {
                expected.matches_identity(connection, row, record).await
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn repository_candidate(
        &self,
        repository: Option<&crate::git::access::PreparedRoutineRepository<'_>>,
    ) -> Result<Option<RoutineClaimAttempt>, RoutineStoreError> {
        match (&self.claim, repository) {
            (
                MarkedPropertyClaim::Local {
                    repository_witness: None,
                    ..
                },
                None,
            ) => Ok(None),
            (
                MarkedPropertyClaim::Local {
                    repository_witness: Some(witness),
                    ..
                },
                Some(repository),
            ) if *witness == repository.witness_id()
                && repository.is_local()
                && repository.repository_id() == self.request.repository_id() =>
            {
                Ok(None)
            }
            (
                MarkedPropertyClaim::Remote {
                    proof,
                    repository_witness,
                },
                Some(repository),
            ) if *repository_witness == repository.witness_id() => {
                Ok(Some(proof.candidate().clone()))
            }
            _ => Err(invalid("marked property repository changed")),
        }
    }
}

/// Successful admission handoff from the actual marked transaction. The
/// ordinary property reader cannot construct this owned value.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub struct MarkedAdmittedPropertyAction(AdmittedPropertyAction, MarkedPropertyIdentity);

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl MarkedAdmittedPropertyAction {
    pub(super) fn committed(
        action: AdmittedPropertyAction,
        request: AutomaticAdmission,
        expires_at: DateTime<Utc>,
        database: super::store_state::DatabaseIncarnation,
        intent_id: uuid::Uuid,
        repository_witness: Option<uuid::Uuid>,
    ) -> Self {
        Self(
            action,
            MarkedPropertyIdentity {
                request,
                claim: MarkedPropertyClaim::Local {
                    expires_at,
                    repository_witness,
                },
                database,
                intent_id,
            },
        )
    }

    pub(super) fn committed_remote(
        action: AdmittedPropertyAction,
        request: AutomaticAdmission,
        proof: RoutineClaimProof,
        database: super::store_state::DatabaseIncarnation,
        intent_id: uuid::Uuid,
        repository_witness: uuid::Uuid,
    ) -> Self {
        Self(
            action,
            MarkedPropertyIdentity {
                request,
                claim: MarkedPropertyClaim::Remote {
                    proof: Box::new(proof),
                    repository_witness,
                },
                database,
                intent_id,
            },
        )
    }

    pub(super) fn repository_candidate(
        &self,
        repository: Option<&crate::git::access::PreparedRoutineRepository<'_>>,
    ) -> Result<Option<RoutineClaimAttempt>, RoutineStoreError> {
        self.1.repository_candidate(repository)
    }

    pub fn remote_candidate(&self) -> Option<&RoutineClaimAttempt> {
        match &self.1.claim {
            MarkedPropertyClaim::Remote { proof, .. } => Some(proof.candidate()),
            MarkedPropertyClaim::Local { .. } => None,
        }
    }

    pub fn action(&self) -> &AdmittedPropertyAction {
        &self.0
    }

    pub(super) fn matches_marker(
        &self,
        database: super::store_state::DatabaseIncarnation,
        intent_id: uuid::Uuid,
    ) -> bool {
        self.1.database == database && self.1.intent_id == intent_id
    }
}

impl PermittedPropertyAction {
    pub fn action(&self) -> &AdmittedPropertyAction {
        &self.0
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) fn repository_candidate(
        &self,
        repository: Option<&crate::git::access::PreparedRoutineRepository<'_>>,
    ) -> Result<Option<RoutineClaimAttempt>, RoutineStoreError> {
        self.1
            .as_ref()
            .ok_or_else(|| invalid("missing marked property identity"))?
            .repository_candidate(repository)
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub(super) fn matches_marker(
        &self,
        database: super::store_state::DatabaseIncarnation,
        intent_id: uuid::Uuid,
    ) -> bool {
        self.1.as_ref().is_some_and(|identity| {
            identity.database == database && identity.intent_id == intent_id
        })
    }
}

async fn property_action_on(
    connection: &mut SqliteConnection,
    journal: &JournalRow,
    record: &RoutineRunRecord,
    owner: RoutineExecutionOwner,
    phase: &str,
) -> Result<Option<AdmittedPropertyAction>, RoutineStoreError> {
    if record.terminal_status.is_some() {
        return Ok(None);
    }
    property_snapshot_on(connection, journal, record, owner, phase, "active").await
}

fn property_event_items_match(payload: &super::observation::CollectionEventPayload) -> bool {
    let entry_matches = |entry: &super::observation::IndexedItemSnapshot| {
        entry.collection_path == payload.collection_path
            && entry.item_path == payload.item_path
            && entry.repository_path == payload.repository_path
    };
    payload.new_item.as_ref().is_none_or(entry_matches)
        && payload.old_item.as_ref().is_none_or(entry_matches)
}

async fn property_snapshot_on(
    connection: &mut SqliteConnection,
    journal: &JournalRow,
    record: &RoutineRunRecord,
    owner: RoutineExecutionOwner,
    phase: &str,
    event_state: &str,
) -> Result<Option<AdmittedPropertyAction>, RoutineStoreError> {
    let Some(admission) = record.admission.as_ref() else {
        return Ok(None);
    };
    let RoutineExecutionTrigger::Event { event, entry_path } = &admission.trigger else {
        return Ok(None);
    };
    if journal.phase != phase
        || admission.runtime != owner
        || admission.executor != RoutineExecutionAgent::Runtime
        || admission.owner.kind != RoutineOwnerKind::Collection
        || record.launch != RoutineRunLaunch::Runtime
        || record.launch_id != record.routine_run_id
        || !record.source.is_empty()
        || !record.agent_session_id.is_empty()
        || record.source_session_id.is_some()
        || record.first_prompt_at.is_some()
        || record.execution_scope.is_some()
        || admission.execution_scope_id.is_some()
    {
        return Ok(None);
    }
    journal.verify_run(record)?;
    let definition: RoutineDefinition = decode(&record.definition_json)?;
    let RoutineTrigger::Event {
        event: defined_event,
        match_,
    } = &definition.trigger
    else {
        return Err(invalid("missing admitted property event definition"));
    };
    if !matches!(
        definition.action,
        RoutineAction::UpdateProperties {
            target: RoutineActionTarget::TriggerItem,
            ..
        }
    ) || definition.enabled != Some(true)
        || defined_event != event
        || super::parser::execution_fingerprint(&definition) != record.definition_fingerprint
        || record.trigger_type != admission.trigger.as_str()
    {
        return Err(invalid("inconsistent admitted property action definition"));
    }
    let property_key = match_.as_ref().map(|m| m.field.as_str());
    let queue_key = journal
        .event_queue_key
        .as_deref()
        .ok_or_else(|| invalid("missing admitted property event"))?;
    let Some(row) = sqlx::query(
        r#"SELECT event_key, payload_json FROM routine_event_queue
           WHERE queue_key = ? AND owner_path = ? AND routine_id = ?
             AND definition_fingerprint = ? AND event_type = ? AND entry_path = ?
             AND property_key IS ? AND state = ?"#,
    )
    .bind(queue_key)
    .bind(&record.owner_path)
    .bind(&record.routine_id)
    .bind(&record.definition_fingerprint)
    .bind(event.as_str())
    .bind(entry_path)
    .bind(property_key)
    .bind(event_state)
    .fetch_optional(connection)
    .await?
    else {
        return Err(invalid("admitted property event changed"));
    };
    let payload_json: String = row.try_get("payload_json")?;
    let payload: super::observation::CollectionEventPayload = decode(&payload_json)?;
    if payload.collection_path != record.owner_path
        || payload.item_path != *entry_path
        || payload.event_type != event.as_str()
        || payload.property_key.as_deref() != property_key
        || payload.execution_run_id.as_deref() != Some(record.routine_run_id.as_str())
        || !property_event_items_match(&payload)
    {
        return Err(invalid("inconsistent admitted property event payload"));
    }
    Ok(Some(AdmittedPropertyAction {
        record: record.clone(),
        definition,
        event: payload,
        queue_key: queue_key.to_owned(),
        event_key: row.try_get("event_key")?,
        payload_json,
    }))
}

/// A terminal property row is definitive only together with its exact
/// durable event and journal. No missing-row or inferred no-effect proof.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn definitive_property_settlement(
    connection: &mut SqliteConnection,
    record: &RoutineRunRecord,
) -> Result<bool, RoutineStoreError> {
    use RoutineRunReasonCode::*;
    use RoutineRunTerminalStatus::*;
    let (phase, event_state) = match (record.terminal_status, record.reason_code.as_ref()) {
        (Some(Done), None) => ("action_permitted", "completed"),
        (Some(Failed), Some(ActionError)) => ("action_permitted", "failed"),
        (Some(Failed), Some(DispatchFailed)) => ("admitted", "failed"),
        _ => return Ok(false),
    };
    let Some(admission) = record.admission.as_ref() else {
        return Ok(false);
    };
    let Some(ended) = record.terminal_observed_at.as_deref() else {
        return Ok(false);
    };
    // Property outcomes cannot acquire a later agent-session link or a
    // scope release. They are settled once at a canonical observed time.
    if operational::timestamp(date(ended)?) != ended
        || record.updated_at != ended
        || operational::timestamp(date(&record.created_at)?) != record.created_at
        || ended < record.created_at.as_str()
    {
        return Ok(false);
    }
    let Some(journal) = journal_by_run(connection, &record.routine_run_id).await? else {
        return Ok(false);
    };
    Ok(property_snapshot_on(
        connection,
        &journal,
        record,
        admission.runtime,
        phase,
        event_state,
    )
    .await?
    .is_some())
}

async fn read_property_action_on(
    connection: &mut SqliteConnection,
    run_id: &str,
    owner: RoutineExecutionOwner,
    phase: &str,
) -> Result<Option<AdmittedPropertyAction>, RoutineStoreError> {
    let Some(journal) = journal_by_run(connection, run_id).await? else {
        return Ok(None);
    };
    let Some(record) = operational::run_by_id(connection, run_id).await? else {
        return Err(invalid("automatic admission lacks its run"));
    };
    property_action_on(connection, &journal, &record, owner, phase).await
}

pub async fn read_admitted_property_action(
    pool: &SqlitePool,
    run_id: &str,
    owner: RoutineExecutionOwner,
) -> Result<Option<AdmittedPropertyAction>, RoutineStoreError> {
    let mut transaction = pool.begin().await?;
    let action = read_property_action_on(&mut transaction, run_id, owner, "admitted").await?;
    transaction.commit().await?;
    // A newly witnessed marked action can only come from its original
    // immutable in-process handoff, never from this ordinary row reader.
    Ok(action.filter(|action| {
        action
            .record
            .admission
            .as_ref()
            .is_some_and(|admission| admission.property_owner_boot_witness.is_none())
    }))
}

pub async fn permit_admitted_property_action(
    pool: &SqlitePool,
    expected: AdmittedPropertyAction,
    owner: RoutineExecutionOwner,
) -> Result<Option<PermittedPropertyAction>, RoutineStoreError> {
    let permitted = permit_automatic_action_inner(
        pool,
        &expected.record.routine_run_id,
        owner,
        Some(&expected),
        None,
        async || Ok(()),
    )
    .await?;
    Ok(permitted.then_some(PermittedPropertyAction(expected, None)))
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn permit_marked_property_action<
    F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
>(
    pool: &SqlitePool,
    expected: MarkedAdmittedPropertyAction,
    recheck: impl FnOnce() -> F + Send,
) -> Result<Option<PermittedPropertyAction>, RoutineStoreError> {
    let MarkedAdmittedPropertyAction(action, identity) = expected;
    let permitted = permit_automatic_action_inner(
        pool,
        &action.record.routine_run_id,
        identity.request.admission.runtime,
        Some(&action),
        Some(identity.expect(&action)),
        recheck,
    )
    .await?;
    Ok(permitted.then_some(PermittedPropertyAction(action, Some(Box::new(identity)))))
}

/// Recheck read-only evidence after the exact successful permit and before
/// the existing Page mutation. A permitted row by itself is never a receipt.
pub async fn verify_permitted_property_action(
    pool: &SqlitePool,
    permit: &PermittedPropertyAction,
    owner: RoutineExecutionOwner,
) -> Result<bool, RoutineStoreError> {
    let mut transaction = pool.begin().await?;
    let current = read_property_action_on(
        &mut transaction,
        &permit.0.record.routine_run_id,
        owner,
        "action_permitted",
    )
    .await?;
    let current = current.is_some_and(|current| current.same_as(&permit.0));
    let exact_claim = if let Some(identity) = &permit.1 {
        exact_marked_action_permitted(
            &mut transaction,
            permit.0.record(),
            &identity.expect(&permit.0),
        )
        .await?
    } else {
        true
    };
    transaction.commit().await?;
    Ok(current && exact_claim)
}

pub async fn fail_admitted_property_action(
    pool: &SqlitePool,
    expected: AdmittedPropertyAction,
    owner: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    detail: &str,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    settle_property_action(
        pool,
        expected,
        owner,
        "admitted",
        observed_at,
        RoutineRunTerminalStatus::Failed,
        Some(RoutineRunReasonCode::DispatchFailed),
        Some(detail),
        None,
        async || Ok(()),
    )
    .await
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn fail_marked_property_action(
    pool: &SqlitePool,
    expected: MarkedAdmittedPropertyAction,
    observed_at: DateTime<Utc>,
    detail: &str,
    recheck: impl AsyncFnOnce() -> Result<(), RoutineStoreError>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    let MarkedAdmittedPropertyAction(action, identity) = expected;
    settle_property_action(
        pool,
        action,
        identity.request.admission.runtime,
        "admitted",
        observed_at,
        RoutineRunTerminalStatus::Failed,
        Some(RoutineRunReasonCode::DispatchFailed),
        Some(detail),
        Some(&identity),
        recheck,
    )
    .await
}

pub async fn settle_permitted_property_action(
    pool: &SqlitePool,
    permit: PermittedPropertyAction,
    owner: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    outcome: Result<(), &str>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    if permit.1.is_some() {
        return Ok(RoutineRunChangeResult::InvalidTransition);
    }
    settle_permitted_property_action_on(pool, permit, owner, observed_at, outcome, async || Ok(()))
        .await
}

pub(super) async fn settle_permitted_property_action_on(
    pool: &SqlitePool,
    permit: PermittedPropertyAction,
    owner: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    outcome: Result<(), &str>,
    recheck: impl AsyncFnOnce() -> Result<(), RoutineStoreError>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    let (status, reason, detail) = match outcome {
        Ok(()) => (RoutineRunTerminalStatus::Done, None, None),
        Err(detail) => (
            RoutineRunTerminalStatus::Failed,
            Some(RoutineRunReasonCode::ActionError),
            Some(detail),
        ),
    };
    settle_property_action(
        pool,
        permit.0,
        owner,
        "action_permitted",
        observed_at,
        status,
        reason,
        detail,
        permit.1.as_deref(),
        recheck,
    )
    .await
}

async fn settle_property_action(
    pool: &SqlitePool,
    expected: AdmittedPropertyAction,
    owner: RoutineExecutionOwner,
    phase: &str,
    observed_at: DateTime<Utc>,
    status: RoutineRunTerminalStatus,
    reason: Option<RoutineRunReasonCode>,
    detail: Option<&str>,
    marked: Option<&MarkedPropertyIdentity>,
    recheck: impl AsyncFnOnce() -> Result<(), RoutineStoreError>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck().await?;
    let Some(current) = read_property_action_on(
        &mut transaction,
        &expected.record.routine_run_id,
        owner,
        phase,
    )
    .await?
    .filter(|current| current.same_as(&expected)) else {
        return Ok(RoutineRunChangeResult::InvalidTransition);
    };
    if let Some(identity) = marked {
        let Some(journal) =
            journal_by_run(&mut transaction, &current.record.routine_run_id).await?
        else {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        };
        if !identity
            .expect(&expected)
            .matches(&mut transaction, &journal, &current.record)
            .await?
        {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        }
    }
    let result = operational::apply_run_change(
        &mut transaction,
        &current.record,
        observed_at,
        RoutineRunChange::Settle {
            status,
            reason,
            detail,
            refusal: None,
        },
        false,
    )
    .await?;
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    if let Some(identity) = marked
        && result == RoutineRunChangeResult::Applied
    {
        // Confirm the exact row and event outcome while still in the actual
        // settlement writer. The ordinary Applied value alone is not a
        // discovery clearance receipt (e.g. a refused/ignored SQL write).
        let settled = operational::run_by_id(&mut transaction, &current.record.routine_run_id)
            .await?
            .ok_or_else(|| invalid("missing settled marked property row"))?;
        let journal = journal_by_run(&mut transaction, &settled.routine_run_id)
            .await?
            .ok_or_else(|| invalid("missing settled marked property journal"))?;
        let queue_state = if status == RoutineRunTerminalStatus::Done {
            "completed"
        } else {
            "failed"
        };
        let snapshot = property_snapshot_on(
            &mut transaction,
            &journal,
            &settled,
            owner,
            phase,
            queue_state,
        )
        .await?
        .ok_or_else(|| invalid("missing settled marked property event"))?;
        let mut immutable = settled.clone();
        immutable.terminal_status = expected.record.terminal_status;
        immutable.terminal_reason = expected.record.terminal_reason.clone();
        immutable.reason_code = expected.record.reason_code.clone();
        immutable.terminal_observed_at = expected.record.terminal_observed_at.clone();
        immutable.updated_at = expected.record.updated_at.clone();
        immutable.session_status = expected.record.session_status.clone();
        if settled.terminal_status != Some(status)
            || settled.terminal_observed_at.as_deref()
                != Some(operational::timestamp(observed_at).as_str())
            || !definitive_property_settlement(&mut transaction, &settled).await?
            || !identity
                .settled_matches(&expected, &mut transaction, &journal, &immutable)
                .await?
            || snapshot.queue_key != expected.queue_key
            || snapshot.event_key != expected.event_key
            || snapshot.payload_json != expected.payload_json
        {
            return Err(invalid("marked property settlement not confirmed"));
        }
    }
    transaction.commit().await?;
    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomaticRecoveryResult {
    FailedBeforeAction,
    AlreadySettled,
    /// A committed permit may have started work, or a witnessed property
    /// owner needs its own exact startup proof even before permission.
    /// The ordinary ended-owner recovery cannot settle either case.
    RequiresExecutionEvidence,
    NotOwned,
}

pub async fn recover_automatic_before_action(
    pool: &SqlitePool,
    run_id: &str,
    ended: EndedRoutineOwner,
    observed_at: DateTime<Utc>,
) -> Result<AutomaticRecoveryResult, RoutineStoreError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some(row) = journal_by_run(&mut transaction, run_id).await? else {
        return Ok(AutomaticRecoveryResult::NotOwned);
    };
    let Some(record) = operational::run_by_id(&mut transaction, run_id).await? else {
        return Err(invalid("automatic admission lacks its run"));
    };
    row.verify_run(&record)?;
    if record
        .admission
        .as_ref()
        .is_none_or(|metadata| metadata.runtime != ended.owner)
    {
        return Ok(AutomaticRecoveryResult::NotOwned);
    }
    if record.terminal_status.is_some() {
        return Ok(AutomaticRecoveryResult::AlreadySettled);
    }
    if row.phase != "admitted"
        || record
            .admission
            .as_ref()
            .is_some_and(|admission| admission.property_owner_boot_witness.is_some())
    {
        return Ok(AutomaticRecoveryResult::RequiresExecutionEvidence);
    }
    settle_before_action(&mut transaction, &record, observed_at).await?;
    transaction.commit().await?;
    Ok(AutomaticRecoveryResult::FailedBeforeAction)
}

/// Reconcile the exact snapshot read under exclusive project ownership.
/// A changed row requires new evidence. A committed result always wins.
pub(super) async fn reconcile_attempt(
    pool: &SqlitePool,
    expected: &RoutineRunRecord,
    interruption: super::lifecycle::Interruption,
    observed_at: DateTime<Utc>,
    recheck: impl Fn() -> Result<(), RoutineStoreError>,
) -> Result<RoutineRunRecord, RoutineStoreError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck()?;
    let id = &expected.routine_run_id;
    let record = operational::run_by_id(&mut tx, id)
        .await?
        .ok_or_else(|| invalid("accepted Routine attempt missing"))?;
    let admission = record
        .admission
        .as_ref()
        .ok_or_else(|| invalid("missing admission"))?;
    if record.admission != expected.admission
        || record.routine_id != expected.routine_id
        || record.operation_key != expected.operation_key
        || record.launch_id != expected.launch_id
    {
        return Err(invalid("Routine attempt identity changed"));
    }
    if record.terminal_status.is_some() {
        return Ok(record);
    }
    if record != *expected {
        return Err(invalid("Routine execution changed during recovery"));
    }

    let permitted = recovery_action_permitted(&mut tx, &record).await?;
    if !permitted {
        let journal = journal_by_run(&mut tx, id)
            .await?
            .ok_or_else(|| invalid("missing automatic permission journal"))?;
        journal.verify_run(&record)?;
        if journal.phase != "admitted"
            || record.first_prompt_at.is_some()
            || matches!(admission.trigger, RoutineExecutionTrigger::Manual)
        {
            return Err(invalid("inconsistent automatic permission"));
        }
        settle_before_action(&mut tx, &record, observed_at).await?;
    } else {
        let result = operational::apply_run_change(
            &mut tx,
            &record,
            observed_at,
            RoutineRunChange::Settle {
                status: RoutineRunTerminalStatus::Interrupted,
                reason: Some(interruption.reason()),
                detail: None,
                refusal: None,
            },
            false,
        )
        .await?;
        if result != RoutineRunChangeResult::Applied {
            return Err(invalid("Routine interruption refused"));
        }
    }
    let settled = operational::run_by_id(&mut tx, id)
        .await?
        .ok_or_else(|| invalid("Routine settlement missing"))?;
    let (status, reason) = if permitted {
        (RoutineRunTerminalStatus::Interrupted, interruption.reason())
    } else {
        (
            RoutineRunTerminalStatus::Failed,
            RoutineRunReasonCode::DispatchFailed,
        )
    };
    let mut confirmed = record;
    confirmed.session_status = None;
    confirmed.terminal_status = Some(status);
    confirmed.reason_code = Some(reason);
    confirmed.terminal_reason = (!permitted).then(|| BEFORE_ACTION_FAILURE_DETAIL.to_owned());
    confirmed.updated_at = operational::timestamp(observed_at);
    confirmed.terminal_observed_at = Some(confirmed.updated_at.clone());
    if settled != confirmed {
        return Err(invalid("Routine settlement changed during recovery"));
    }
    if let Some(row) = journal_by_run(&mut tx, id).await?
        && row.event_queue_key.is_some()
        && admitted_event_state(&mut tx, &row, id).await?.as_deref() != Some("failed")
    {
        return Err(invalid("Routine event settlement missing"));
    }
    recheck()?;
    tx.commit().await?;
    Ok(settled)
}

const BEFORE_ACTION_FAILURE_DETAIL: &str =
    "execution owner ended before admitting the automatic action";

async fn settle_before_action(
    connection: &mut SqliteConnection,
    record: &RoutineRunRecord,
    observed_at: DateTime<Utc>,
) -> Result<(), RoutineStoreError> {
    let result = operational::apply_run_change(
        connection,
        record,
        observed_at,
        RoutineRunChange::Settle {
            status: RoutineRunTerminalStatus::Failed,
            reason: Some(RoutineRunReasonCode::DispatchFailed),
            detail: Some(BEFORE_ACTION_FAILURE_DETAIL),
            refusal: None,
        },
        false,
    )
    .await?;
    if result != RoutineRunChangeResult::Applied {
        return Err(invalid(
            "automatic failure-before-action settlement refused",
        ));
    }
    Ok(())
}

/// Recovery of potentially started work must not treat an absent automatic
/// journal as action permission. An admitted automatic run without permission
/// keeps the separate failure-before-action recovery path.
pub(super) async fn recovery_action_permitted(
    connection: &mut SqliteConnection,
    record: &RoutineRunRecord,
) -> Result<bool, RoutineStoreError> {
    let Some(metadata) = record.admission.as_ref() else {
        return Ok(false);
    };
    match (
        &metadata.trigger,
        &metadata.initiator,
        journal_by_run(connection, &record.routine_run_id).await?,
    ) {
        (RoutineExecutionTrigger::Manual, RoutineRunInitiator::Explicit { .. }, None) => Ok(true),
        (
            RoutineExecutionTrigger::Schedule { .. } | RoutineExecutionTrigger::Event { .. },
            RoutineRunInitiator::Automatic { .. },
            Some(row),
        ) => {
            row.verify_run(record)?;
            if row.phase != "action_permitted" {
                return Ok(false);
            }
            // A verified normal terminal outcome completes the queue
            // transition even while its execution scope remains fenced.
            // The later release must still read its exact permitted journal.
            let expected_event_state = match record.terminal_status {
                None => "active",
                Some(RoutineRunTerminalStatus::Done) => "completed",
                Some(_) => "failed",
            };
            if row.event_queue_key.is_some()
                && admitted_event_state(connection, &row, &record.routine_run_id)
                    .await?
                    .as_deref()
                    != Some(expected_event_state)
            {
                return Err(invalid("automatic run lost its admitted event"));
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub(super) async fn allows_run_change(
    connection: &mut SqliteConnection,
    record: &RoutineRunRecord,
    change: &RoutineRunChange<'_>,
) -> Result<bool, RoutineStoreError> {
    let Some(row) = journal_by_run(connection, &record.routine_run_id).await? else {
        return Ok(true);
    };
    row.verify_run(record)?;
    if row.phase == "action_permitted" || record.terminal_status.is_some() {
        return Ok(true);
    }
    // No prompt/session/actual outcome can be recorded before action
    // permission. An admitted refusal and explicit stop are still possible.
    Ok(matches!(
        change,
        RoutineRunChange::Settle {
            status: RoutineRunTerminalStatus::Failed,
            reason: Some(
                RoutineRunReasonCode::LaunchRefused { .. }
                    | RoutineRunReasonCode::DispatchBlocked { .. }
                    | RoutineRunReasonCode::DispatchFailed
            ),
            ..
        } | RoutineRunChange::Settle {
            status: RoutineRunTerminalStatus::Stopped,
            ..
        }
    ))
}

async fn admitted_event_state(
    connection: &mut SqliteConnection,
    row: &JournalRow,
    id: &str,
) -> Result<Option<String>, RoutineStoreError> {
    Ok(sqlx::query_scalar::<_, String>(
        "SELECT state FROM routine_event_queue WHERE queue_key = ? AND owner_path = ? AND routine_id = ? AND json_extract(payload_json, '$.executionRunId') = ?",
    ).bind(row.event_queue_key.as_deref()).bind(&row.owner_path).bind(&row.routine_id).bind(id)
        .fetch_optional(connection).await?)
}

pub(super) async fn finish_admitted_event(
    connection: &mut SqliteConnection,
    id: &str,
    status: RoutineRunTerminalStatus,
) -> Result<(), RoutineStoreError> {
    let Some(row) = journal_by_run(connection, id).await? else {
        return Ok(());
    };
    let Some(queue_key) = row.event_queue_key.as_ref() else {
        return Ok(());
    };
    let existing = admitted_event_state(connection, &row, id).await?;
    match existing.as_deref() {
        Some("active") => {
            operational::finish_event_on(
                connection,
                queue_key,
                if status == RoutineRunTerminalStatus::Done {
                    "completed"
                } else {
                    "failed"
                },
            )
            .await?
        }
        Some("completed" | "failed") => {}
        _ => return Err(invalid("automatic run lost its admitted event")),
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) mod property_recovery;

#[cfg(test)]
#[path = "automatic_admission_tests.rs"]
mod tests;
