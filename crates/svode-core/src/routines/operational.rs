use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use sqlx::{Row, Sqlite, SqliteConnection, SqlitePool, Transaction};
use uuid::Uuid;

use super::RoutineStoreError;
use super::boot_witness::{LocalBootObservation, RoutineBootScope, RoutinePhysicalBootBinding};
use super::model::{
    RoutineAction, RoutineActionType, RoutineCatalogSnapshot, RoutineDefinition,
    RoutineExecutionAgent, RoutineExecutionOwner, RoutineExecutionTrigger, RoutineHistoryCursor,
    RoutineHistoryEntry, RoutineHistoryLatest, RoutineHistoryPage, RoutineHistorySession,
    RoutineHistorySource, RoutineLaunchRefusal, RoutineOwnerDescriptor, RoutineOwnerKind,
    RoutineRunAdmission, RoutineRunInitiator, RoutineRunLaunch, RoutineRunLiveState,
    RoutineRunReasonCode, RoutineRunRecord, RoutineRunRow, RoutineRunTerminalStatus,
    RoutineSkipReason, RoutineSkipRecord, RoutineTrigger,
};

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub mod clearance_pending;

pub struct DefinitionRow {
    pub routine_id: String,
    pub fingerprint: String,
    pub row_json: String,
}

pub async fn replace_owner_snapshot(
    pool: &SqlitePool,
    owner_path: &str,
    is_collection: bool,
    refreshed_at: &str,
    rows: &[DefinitionRow],
) -> Result<(), sqlx::Error> {
    let mut transaction = pool.begin().await?;
    replace_owner_snapshot_on(
        &mut transaction,
        owner_path,
        is_collection,
        refreshed_at,
        rows,
    )
    .await?;
    transaction.commit().await?;
    Ok(())
}

async fn replace_owner_snapshot_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
    is_collection: bool,
    refreshed_at: &str,
    rows: &[DefinitionRow],
) -> Result<(), sqlx::Error> {
    if is_collection {
        sqlx::query("INSERT OR IGNORE INTO routine_owner_roots (owner_path) VALUES (?)")
            .bind(owner_path)
            .execute(&mut *connection)
            .await?;
    }
    sqlx::query("DELETE FROM routine_definitions WHERE owner_path = ?")
        .bind(owner_path)
        .execute(&mut *connection)
        .await?;
    for row in rows {
        sqlx::query(
            r#"INSERT INTO routine_definitions (
                owner_path, routine_id, fingerprint, row_json, refreshed_at
            ) VALUES (?, ?, ?, ?, ?)"#,
        )
        .bind(owner_path)
        .bind(&row.routine_id)
        .bind(&row.fingerprint)
        .bind(&row.row_json)
        .bind(refreshed_at)
        .execute(&mut *connection)
        .await?;
    }
    Ok(())
}

/// Replace the cached definition rows of one owner with the rows of a freshly
/// read catalog snapshot. Rows without a portable identity stay uncached.
pub async fn replace_catalog_snapshot(
    pool: &SqlitePool,
    snapshot: &RoutineCatalogSnapshot,
) -> Result<(), RoutineStoreError> {
    replace_catalog_snapshot_with_source(pool, snapshot, None).await
}

pub(super) async fn replace_catalog_snapshot_with_source(
    pool: &SqlitePool,
    snapshot: &RoutineCatalogSnapshot,
    store: Option<&super::store_state::CurrentShortRoutineStore<'_>>,
) -> Result<(), RoutineStoreError> {
    let rows = snapshot
        .routines
        .iter()
        .filter_map(|item| {
            item.routine_id.as_ref().map(|routine_id| {
                Ok(DefinitionRow {
                    routine_id: routine_id.clone(),
                    fingerprint: item.execution_fingerprint.clone(),
                    row_json: serde_json::to_string(item)?,
                })
            })
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()
        .map_err(|error| RoutineStoreError::General(error.to_string()))?;
    if let Some(store) = store {
        let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
        store.recheck().await?;
        replace_owner_snapshot_on(
            &mut transaction,
            &snapshot.owner.owner_path,
            snapshot.owner.kind == RoutineOwnerKind::Collection,
            &snapshot.refreshed_at,
            &rows,
        )
        .await?;
        store.recheck().await?;
        transaction.commit().await?;
    } else {
        replace_owner_snapshot(
            pool,
            &snapshot.owner.owner_path,
            snapshot.owner.kind == RoutineOwnerKind::Collection,
            &snapshot.refreshed_at,
            &rows,
        )
        .await?;
    }
    Ok(())
}

pub async fn read_owner_rows_json(
    pool: &SqlitePool,
    owner_path: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>(
        "SELECT row_json FROM routine_definitions WHERE owner_path = ? ORDER BY routine_id",
    )
    .bind(owner_path)
    .fetch_all(pool)
    .await
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct RoutineScheduleState {
    pub definition_fingerprint: String,
    pub checkpoint_at: String,
    pub next_run_at: String,
}

/// Historical v1 stores may have no skip projection yet. Read without
/// creating storage; absence is not history fabricated from a checkpoint.
pub async fn latest_confirmed_skip(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RoutineSkipRecord>, RoutineStoreError> {
    let mut transaction = pool.begin().await?;
    latest_confirmed_skip_on(&mut transaction, owner_path, routine_id).await
}

async fn latest_confirmed_skip_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RoutineSkipRecord>, RoutineStoreError> {
    let present: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'routine_latest_skip')",
    )
    .fetch_one(&mut *connection)
    .await?;
    if present == 0 {
        return Ok(None);
    }
    let row = sqlx::query("SELECT nominal_at, reason FROM routine_latest_skip WHERE owner_path = ? AND routine_id = ?")
        .bind(owner_path)
        .bind(routine_id)
        .fetch_optional(&mut *connection)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let nominal_at: String = row.try_get("nominal_at")?;
    let reason = match row.try_get::<String, _>("reason")?.as_str() {
        "missed_schedule_policy" => RoutineSkipReason::MissedSchedulePolicy,
        "coalesced_schedule" => RoutineSkipReason::CoalescedSchedule,
        "active_run_overlap" => RoutineSkipReason::ActiveRunOverlap,
        "invalid_pending_event" => RoutineSkipReason::InvalidPendingEvent,
        _ => {
            return Err(RoutineStoreError::General(
                "invalid recorded skip reason".into(),
            ));
        }
    };
    let skip = RoutineSkipRecord { nominal_at, reason };
    skip_time(&skip)?;
    Ok(Some(skip))
}

pub(super) fn skip_time(skip: &RoutineSkipRecord) -> Result<DateTime<Utc>, RoutineStoreError> {
    let time = skip
        .nominal_at
        .parse::<DateTime<Utc>>()
        .map_err(|_| RoutineStoreError::General("invalid skip timestamp".into()))?;
    if RoutineSkipRecord::new(time, skip.reason).nominal_at != skip.nominal_at {
        return Err(RoutineStoreError::General(
            "noncanonical skip timestamp".into(),
        ));
    }
    Ok(time)
}

/// The caller owns the existing checkpoint/queue writer transaction. An
/// older or repeated nominal occurrence cannot replace the latest result.
async fn record_skip_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
    skip: &RoutineSkipRecord,
) -> Result<(), RoutineStoreError> {
    skip_time(skip)?;
    sqlx::query(super::storage::LATEST_SKIP_DDL)
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        r#"INSERT INTO routine_latest_skip (owner_path, routine_id, nominal_at, reason)
        VALUES (?, ?, ?, ?)
        ON CONFLICT (owner_path, routine_id) DO UPDATE SET
            nominal_at = excluded.nominal_at, reason = excluded.reason
        WHERE excluded.nominal_at > routine_latest_skip.nominal_at"#,
    )
    .bind(owner_path)
    .bind(routine_id)
    .bind(&skip.nominal_at)
    .bind(skip.reason.as_str())
    .execute(connection)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRoutineClaim {
    pub run_key: String,
    pub claimed_by: String,
    pub claimed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueuedRoutineEvent {
    pub queue_key: String,
    pub event_key: String,
    pub owner_path: String,
    pub routine_id: String,
    pub definition_fingerprint: String,
    pub payload_json: String,
}

pub async fn next_pending_event(
    pool: &SqlitePool,
    owner_path: &str,
) -> Result<Option<QueuedRoutineEvent>, sqlx::Error> {
    next_pending_event_on(&mut *pool.acquire().await?, owner_path).await
}

pub(super) async fn next_pending_event_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
) -> Result<Option<QueuedRoutineEvent>, sqlx::Error> {
    let row = sqlx::query(
        r#"SELECT queue_key, event_key, owner_path, routine_id,
                  definition_fingerprint, payload_json
           FROM routine_event_queue
           WHERE owner_path = ? AND state = 'pending'
             AND NOT EXISTS (
               SELECT 1 FROM routine_event_queue active
               WHERE active.owner_path = routine_event_queue.owner_path
                 AND active.routine_id = routine_event_queue.routine_id
                 AND active.state = 'active'
             )
           ORDER BY observed_at, queue_key LIMIT 1"#,
    )
    .bind(owner_path)
    .fetch_optional(connection)
    .await?;
    row.map(|row| {
        Ok(QueuedRoutineEvent {
            queue_key: row.try_get("queue_key")?,
            event_key: row.try_get("event_key")?,
            owner_path: row.try_get("owner_path")?,
            routine_id: row.try_get("routine_id")?,
            definition_fingerprint: row.try_get("definition_fingerprint")?,
            payload_json: row.try_get("payload_json")?,
        })
    })
    .transpose()
}

pub async fn activate_event(
    pool: &SqlitePool,
    queue_key: &str,
    execution_run_id: &str,
) -> Result<bool, sqlx::Error> {
    activate_event_on(&mut *pool.acquire().await?, queue_key, execution_run_id).await
}

pub(super) async fn activate_event_on(
    connection: &mut SqliteConnection,
    queue_key: &str,
    execution_run_id: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE routine_event_queue SET state = 'active', payload_json = json_set(payload_json, '$.executionRunId', ?) WHERE queue_key = ? AND state = 'pending'",
    )
    .bind(execution_run_id)
    .bind(queue_key)
    .execute(connection)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn finish_event(
    pool: &SqlitePool,
    queue_key: &str,
    state: &str,
) -> Result<(), sqlx::Error> {
    finish_event_on(&mut *pool.acquire().await?, queue_key, state).await
}

pub(super) async fn finish_event_on(
    connection: &mut SqliteConnection,
    queue_key: &str,
    state: &str,
) -> Result<(), sqlx::Error> {
    debug_assert!(matches!(state, "completed" | "failed" | "pending"));
    sqlx::query("UPDATE routine_event_queue SET state = ? WHERE queue_key = ?")
        .bind(state)
        .bind(queue_key)
        .execute(connection)
        .await?;
    Ok(())
}

pub async fn schedule_state(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RoutineScheduleState>, sqlx::Error> {
    schedule_state_on(&mut *pool.acquire().await?, owner_path, routine_id).await
}

pub(super) async fn schedule_state_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RoutineScheduleState>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT definition_fingerprint, checkpoint_at, next_run_at FROM routine_schedule_state WHERE owner_path = ? AND routine_id = ?",
    )
    .bind(owner_path)
    .bind(routine_id)
    .fetch_optional(connection)
    .await?;
    row.map(|row| {
        Ok(RoutineScheduleState {
            definition_fingerprint: row.try_get("definition_fingerprint")?,
            checkpoint_at: row.try_get("checkpoint_at")?,
            next_run_at: row.try_get("next_run_at")?,
        })
    })
    .transpose()
}

pub async fn write_schedule_state(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
    definition_fingerprint: &str,
    checkpoint_at: &str,
    next_run_at: &str,
) -> Result<(), sqlx::Error> {
    write_schedule_state_on(
        &mut *pool.acquire().await?,
        owner_path,
        routine_id,
        definition_fingerprint,
        checkpoint_at,
        next_run_at,
    )
    .await
}

pub(super) async fn write_schedule_state_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
    definition_fingerprint: &str,
    checkpoint_at: &str,
    next_run_at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        INSERT INTO routine_schedule_state (
            owner_path, routine_id, definition_fingerprint, checkpoint_at, next_run_at
        ) VALUES (?, ?, ?, ?, ?)
        ON CONFLICT(owner_path, routine_id) DO UPDATE SET
            definition_fingerprint = excluded.definition_fingerprint,
            checkpoint_at = excluded.checkpoint_at,
            next_run_at = excluded.next_run_at
        "#,
    )
    .bind(owner_path)
    .bind(routine_id)
    .bind(definition_fingerprint)
    .bind(checkpoint_at)
    .bind(next_run_at)
    .execute(connection)
    .await?;
    Ok(())
}

/// The shared schedule writer for confirmed maintenance and admission.
pub(super) async fn write_schedule_transition_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
    expected: Option<&RoutineScheduleState>,
    next: &RoutineScheduleState,
    skip: Option<&RoutineSkipRecord>,
) -> Result<(), RoutineStoreError> {
    if let Some(skip) = skip {
        let invalid = || RoutineStoreError::General("skip is outside schedule transition".into());
        let expected = expected.ok_or_else(invalid)?;
        let previous = expected
            .checkpoint_at
            .parse::<DateTime<Utc>>()
            .map_err(|_| invalid())?;
        let checkpoint = next
            .checkpoint_at
            .parse::<DateTime<Utc>>()
            .map_err(|_| invalid())?;
        let skipped_at = skip_time(skip)?;
        if expected.definition_fingerprint != next.definition_fingerprint
            || skipped_at <= previous
            || skipped_at > checkpoint
            || skip.reason == RoutineSkipReason::InvalidPendingEvent
        {
            return Err(RoutineStoreError::General(
                "skip is outside schedule transition".into(),
            ));
        }
    }
    write_schedule_state_on(
        connection,
        owner_path,
        routine_id,
        &next.definition_fingerprint,
        &next.checkpoint_at,
        &next.next_run_at,
    )
    .await?;
    if let Some(skip) = skip {
        record_skip_on(connection, owner_path, routine_id, skip).await?;
    }
    Ok(())
}

/// The retained embedded scheduler uses the same transition until cutover.
pub async fn compare_schedule_with_skip(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
    expected: &RoutineScheduleState,
    next: &RoutineScheduleState,
    skip: &RoutineSkipRecord,
) -> Result<bool, RoutineStoreError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    if schedule_state_on(&mut transaction, owner_path, routine_id)
        .await?
        .as_ref()
        != Some(expected)
    {
        transaction.rollback().await?;
        return Ok(false);
    }
    write_schedule_transition_on(
        &mut transaction,
        owner_path,
        routine_id,
        Some(expected),
        next,
        Some(skip),
    )
    .await?;
    transaction.commit().await?;
    Ok(true)
}

/// Retire only a still pending, unaccepted exact head. Its durable queue
/// observation (not the time of this tick) is the skipped trigger time.
pub(super) async fn retire_invalid_scheduler_event_on(
    connection: &mut SqliteConnection,
    event: &QueuedRoutineEvent,
) -> Result<bool, RoutineStoreError> {
    if next_pending_event_on(connection, &event.owner_path)
        .await?
        .as_ref()
        != Some(event)
        || super::automatic_admission::has_pending_intent(
            connection,
            &event.owner_path,
            &event.routine_id,
        )
        .await?
        || blocking_run(connection, &event.owner_path, &event.routine_id)
            .await?
            .is_some()
    {
        return Ok(false);
    }
    let observed_at: String = sqlx::query_scalar(
        "SELECT observed_at FROM routine_event_queue WHERE queue_key = ? AND state = 'pending'",
    )
    .bind(&event.queue_key)
    .fetch_one(&mut *connection)
    .await?;
    let nominal_at = observed_at
        .parse::<DateTime<Utc>>()
        .map_err(|_| RoutineStoreError::General("invalid event observation timestamp".into()))?;
    finish_event_on(connection, &event.queue_key, "failed").await?;
    record_skip_on(
        connection,
        &event.owner_path,
        &event.routine_id,
        &RoutineSkipRecord::new(nominal_at, RoutineSkipReason::InvalidPendingEvent),
    )
    .await?;
    Ok(true)
}

pub async fn retire_invalid_scheduler_event(
    pool: &SqlitePool,
    event: &QueuedRoutineEvent,
) -> Result<bool, RoutineStoreError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !retire_invalid_scheduler_event_on(&mut transaction, event).await? {
        transaction.rollback().await?;
        return Ok(false);
    }
    transaction.commit().await?;
    Ok(true)
}

pub async fn claim_local_run(
    pool: &SqlitePool,
    run_key: &str,
    routine_id: &str,
    leased_at: &str,
    expires_at: &str,
) -> Result<bool, sqlx::Error> {
    claim_local_run_on(
        &mut *pool.acquire().await?,
        run_key,
        routine_id,
        leased_at,
        expires_at,
    )
    .await
}

pub(super) async fn claim_local_run_on(
    connection: &mut SqliteConnection,
    run_key: &str,
    routine_id: &str,
    leased_at: &str,
    expires_at: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "INSERT OR IGNORE INTO routine_automatic_leases (run_key, routine_id, leased_at, expires_at) VALUES (?, ?, ?, ?)",
    )
    .bind(run_key)
    .bind(routine_id)
    .bind(leased_at)
    .bind(expires_at)
    .execute(connection)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub async fn record_remote_claim(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
    run_key: &str,
    definition_fingerprint: &str,
    claimed_by: &str,
    claimed_at: &str,
) -> Result<(), sqlx::Error> {
    record_remote_claim_on(
        &mut *pool.acquire().await?,
        owner_path,
        routine_id,
        run_key,
        definition_fingerprint,
        claimed_by,
        claimed_at,
    )
    .await
}

pub(super) async fn record_remote_claim_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
    run_key: &str,
    definition_fingerprint: &str,
    claimed_by: &str,
    claimed_at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        INSERT OR REPLACE INTO routine_remote_claims (
            run_key, owner_path, routine_id, definition_fingerprint, claimed_by, claimed_at
        ) VALUES (?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(run_key)
    .bind(owner_path)
    .bind(routine_id)
    .bind(definition_fingerprint)
    .bind(claimed_by)
    .bind(claimed_at)
    .execute(connection)
    .await?;
    Ok(())
}

pub async fn latest_remote_claim(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RemoteRoutineClaim>, sqlx::Error> {
    latest_remote_claim_on(&mut *pool.acquire().await?, owner_path, routine_id).await
}

async fn latest_remote_claim_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RemoteRoutineClaim>, sqlx::Error> {
    let row = sqlx::query(
        r#"
        SELECT run_key, claimed_by, claimed_at
        FROM routine_remote_claims
        WHERE owner_path = ? AND routine_id = ?
        ORDER BY claimed_at DESC, run_key DESC
        LIMIT 1
        "#,
    )
    .bind(owner_path)
    .bind(routine_id)
    .fetch_optional(connection)
    .await?;
    row.map(|row| {
        Ok(RemoteRoutineClaim {
            run_key: row.try_get("run_key")?,
            claimed_by: row.try_get("claimed_by")?,
            claimed_at: row.try_get("claimed_at")?,
        })
    })
    .transpose()
}

#[derive(Debug, Clone)]
pub struct NewRoutineRun<'a> {
    pub routine_run_id: &'a str,
    pub routine_id: &'a str,
    pub owner_path: &'a str,
    pub trigger_type: &'a str,
    pub definition_fingerprint: &'a str,
    pub definition_json: &'a str,
    pub launch_id: &'a str,
    pub source: &'a str,
    pub source_session_id: Option<&'a str>,
    pub agent_session_id: &'a str,
    pub created_at: &'a str,
    pub launch: &'a RoutineRunLaunch,
}

pub async fn create_run(pool: &SqlitePool, run: NewRoutineRun<'_>) -> Result<(), sqlx::Error> {
    insert_run(&mut *pool.acquire().await?, run, None).await
}

struct AdmissionColumns {
    metadata: String,
    operation_key: Option<String>,
}

async fn insert_run(
    connection: &mut SqliteConnection,
    run: NewRoutineRun<'_>,
    admission: Option<AdmissionColumns>,
) -> Result<(), sqlx::Error> {
    let (reason, detail) = match run.launch {
        RoutineRunLaunch::Acp | RoutineRunLaunch::Runtime => (None, None),
        RoutineRunLaunch::Terminal { reason, detail } => {
            (reason.map(|reason| reason.as_str()), detail.as_deref())
        }
    };
    let session_status = admission
        .as_ref()
        .map(|_| RoutineRunLiveState::Running.as_str());
    let (metadata, key) = admission.map_or((None, None), |columns| {
        (Some(columns.metadata), columns.operation_key)
    });
    sqlx::query(
        r#"
        INSERT INTO routine_runs (
            routine_run_id, routine_id, owner_path, trigger_type,
            definition_fingerprint, definition_json, launch_id, source,
            source_session_id, agent_session_id, created_at, updated_at,
            launch_transport, terminal_choice, terminal_choice_detail,
            admission_json, operation_key, session_status
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(run.routine_run_id)
    .bind(run.routine_id)
    .bind(run.owner_path)
    .bind(run.trigger_type)
    .bind(run.definition_fingerprint)
    .bind(run.definition_json)
    .bind(run.launch_id)
    .bind(run.source)
    .bind(run.source_session_id)
    .bind(run.agent_session_id)
    .bind(run.created_at)
    .bind(run.created_at)
    .bind(run.launch.transport())
    .bind(reason)
    .bind(detail)
    .bind(metadata)
    .bind(key)
    .bind(session_status)
    .execute(connection)
    .await?;
    Ok(())
}

/// The definition and the caller have been checked by the execution owner.
/// There is no action or process launch until the admission transaction commits.
#[derive(Clone)]
pub struct NewAdmittedRoutineRun<'a> {
    pub routine_run_id: &'a str,
    pub routine_id: &'a str,
    pub definition_fingerprint: &'a str,
    pub definition: &'a RoutineDefinition,
    pub admission: &'a RoutineRunAdmission,
    pub operation_key: Option<Uuid>,
    pub launch_id: Option<&'a str>,
    pub accepted_at: DateTime<Utc>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RoutineRunAdmitResult {
    Admitted(RoutineRunRecord),
    Existing(RoutineRunRecord),
    /// Existing admission without a terminal outcome; not proof of live work.
    Unsettled(RoutineRunRecord),
    /// Confirmed terminal outcome with no positive release of its scope.
    Fenced(RoutineRunRecord),
    ConfirmationRequired(String),
    StaleConfirmation,
    KeyMismatch,
}

pub(super) fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn encode_json(value: &impl serde::Serialize) -> Result<String, RoutineStoreError> {
    serde_json::to_string(value).map_err(|error| RoutineStoreError::General(error.to_string()))
}

fn valid_manual_request(admission: &RoutineRunAdmission, operation_key: Option<Uuid>) -> bool {
    admission.manual_request.as_ref().is_none_or(|request| {
        matches!(admission.trigger, RoutineExecutionTrigger::Manual)
            && matches!(admission.initiator, RoutineRunInitiator::Explicit { .. })
            && operation_key.is_some_and(|key| !key.is_nil())
            && request
                .expected_fingerprint
                .as_ref()
                .is_none_or(|fingerprint| {
                    !fingerprint.is_empty() && fingerprint.trim() == fingerprint
                })
    })
}

/// The same pure admission validation used inside the atomic store
/// transaction. Prepared discovery may check it before recording an
/// intended admission, but that check does not grant dispatch permission.
pub fn validate_admission(run: &NewAdmittedRoutineRun<'_>) -> Result<(), RoutineStoreError> {
    let metadata = run.admission;
    let valid_owner = !metadata.owner.space_id.is_empty()
        && !metadata.owner.owner_path.is_empty()
        && (metadata.owner.kind == RoutineOwnerKind::Collection)
            == (metadata.owner.owner_path != ".");
    let valid_identity = !metadata.project_id.is_empty()
        && !metadata.runtime.machine_id.is_nil()
        && !metadata.runtime.instance_id.is_nil()
        && !metadata.initiator.participant_id().is_nil();
    let valid_trigger = match (
        &metadata.trigger,
        &metadata.initiator,
        &run.definition.trigger,
    ) {
        (
            RoutineExecutionTrigger::Manual,
            RoutineRunInitiator::Explicit { caller },
            RoutineTrigger::Manual | RoutineTrigger::Schedule { .. },
        ) => !caller.device_id.is_nil() && run.operation_key.is_none_or(|key| !key.is_nil()),
        (
            RoutineExecutionTrigger::Schedule {
                nominal_civil_time,
                due_at,
            },
            RoutineRunInitiator::Automatic { .. },
            RoutineTrigger::Schedule { .. },
        ) => {
            run.operation_key.is_none()
                && NaiveDateTime::parse_from_str(
                    nominal_civil_time,
                    super::schedule::NOMINAL_FORMAT,
                )
                .is_ok()
                && DateTime::parse_from_rfc3339(due_at).is_ok()
        }
        (
            RoutineExecutionTrigger::Event { event, entry_path },
            RoutineRunInitiator::Automatic { .. },
            RoutineTrigger::Event { event: planned, .. },
        ) => run.operation_key.is_none() && event == planned && !entry_path.is_empty(),
        _ => false,
    };
    let valid_action = match (&run.definition.action, &metadata.executor) {
        (
            RoutineAction::RunAgent { executor },
            RoutineExecutionAgent::Agent { actor_id, agent },
        ) => {
            !actor_id.is_empty()
                && executor == actor_id
                && agent.as_ref().is_none_or(|id| !id.is_empty())
                && run.launch_id.is_some_and(|id| !id.is_empty())
        }
        (RoutineAction::UpdateProperties { .. }, RoutineExecutionAgent::Runtime) => {
            run.launch_id.is_none()
                && matches!(metadata.trigger, RoutineExecutionTrigger::Event { .. })
        }
        _ => false,
    };
    let valid_boot_witness = metadata.boot_witness.as_ref().is_none_or(|witness| {
        witness.matches(metadata, run.routine_id, run.routine_run_id, run.launch_id)
    });
    let valid_property_owner_boot =
        metadata
            .property_owner_boot_witness
            .as_ref()
            .is_none_or(|witness| {
                witness.matches_admission(metadata, run.routine_id, run.routine_run_id)
            });
    let valid_execution_scope = metadata.execution_scope_id.is_none_or(|id| {
        !id.is_nil() && matches!(metadata.executor, RoutineExecutionAgent::Agent { .. })
    });
    if !(valid_owner
        && valid_identity
        && valid_trigger
        && valid_manual_request(metadata, run.operation_key)
        && valid_action
        && valid_boot_witness
        && valid_property_owner_boot
        && valid_execution_scope)
        || run.routine_id.is_empty()
        || run.routine_run_id.is_empty()
        || run.definition_fingerprint.is_empty()
    {
        return Err(RoutineStoreError::General(
            "invalid admitted Routine run".into(),
        ));
    }
    Ok(())
}

pub async fn admit_run(
    pool: &SqlitePool,
    run: NewAdmittedRoutineRun<'_>,
) -> Result<RoutineRunAdmitResult, RoutineStoreError> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let result = admit_run_in_transaction(&mut transaction, run).await?;
    transaction.commit().await?;
    Ok(result)
}

/// Explicit prepared admission uses the very same atomic admission
/// owner. Only a definite returned non-admission, with the proposed *new*
/// run/launch absent and no matching automatic claim in this transaction,
/// can establish no-effect evidence. A failed commit returns no evidence.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn admit_marked_manual(
    pool: &SqlitePool,
    run: NewAdmittedRoutineRun<'_>,
    clearance: clearance_pending::TransactionClearance<'_>,
    recheck: impl FnOnce() -> Result<(), RoutineStoreError>,
) -> Result<
    (
        clearance_pending::MarkedWriteResult<RoutineRunAdmitResult>,
        bool,
    ),
    RoutineStoreError,
> {
    use clearance_pending::{ClearanceCheck, MarkedWriteResult, unknown_clearance};
    validate_admission(&run)?;
    let admission = run.admission;
    let run_id = run.routine_run_id;
    let routine_id = run.routine_id;
    let launch_id = run.launch_id;
    if !matches!(admission.trigger, RoutineExecutionTrigger::Manual)
        || !matches!(admission.initiator, RoutineRunInitiator::Explicit { .. })
        || !matches!(
            &admission.executor,
            RoutineExecutionAgent::Agent { agent: Some(_), .. }
        )
        || admission.boot_witness.is_none()
        || admission.execution_scope_id.is_none()
    {
        return Err(RoutineStoreError::General(
            "invalid prepared manual admission".into(),
        ));
    }
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck()?;
    let refusal = read_run_admission_refusal(&mut transaction, &run).await?;
    let barrier = clearance.read(&mut transaction).await?;
    let known = !matches!(barrier, ClearanceCheck::Unknown);
    let result = match (refusal, barrier) {
        (Some(refusal), _) => MarkedWriteResult::Ordinary(refusal),
        (None, ClearanceCheck::Pending(record)) => MarkedWriteResult::ClearancePending(record),
        (None, ClearanceCheck::Unknown) => return Err(unknown_clearance()),
        (None, ClearanceCheck::Clear) => {
            MarkedWriteResult::Ordinary(insert_admitted_run(&mut transaction, run).await?)
        }
    };
    let no_effect = known
        && !matches!(
            &result,
            MarkedWriteResult::Ordinary(RoutineRunAdmitResult::Admitted(_))
        )
        && marked_candidate_absent(
            &mut transaction,
            &admission.owner.owner_path,
            routine_id,
            run_id,
            launch_id,
        )
        .await?;
    transaction.commit().await?;
    Ok((result, no_effect))
}

/// Exact candidate absence in the actual concluded marked admission
/// transaction. Neither an absent run nor an absent marker suffices alone:
/// a prepared/CAS intent in the existing automatic journal also blocks.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn marked_candidate_absent(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
    run_id: &str,
    launch_id: Option<&str>,
) -> Result<bool, RoutineStoreError> {
    marked_candidate_absent_except_pending(
        connection, owner_path, routine_id, run_id, launch_id, None,
    )
    .await
}

/// Prior remote recovery has independently validated its own exact pending
/// journal. Use the existing absence/conflict owner for all other rows,
/// excluding only that one key before its checked recovery transaction.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn marked_candidate_absent_except_pending(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
    run_id: &str,
    launch_id: Option<&str>,
    exact_pending_key: Option<&str>,
) -> Result<bool, RoutineStoreError> {
    Ok(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM routine_runs WHERE routine_run_id = ? OR launch_id = ?)",
    )
    .bind(run_id)
    .bind(launch_id)
    .fetch_one(&mut *connection)
    .await?
        && !super::automatic_admission::conflicts_with_marked_no_effect(
            connection,
            owner_path,
            routine_id,
            run_id,
            launch_id,
            exact_pending_key,
        )
        .await?)
}

/// The caller may combine this admission with its local claim/checkpoint or
/// queue transition in the same write transaction. It must commit *all* of
/// that evidence before dispatch; dropping/rolling back the transaction
/// admits nothing. The unique indexes also protect independent connections.
pub async fn admit_run_in_transaction(
    transaction: &mut Transaction<'_, Sqlite>,
    run: NewAdmittedRoutineRun<'_>,
) -> Result<RoutineRunAdmitResult, RoutineStoreError> {
    if let Some(refusal) = read_run_admission_refusal(transaction, &run).await? {
        return Ok(refusal);
    }
    insert_admitted_run(transaction, run).await
}

async fn read_run_admission_refusal(
    transaction: &mut Transaction<'_, Sqlite>,
    run: &NewAdmittedRoutineRun<'_>,
) -> Result<Option<RoutineRunAdmitResult>, RoutineStoreError> {
    use RoutineRunAdmitResult::*;
    let owner_path = &run.admission.owner.owner_path;
    if let Some(key) = run.operation_key {
        if let Some(previous) =
            run_by_key(&mut *transaction, owner_path, run.routine_id, key).await?
        {
            if run.admission.manual_request.is_some() {
                validate_admission(run)?;
            }
            if previous
                .admission
                .as_ref()
                .is_some_and(|metadata| metadata.manual_request.is_some())
            {
                validate_inventory_admission(&previous)?;
            }
            let same_request = previous.admission.as_ref().is_some_and(|metadata| {
                metadata.project_id == run.admission.project_id
                    && metadata.owner == run.admission.owner
                    && metadata.runtime.machine_id == run.admission.runtime.machine_id
                    && metadata.initiator.participant_id()
                        == run.admission.initiator.participant_id()
                    && metadata.trigger == run.admission.trigger
                    && match (&metadata.manual_request, &run.admission.manual_request) {
                        (Some(original), Some(request)) => {
                            metadata.runtime.instance_id == run.admission.runtime.instance_id
                                && original == request
                        }
                        // Retain historical core callers' old comparison;
                        // bound requests never acquire authority from it.
                        (None, None) => {
                            previous.definition_fingerprint == run.definition_fingerprint
                        }
                        _ => false,
                    }
            });
            return Ok(Some(if same_request {
                Existing(previous)
            } else {
                KeyMismatch
            }));
        }
    }
    validate_admission(run)?;

    if super::automatic_admission::has_pending_intent(transaction, owner_path, run.routine_id)
        .await?
    {
        return Err(RoutineStoreError::General(
            "Routine has an unresolved automatic claim intent".into(),
        ));
    }
    let previous = blocking_run(transaction, owner_path, run.routine_id).await?;
    if let Some(previous) = previous {
        if previous.admission.as_ref().is_none_or(|metadata| {
            metadata.project_id != run.admission.project_id
                || metadata.owner != run.admission.owner
                || metadata.runtime.machine_id != run.admission.runtime.machine_id
        }) {
            return Err(RoutineStoreError::General(
                "blocking Routine run belongs to a different execution scope".into(),
            ));
        }
        return Ok(Some(if previous.terminal_status.is_some() {
            Fenced(previous)
        } else {
            Unsettled(previous)
        }));
    }

    if matches!(run.admission.trigger, RoutineExecutionTrigger::Manual) {
        // The last accepted local attempt is the predecessor. Remote claims
        // carry a timestamp only. Insertion order also disambiguates two
        // admissions within the same second and survives a clock rollback.
        let previous = sqlx::query(&format!(
            "SELECT {RUN_PROJECTION} FROM routine_runs WHERE owner_path = ? AND routine_id = ? AND admission_json IS NOT NULL ORDER BY rowid DESC LIMIT 1"
        ))
        .bind(owner_path)
        .bind(run.routine_id)
        .fetch_optional(&mut **transaction)
        .await?
        .map(routine_run_from_row)
        .transpose()?;
        let required = if let Some(record) = previous {
            validate_inventory_admission(&record)?;
            if record.admission.as_ref().is_none_or(|a| {
                a.project_id != run.admission.project_id
                    || a.owner != run.admission.owner
                    || a.runtime.machine_id != run.admission.runtime.machine_id
            }) {
                return Err(RoutineStoreError::General(
                    "Routine predecessor belongs to a different owner".into(),
                ));
            }
            matches!(
                record.run_state(super::lifecycle::ExecutionEvidence::Unverified),
                super::lifecycle::RunState::Finished {
                    confirm_manual: true,
                    ..
                }
            )
            .then_some(record.routine_run_id)
        } else {
            None
        };
        let confirmation = run
            .admission
            .manual_request
            .as_ref()
            .and_then(|r| r.confirmed_previous_run_id.as_ref());
        if let Some(id) = confirmation {
            if Some(id) != required.as_ref()
                || !run.admission.manual_request.as_ref().is_some_and(|r| {
                    r.projection == super::model::RoutineManualProjection::Interface
                        && r.expected_fingerprint.is_some()
                })
            {
                return Ok(Some(StaleConfirmation));
            }
        } else if let Some(id) = required {
            return Ok(Some(ConfirmationRequired(id)));
        }
    }

    Ok(None)
}

async fn insert_admitted_run(
    transaction: &mut Transaction<'_, Sqlite>,
    run: NewAdmittedRoutineRun<'_>,
) -> Result<RoutineRunAdmitResult, RoutineStoreError> {
    let owner_path = &run.admission.owner.owner_path;
    let definition_json = encode_json(run.definition)?;
    let accepted_at = timestamp(run.accepted_at);
    let (launch, source, technical_session_id) = match &run.admission.executor {
        RoutineExecutionAgent::Agent { agent, .. } => {
            let source = agent.as_deref().unwrap_or_default();
            let technical = agent
                .as_ref()
                .map(|agent| format!("{agent}:launch:{}", run.launch_id.unwrap()))
                .unwrap_or_default();
            (RoutineRunLaunch::Acp, source, technical)
        }
        RoutineExecutionAgent::Runtime => (RoutineRunLaunch::Runtime, "", String::new()),
    };
    // Version-1 stores require a unique non-null launch_id. Runtime actions
    // use their own run id in that column; they never appear in session links.
    insert_run(
        transaction,
        NewRoutineRun {
            routine_run_id: run.routine_run_id,
            routine_id: run.routine_id,
            owner_path,
            trigger_type: run.admission.trigger.as_str(),
            definition_fingerprint: run.definition_fingerprint,
            definition_json: &definition_json,
            launch_id: run.launch_id.unwrap_or(run.routine_run_id),
            source,
            source_session_id: None,
            agent_session_id: &technical_session_id,
            created_at: &accepted_at,
            launch: &launch,
        },
        Some(AdmissionColumns {
            metadata: encode_json(run.admission)?,
            operation_key: run.operation_key.map(|key| key.to_string()),
        }),
    )
    .await?;
    let admitted = run_by_id(transaction, run.routine_run_id)
        .await?
        .ok_or_else(|| RoutineStoreError::General("accepted Routine run missing".into()))?;
    Ok(RoutineRunAdmitResult::Admitted(admitted))
}

pub(super) async fn blocking_run(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RoutineRunRecord>, sqlx::Error> {
    sqlx::query(&format!(
        "SELECT {RUN_PROJECTION} FROM routine_runs WHERE owner_path = ? AND routine_id = ? AND {}",
        super::storage::ADMISSION_BLOCKER_PREDICATE
    ))
    .bind(owner_path)
    .bind(routine_id)
    .fetch_optional(connection)
    .await?
    .map(routine_run_from_row)
    .transpose()
}

/// The durable reason admission cannot insert another run. This is not
/// evidence of a live process, nor a new terminal status.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Debug, PartialEq, Eq)]
pub enum RoutineAdmissionBlocker {
    PendingAutomaticIntent,
    Nonterminal(Box<RoutineRunRecord>),
    RetainedExecutionFence(Box<RoutineRunRecord>),
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn read_admission_blocker(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RoutineAdmissionBlocker>, RoutineStoreError> {
    // Same pending-first rule and unique blocking-row predicate used by
    // manual/automatic admission, inside one consistent read snapshot.
    if super::automatic_admission::has_pending_intent(connection, owner_path, routine_id).await? {
        return Ok(Some(RoutineAdmissionBlocker::PendingAutomaticIntent));
    }
    let Some(run) = blocking_run(connection, owner_path, routine_id).await? else {
        return Ok(None);
    };
    validate_inventory_admission(&run)?;
    Ok(Some(if run.terminal_status.is_some() {
        RoutineAdmissionBlocker::RetainedExecutionFence(Box::new(run))
    } else {
        RoutineAdmissionBlocker::Nonterminal(Box::new(run))
    }))
}

/// History access and authority are checked by the host against the exact
/// copy and owner. Keys deliberately do not include the runtime instance.
pub async fn read_run_by_key(
    pool: &SqlitePool,
    owner: &RoutineOwnerDescriptor,
    routine_id: &str,
    key: Uuid,
) -> Result<Option<RoutineRunRecord>, RoutineStoreError> {
    let record = run_by_key(
        &mut *pool.acquire().await?,
        &owner.owner_path,
        routine_id,
        key,
    )
    .await?;
    Ok(record.filter(|record| {
        record
            .admission
            .as_ref()
            .is_some_and(|metadata| &metadata.owner == owner)
    }))
}

pub(super) async fn run_by_key(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
    key: Uuid,
) -> Result<Option<RoutineRunRecord>, sqlx::Error> {
    sqlx::query(&format!(
        "SELECT {RUN_PROJECTION} FROM routine_runs WHERE owner_path = ? AND routine_id = ? AND operation_key = ?"
    ))
    .bind(owner_path)
    .bind(routine_id)
    .bind(key.to_string())
    .fetch_optional(connection)
    .await?
    .map(routine_run_from_row)
    .transpose()
}

/// OperationOutcome arrives with the original outer Space address and key,
/// not the caller's old definition parameters. Read boundedly from the same
/// operational store; multiple matches are ambiguous rather than replayable.
pub(super) async fn runs_for_space_key(
    connection: &mut SqliteConnection,
    key: Uuid,
) -> Result<Vec<RoutineRunRecord>, sqlx::Error> {
    sqlx::query(&format!(
        "SELECT {RUN_PROJECTION} FROM routine_runs WHERE operation_key = ? LIMIT 2"
    ))
    .bind(key.to_string())
    .fetch_all(connection)
    .await?
    .into_iter()
    .map(routine_run_from_row)
    .collect()
}

pub async fn read_run_by_id(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<RoutineRunRecord>, RoutineStoreError> {
    Ok(run_by_id(&mut *pool.acquire().await?, id).await?)
}

/// One read-only snapshot of the existing admitted-run blockers in this
/// store. The accepting host must independently verify the physical store
/// incarnation and all prior/current sources before using this inventory.
/// Neither an empty result nor a terminal outcome is cessation evidence.
pub async fn read_recovery_blockers(
    pool: &SqlitePool,
) -> Result<Vec<RoutineRunRecord>, RoutineStoreError> {
    read_recovery_blockers_with_projection(
        pool,
        &recovery_inventory_projection(),
        decode_inventory_row,
    )
    .await
}

/// Decode the original v0.0.11 run inventory through the existing bounded
/// historical row decoder before any additive schema write. The caller has
/// already checked the exact predecessor schema.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn verify_controlled_legacy_run_inventory(
    pool: &SqlitePool,
) -> Result<(), RoutineStoreError> {
    let (legacy, _) = RUN_PROJECTION
        .split_once(", admission_json, ")
        .ok_or_else(|| RoutineStoreError::General("Unknown predecessor run projection".into()))?;
    let projection = format!(
        "{legacy}, NULL AS admission_json, NULL AS operation_key, NULL AS first_prompt_at, NULL AS reason_code_json, NULL AS execution_scope_json, NULL AS scope_cessation_at, typeof(routine_run_id) AS recovery_key_type, 0 AS recovery_blocker"
    );
    if !read_recovery_blockers_with_projection(pool, &projection, decode_legacy_row)
        .await?
        .is_empty()
    {
        return Err(RoutineStoreError::General(
            "Unexpected predecessor run blocker".into(),
        ));
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn decode_legacy_row(
    row: sqlx::sqlite::SqliteRow,
) -> Result<(RoutineRunRecord, bool), RoutineStoreError> {
    use RoutineRunTerminalStatus::{Done, Failed, Stopped, Unknown};

    let id = row
        .try_get::<String, _>("routine_run_id")
        .unwrap_or_else(|_| "<non-text>".into());
    let refused =
        |cause: &str| RoutineStoreError::General(format!("routine_run_id={id:?}: {cause}"));
    // The historical decoder defaults unknown launch transports to Terminal.
    // Require an explicit known value (or the original NULL) for this exception.
    let known_transport = matches!(
        row.try_get::<Option<String>, _>("launch_transport")
            .as_ref()
            .map(|value| value.as_deref()),
        Ok(None | Some("terminal" | "acp"))
    );
    let (run, blocked) =
        decode_inventory_row(row).map_err(|_| refused("invalid v0.0.11 run or non-text key"))?;
    match (run.session_status.as_deref(), run.terminal_status) {
        (Some("done" | "stopped" | "failed"), _) | (None, Some(Done | Failed | Stopped)) => {}
        (Some(_), _) => return Err(refused("non-final session_status")),
        (None, Some(Unknown)) => {
            if !known_transport
                || !matches!(run.trigger_type.as_str(), "manual" | "schedule" | "event")
            {
                return Err(refused("unrecognized launch_transport or trigger_type"));
            }
            if !run.terminal_observed_at.as_deref().is_some_and(|time| {
                DateTime::parse_from_rfc3339(time).is_ok_and(|parsed| {
                    parsed
                        .with_timezone(&Utc)
                        .to_rfc3339_opts(SecondsFormat::Secs, true)
                        == time
                })
            }) {
                return Err(refused(
                    "missing or invalid terminal_observed_at for unknown outcome",
                ));
            }
        }
        _ => return Err(refused("no final session or observed terminal outcome")),
    }
    Ok((run, blocked))
}

async fn read_recovery_blockers_with_projection(
    pool: &SqlitePool,
    projection: &str,
    decode: impl Fn(sqlx::sqlite::SqliteRow) -> Result<(RoutineRunRecord, bool), RoutineStoreError>,
) -> Result<Vec<RoutineRunRecord>, RoutineStoreError> {
    // Decode the complete snapshot, not just SQL-selected blockers: malformed
    // admission or orphaned/invalid scope evidence on a row that superficially
    // looks closed must not disappear from the recovery preflight. Legacy
    // history retains its existing decoder and is not a new admitted run.
    // Use bounded keyset pages so a large settled history is not retained.
    const PAGE: i64 = 128;
    let mut transaction = pool.begin().await?;
    let first = format!("SELECT {projection} FROM routine_runs ORDER BY routine_run_id LIMIT ?");
    let later = format!(
        "SELECT {projection} FROM routine_runs WHERE routine_run_id > ? ORDER BY routine_run_id LIMIT ?"
    );
    let mut after: Option<String> = None;
    let mut blockers = Vec::new();
    loop {
        let rows = match after.as_deref() {
            Some(id) => sqlx::query(&later).bind(id).bind(PAGE),
            None => sqlx::query(&first).bind(PAGE),
        }
        .fetch_all(&mut *transaction)
        .await?;
        let count = rows.len();
        for row in rows {
            let (record, blocked) = decode(row)?;
            if after
                .as_ref()
                .is_some_and(|previous| previous >= &record.routine_run_id)
            {
                return Err(RoutineStoreError::General(
                    "invalid Routine inventory key order".into(),
                ));
            }
            after = Some(record.routine_run_id.clone());
            if blocked {
                blockers.push(record);
            }
        }
        if count < PAGE as usize {
            break;
        }
    }
    transaction.commit().await?;
    Ok(blockers)
}

fn recovery_inventory_projection() -> String {
    format!(
        "{RUN_PROJECTION}, typeof(routine_run_id) AS recovery_key_type, CASE WHEN {} THEN 1 ELSE 0 END AS recovery_blocker",
        super::storage::ADMISSION_BLOCKER_PREDICATE
    )
}

fn decode_inventory_row(
    row: sqlx::sqlite::SqliteRow,
) -> Result<(RoutineRunRecord, bool), RoutineStoreError> {
    // Historic non-STRICT TEXT PRIMARY KEY may admit NULL/non-text keys.
    if row.try_get::<String, _>("recovery_key_type")? != "text" {
        return Err(RoutineStoreError::General(
            "invalid Routine inventory key".into(),
        ));
    }
    let blocked = row.try_get::<i64, _>("recovery_blocker")? != 0;
    let record = routine_run_from_row(row)?;
    validate_inventory_admission(&record)?;
    Ok((record, blocked))
}

/// Exact identity originally persisted by the host's discovery marker.
/// This is not execution permission, evidence of absence or a recovery request.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub struct DiscoveryRunIdentity<'a> {
    pub project_id: &'a str,
    pub owner: &'a RoutineOwnerDescriptor,
    pub routine_id: &'a str,
    pub run_id: &'a str,
    pub runtime: RoutineExecutionOwner,
    pub action: RoutineActionType,
    pub execution_scope_id: Option<Uuid>,
    pub physical: &'a RoutinePhysicalBootBinding,
    pub property_owner_boot_witness: Option<&'a super::boot_witness::PropertyOwnerBootWitness>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn read_discovery_inventory_row(
    connection: &mut SqliteConnection,
    run_id: &str,
) -> Result<Option<(RoutineRunRecord, bool)>, RoutineStoreError> {
    let row = sqlx::query(&format!(
        "SELECT {} FROM routine_runs WHERE routine_run_id = ?",
        recovery_inventory_projection()
    ))
    .bind(run_id)
    .fetch_optional(connection)
    .await?;
    row.map(decode_inventory_row).transpose()
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) fn matches_discovery_identity(
    record: &RoutineRunRecord,
    expected: &DiscoveryRunIdentity<'_>,
) -> bool {
    record.admission.as_ref().is_some_and(|admission| {
        record.routine_run_id == expected.run_id
            && record.routine_id == expected.routine_id
            && admission.project_id == expected.project_id
            && &admission.owner == expected.owner
            && admission.runtime == expected.runtime
            && admission.execution_scope_id == expected.execution_scope_id
            && admission.property_owner_boot_witness.as_deref()
                == expected.property_owner_boot_witness
    })
}

/// Positive readback of one exact durable settled row. The verified pool
/// owner independently protects the original database incarnation; this
/// operation never settles a row, infers no effect or authorizes dispatch.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn read_exact_discovery_settlement(
    pool: &SqlitePool,
    expected: &DiscoveryRunIdentity<'_>,
    matching: Option<&RoutineRunRecord>,
) -> Result<bool, RoutineStoreError> {
    let mut transaction = pool.begin().await?;
    let Some((record, blocked)) =
        read_discovery_inventory_row(&mut transaction, expected.run_id).await?
    else {
        return Ok(false);
    };
    if blocked
        || record.terminal_status.is_none()
        || !matches_discovery_identity(&record, expected)
        || matching.is_some_and(|matching| &record != matching)
    {
        return Ok(false);
    }
    let admission = record.admission.as_ref().expect("exact admitted record");
    let settled = match (
        &admission.executor,
        expected.action,
        expected.execution_scope_id,
    ) {
        (RoutineExecutionAgent::Agent { .. }, RoutineActionType::RunAgent, Some(id)) => {
            // Even a legitimate terminal failure before binding is *not*
            // a positive scope release. Absence/no-effect is a future path.
            record
                .execution_scope
                .as_ref()
                .is_some_and(|scope| scope.id == id)
                && record.scope_cessation_at.is_some()
                && admission
                    .boot_witness
                    .as_ref()
                    .is_some_and(|boot| boot.matches_physical(expected.physical))
                && super::automatic_admission::recovery_action_permitted(&mut transaction, &record)
                    .await?
        }
        (RoutineExecutionAgent::Runtime, RoutineActionType::UpdateProperties, None) => {
            super::automatic_admission::definitive_property_settlement(&mut transaction, &record)
                .await?
        }
        _ => false,
    };
    transaction.commit().await?;
    Ok(settled)
}

/// Inventory needs to trust even a closed-looking *admitted* record.
/// Revalidate its immutable snapshot through the original admission rules;
/// ordinary history readers and genuine pre-admission legacy rows retain
/// their existing decoder and compatibility policy.
pub(super) fn validate_inventory_admission(
    record: &RoutineRunRecord,
) -> Result<(), RoutineStoreError> {
    let Some(admission) = record.admission.as_ref() else {
        return Ok(());
    };
    let invalid =
        || RoutineStoreError::General("invalid durable Routine admission inventory".into());
    let definition: RoutineDefinition =
        serde_json::from_str(&record.definition_json).map_err(|_| invalid())?;
    let parse_time = |time: &str| {
        DateTime::parse_from_rfc3339(time)
            .map(|time| time.with_timezone(&Utc))
            .map_err(|_| invalid())
    };
    let accepted_at = parse_time(&record.created_at)?;
    parse_time(&record.updated_at)?;
    if let Some(time) = record.terminal_observed_at.as_deref() {
        parse_time(time)?;
    }
    if let Some(time) = record.first_prompt_at.as_deref() {
        parse_time(time)?;
    }
    let launch_id = match record.launch {
        RoutineRunLaunch::Acp => Some(record.launch_id.as_str()),
        // The original v1 column stores a Runtime action's own run id,
        // while the typed admission correctly has no agent launch.
        RoutineRunLaunch::Runtime if record.launch_id == record.routine_run_id => None,
        _ => return Err(invalid()),
    };
    validate_admission(&NewAdmittedRoutineRun {
        routine_run_id: &record.routine_run_id,
        routine_id: &record.routine_id,
        definition_fingerprint: &record.definition_fingerprint,
        definition: &definition,
        admission,
        operation_key: record.operation_key,
        launch_id,
        accepted_at,
    })
}

pub(super) async fn run_by_id(
    connection: &mut SqliteConnection,
    id: &str,
) -> Result<Option<RoutineRunRecord>, sqlx::Error> {
    sqlx::query(&format!(
        "SELECT {RUN_PROJECTION} FROM routine_runs WHERE routine_run_id = ?"
    ))
    .bind(id)
    .fetch_optional(connection)
    .await?
    .map(routine_run_from_row)
    .transpose()
}

/// The durable lifecycle writes carry the identity of the original execution
/// owner. A new runtime may not impersonate it; boot recovery uses a
/// separate proof-checked settlement path.
pub enum RoutineRunChange<'a> {
    State(RoutineRunLiveState),
    FirstPrompt,
    LinkSession {
        source_session_id: &'a str,
        agent_session_id: &'a str,
    },
    Settle {
        status: RoutineRunTerminalStatus,
        reason: Option<RoutineRunReasonCode>,
        detail: Option<&'a str>,
        refusal: Option<&'a RoutineLaunchRefusal>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineRunChangeResult {
    Applied,
    NotFound,
    WrongOwner,
    Settled,
    InvalidTransition,
}

const REASON_TEXT_BYTES: usize = 512;

fn bounded_text(text: &str) -> String {
    let text = text.trim();
    let mut end = text.len().min(REASON_TEXT_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn valid_settlement(
    status: RoutineRunTerminalStatus,
    reason: Option<&RoutineRunReasonCode>,
    refusal: Option<&RoutineLaunchRefusal>,
) -> bool {
    use RoutineRunReasonCode::*;
    use RoutineRunTerminalStatus::*;
    match (status, reason) {
        (Done, None) => refusal.is_none(),
        (Failed, Some(LaunchRefused { reason })) => {
            refusal.is_some_and(|refusal| &refusal.reason == reason)
        }
        (Failed, Some(DispatchBlocked { .. } | DispatchFailed | AgentError | ActionError))
        | (Stopped, Some(Cancelled))
        | (Interrupted, Some(RuntimeStopped | OwnerLost | ConnectionLost))
        | (NeedsInput, Some(WaitLimit { .. })) => refusal.is_none(),
        _ => false,
    }
}

/// One committed transition, guarded against stale or competing writers.
/// Settlement is immutable; only confirmation of the same Agent Session
/// link can change a settled row. No lifecycle signal is emitted by storage.
pub async fn change_admitted_run(
    pool: &SqlitePool,
    id: &str,
    writer: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    change: RoutineRunChange<'_>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    change_admitted_run_checked(pool, id, writer, observed_at, change, || Ok(())).await
}

/// Verify the original source after waiting for the writer and before commit.
pub async fn change_admitted_run_checked(
    pool: &SqlitePool,
    id: &str,
    writer: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    change: RoutineRunChange<'_>,
    verify: impl Fn() -> Result<(), RoutineStoreError> + Sync,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    change_admitted_run_inner(pool, id, writer, observed_at, change, None, verify).await
}

/// Terminal settlement of a released scoped run requires the exact live
/// process owner's positive cessation, not a closed connection, root PID,
/// elapsed timeout or an empty/missing Unix cgroup. The separate boot
/// recovery path establishes its own evidence under the physical lease.
pub async fn settle_admitted_run_after_process_cessation(
    pool: &SqlitePool,
    id: &str,
    writer: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    change: RoutineRunChange<'_>,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
    proof: &crate::process::execution_scope::ConfirmedExecutionCessation,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    if !matches!(change, RoutineRunChange::Settle { .. }) || !witness.is_same_generation(proof) {
        return Ok(RoutineRunChangeResult::InvalidTransition);
    }
    change_admitted_run_inner(
        pool,
        id,
        writer,
        observed_at,
        change,
        Some(witness.observation()),
        || Ok(()),
    )
    .await
}

async fn change_admitted_run_inner(
    pool: &SqlitePool,
    id: &str,
    writer: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    change: RoutineRunChange<'_>,
    scope_proof: Option<&crate::process::execution_scope::ExecutionScopeObservation>,
    verify: impl Fn() -> Result<(), RoutineStoreError> + Sync,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    verify()?;
    let Some(record) = run_by_id(&mut transaction, id).await? else {
        return Ok(NotFound);
    };
    let Some(metadata) = record.admission.as_ref() else {
        return Ok(WrongOwner);
    };
    if metadata.runtime != writer {
        return Ok(WrongOwner);
    }
    if scope_proof.is_some()
        && (record.execution_scope.as_ref() != scope_proof
            || (record.terminal_status.is_none()
                && !super::automatic_admission::recovery_action_permitted(
                    &mut transaction,
                    &record,
                )
                .await?))
    {
        return Ok(InvalidTransition);
    }
    if record.terminal_status.is_none() && metadata.execution_scope_id.is_some() {
        match &record.execution_scope {
            None => {
                // Before binding the gated agent has not executed. The
                // existing failure-before-action/explicit stop can settle.
                if !matches!(
                    change,
                    RoutineRunChange::Settle {
                        status: RoutineRunTerminalStatus::Failed,
                        reason: Some(
                            RoutineRunReasonCode::LaunchRefused { .. }
                                | RoutineRunReasonCode::DispatchFailed
                                | RoutineRunReasonCode::DispatchBlocked { .. }
                        ),
                        ..
                    } | RoutineRunChange::Settle {
                        status: RoutineRunTerminalStatus::Stopped,
                        reason: Some(RoutineRunReasonCode::Cancelled),
                        ..
                    }
                ) {
                    return Ok(InvalidTransition);
                }
            }
            Some(_)
                if matches!(change, RoutineRunChange::Settle { .. }) && scope_proof.is_none() =>
            {
                return Ok(InvalidTransition);
            }
            Some(_) => {}
        }
    }
    let result = apply_run_change(
        &mut transaction,
        &record,
        observed_at,
        change,
        scope_proof.is_some(),
    )
    .await?;
    verify()?;
    transaction.commit().await?;
    Ok(result)
}

/// Definitive local dispatch refusal before any scoped prompt task. This
/// vocabulary is not a protocol response, a process-cessation proof or
/// external authority. The original host must separately prove the actual
/// one-shot no-send at its acceptance boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineScopedNoSendReason {
    DispatchFailed,
    Cancelled,
}

impl RoutineScopedNoSendReason {
    fn settlement(self) -> (RoutineRunTerminalStatus, RoutineRunReasonCode) {
        match self {
            Self::DispatchFailed => (
                RoutineRunTerminalStatus::Failed,
                RoutineRunReasonCode::DispatchFailed,
            ),
            Self::Cancelled => (
                RoutineRunTerminalStatus::Stopped,
                RoutineRunReasonCode::Cancelled,
            ),
        }
    }
}

/// Immutable expected row and exact bounded local refusal. The actual
/// owner retains this for settlement-only retry; it cannot choose a
/// different row, link, time, reason or detail on a lost acknowledgement.
/// This is only core settlement data, not the host's no-send proof.
pub struct RoutineScopedNoSendSettlement {
    before: RoutineRunRecord,
    observed_at: DateTime<Utc>,
    reason: RoutineScopedNoSendReason,
    detail: String,
    source_session_id: String,
    agent_session_id: String,
}

impl RoutineScopedNoSendSettlement {
    pub fn new(
        before: RoutineRunRecord,
        observed_at: DateTime<Utc>,
        reason: RoutineScopedNoSendReason,
        detail: &str,
        source_session_id: &str,
        agent_session_id: &str,
    ) -> Option<Self> {
        let scope_id = before.execution_scope.as_ref()?.id;
        if before.launch != RoutineRunLaunch::Acp
            || before.admission.as_ref()?.execution_scope_id != Some(scope_id)
            || before.first_prompt_at.is_some()
            || before.terminal_status.is_some()
            || before.terminal_exit_code.is_some()
            || before.terminal_observed_at.is_some()
            || before.terminal_reason.is_some()
            || before.reason_code.is_some()
            || before.launch_refusal.is_some()
            || before.scope_cessation_at.is_some()
            || source_session_id.is_empty()
            || agent_session_id.is_empty()
            || before.source_session_id.as_deref().is_some_and(|previous| {
                previous != source_session_id || before.agent_session_id != agent_session_id
            })
            || timestamp(observed_at) < before.updated_at
        {
            return None;
        }
        Some(Self {
            before,
            observed_at,
            reason,
            // Keep the bound stable through the existing settlement
            // writer's second trim, including a truncated whitespace tail.
            detail: bounded_text(detail).trim_end().to_owned(),
            source_session_id: source_session_id.to_owned(),
            agent_session_id: agent_session_id.to_owned(),
        })
    }

    pub fn before(&self) -> &RoutineRunRecord {
        &self.before
    }

    fn linked(&self) -> RoutineRunRecord {
        RoutineRunRecord {
            source_session_id: Some(self.source_session_id.clone()),
            agent_session_id: self.agent_session_id.clone(),
            ..self.before.clone()
        }
    }

    /// Exact readback of only this refusal, not a generic terminal row.
    pub fn matches_readback(&self, record: &RoutineRunRecord) -> bool {
        let (status, reason) = self.reason.settlement();
        let time = timestamp(self.observed_at);
        *record
            == RoutineRunRecord {
                terminal_status: Some(status),
                reason_code: Some(reason),
                terminal_reason: Some(self.detail.clone()),
                terminal_observed_at: Some(time.clone()),
                session_status: None,
                updated_at: time,
                // Deliberately no scope cessation or first-prompt evidence.
                ..self.linked()
            }
    }
}

/// Same current protected store and trusted owner's exact no-send
/// observation. Validate the complete original row, action permit and
/// native scope binding under one SQLite writer. Optional original session
/// link and terminal history commit atomically; no release or marker
/// change is authorized. The recheck belongs to the actual physical host.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn record_admitted_scoped_no_send_checked(
    pool: &SqlitePool,
    writer: RoutineExecutionOwner,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
    settlement: &RoutineScopedNoSendSettlement,
    recheck: impl Fn() -> Result<(), RoutineStoreError>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let before = settlement.before();
    if before
        .admission
        .as_ref()
        .is_none_or(|admission| admission.runtime != writer)
    {
        return Ok(WrongOwner);
    }
    if witness.awaiting_activation()
        || before.execution_scope.as_ref() != Some(witness.observation())
    {
        return Ok(InvalidTransition);
    }
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck()?;
    let Some(record) = run_by_id(&mut transaction, &before.routine_run_id).await? else {
        return Ok(NotFound);
    };
    if record
        .admission
        .as_ref()
        .is_none_or(|admission| admission.runtime != writer)
    {
        return Ok(WrongOwner);
    }
    if settlement.matches_readback(&record) {
        if !super::automatic_admission::recovery_action_permitted(&mut transaction, &record).await?
        {
            return Ok(InvalidTransition);
        }
        recheck()?;
        return Ok(Settled);
    }
    if &record != before
        || !super::automatic_admission::recovery_action_permitted(&mut transaction, &record).await?
    {
        return Ok(InvalidTransition);
    }
    recheck()?;
    if record.source_session_id.is_none() {
        let linked = apply_run_change(
            &mut transaction,
            &record,
            settlement.observed_at,
            RoutineRunChange::LinkSession {
                source_session_id: &settlement.source_session_id,
                agent_session_id: &settlement.agent_session_id,
            },
            false,
        )
        .await?;
        if linked != Applied {
            return Ok(linked);
        }
    }
    let linked = settlement.linked();
    let (status, reason) = settlement.reason.settlement();
    let result = apply_run_change(
        &mut transaction,
        &linked,
        settlement.observed_at,
        RoutineRunChange::Settle {
            status,
            reason: Some(reason),
            detail: Some(&settlement.detail),
            refusal: None,
        },
        false,
    )
    .await?;
    if result != Applied {
        return Ok(result);
    }
    let Some(after) = run_by_id(&mut transaction, &before.routine_run_id).await? else {
        return Ok(InvalidTransition);
    };
    if !settlement.matches_readback(&after)
        || !super::automatic_admission::recovery_action_permitted(&mut transaction, &after).await?
    {
        return Ok(InvalidTransition);
    }
    recheck()?;
    transaction.commit().await?;
    Ok(Applied)
}

/// Definitive normal results from the correlated ACP turn, or a confirmed
/// local cancellation before prompt dispatch. The accepting host must prove
/// the live connection/session/turn generation independently; neither the
/// process witness nor this enum is ACP proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutineProtocolOutcome {
    Completed,
    Cancelled,
    /// The live host accepted cancellation before ever sending a prompt.
    CancelledBeforePrompt,
    TerminalAgentError,
}

/// Record a trusted owner-internal normal result while keeping the scope
/// fence. No bridge/caller input, catalogue reader, root exit or connection
/// loss may be used to establish the protocol outcome at this boundary.
pub async fn record_admitted_run_protocol_outcome(
    pool: &SqlitePool,
    id: &str,
    writer: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    outcome: RoutineProtocolOutcome,
    source_session_id: &str,
    agent_session_id: &str,
    detail: Option<&str>,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    record_admitted_run_protocol_outcome_checked(
        pool,
        id,
        writer,
        observed_at,
        outcome,
        source_session_id,
        agent_session_id,
        detail,
        witness,
        None,
        || Ok(()),
    )
    .await
}

/// The marked live owner's exact source/cache check is repeated under the
/// SQLite writer. For this path the same receipt's first-prompt evidence
/// and ordinary terminal result commit together, never releasing a scope.
pub(super) async fn record_admitted_run_protocol_outcome_checked(
    pool: &SqlitePool,
    id: &str,
    writer: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    outcome: RoutineProtocolOutcome,
    source_session_id: &str,
    agent_session_id: &str,
    detail: Option<&str>,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
    matching: Option<&RoutineRunRecord>,
    recheck: impl Fn() -> Result<(), RoutineStoreError>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck()?;
    let Some(mut record) = run_by_id(&mut transaction, id).await? else {
        return Ok(NotFound);
    };
    if record
        .admission
        .as_ref()
        .is_none_or(|a| a.runtime != writer)
    {
        return Ok(WrongOwner);
    }
    if record.execution_scope.as_ref() != Some(witness.observation())
        || witness.awaiting_activation()
        || source_session_id.is_empty()
        || agent_session_id.is_empty()
        || record.source_session_id.as_deref() != Some(source_session_id)
        || record.agent_session_id != agent_session_id
        || matching.is_some_and(|matching| matching != &record)
    {
        return Ok(InvalidTransition);
    }
    if matching.is_none() && record.terminal_status.is_some() {
        return Ok(Settled);
    }
    let (status, reason) = match outcome {
        RoutineProtocolOutcome::Completed => (RoutineRunTerminalStatus::Done, None),
        RoutineProtocolOutcome::Cancelled | RoutineProtocolOutcome::CancelledBeforePrompt => (
            RoutineRunTerminalStatus::Stopped,
            Some(RoutineRunReasonCode::Cancelled),
        ),
        RoutineProtocolOutcome::TerminalAgentError => (
            RoutineRunTerminalStatus::Failed,
            Some(RoutineRunReasonCode::AgentError),
        ),
    };
    // The receipt distinguishes the exact local accepted cancellation
    // before prompt dispatch from a confirmed protocol cancellation.
    // Never fabricate a first-prompt marker to record the former.
    let before_prompt = outcome == RoutineProtocolOutcome::CancelledBeforePrompt;
    let time = timestamp(observed_at);
    let expected_prompt = (!before_prompt).then_some(time.as_str());
    let expected = if matching.is_some() {
        validate_inventory_admission(&record)?;
        if record.scope_cessation_at.is_some()
            || (record.first_prompt_at.is_some()
                && record.first_prompt_at.as_deref() != expected_prompt)
        {
            return Ok(InvalidTransition);
        }
        Some(RoutineRunRecord {
            first_prompt_at: expected_prompt.map(str::to_owned),
            terminal_status: Some(status),
            terminal_exit_code: None,
            terminal_reason: detail.map(bounded_text),
            reason_code: reason.clone(),
            terminal_observed_at: Some(time.clone()),
            session_status: None,
            launch_refusal: None,
            updated_at: time.clone(),
            ..record.clone()
        })
    } else {
        if record.first_prompt_at.is_none() != before_prompt {
            return Ok(InvalidTransition);
        }
        None
    };
    if !super::automatic_admission::recovery_action_permitted(&mut transaction, &record).await? {
        return Ok(InvalidTransition);
    }
    recheck()?;
    if record.terminal_status.is_some() {
        return Ok(if expected.as_ref() == Some(&record) {
            Settled
        } else {
            InvalidTransition
        });
    }
    if expected.is_some() && !before_prompt && record.first_prompt_at.is_none() {
        let first = apply_run_change(
            &mut transaction,
            &record,
            observed_at,
            RoutineRunChange::FirstPrompt,
            false,
        )
        .await?;
        if first != Applied {
            return Ok(first);
        }
        record.first_prompt_at = Some(time.clone());
        record.updated_at = time;
    }
    let result = apply_run_change(
        &mut transaction,
        &record,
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
    if let Some(expected) = expected {
        if result != Applied
            || run_by_id(&mut transaction, id).await?.as_ref() != Some(&expected)
            || !super::automatic_admission::recovery_action_permitted(&mut transaction, &expected)
                .await?
        {
            return Ok(InvalidTransition);
        }
        recheck()?;
    }
    transaction.commit().await?;
    Ok(result)
}

/// Release a previously settled exact bound scope using positive live
/// process evidence. Neither this API nor a terminal result grants work
/// permission; admission must re-read the fence in its own transaction.
pub async fn release_admitted_scope_after_process_cessation(
    pool: &SqlitePool,
    id: &str,
    writer: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
    proof: &crate::process::execution_scope::ConfirmedExecutionCessation,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    release_admitted_scope_after_process_cessation_checked(
        pool,
        id,
        writer,
        observed_at,
        witness,
        proof,
        None,
        || Ok(()),
    )
    .await
}

/// The marked accepting host retains the exact cache/source and namespace
/// hold while this same writer waits for SQLite. Its prior row and host
/// evidence must still be exact under the writer lock. Ordinary release
/// above keeps its existing unmarked policy.
pub(super) async fn release_admitted_scope_after_process_cessation_checked(
    pool: &SqlitePool,
    id: &str,
    writer: RoutineExecutionOwner,
    observed_at: DateTime<Utc>,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
    proof: &crate::process::execution_scope::ConfirmedExecutionCessation,
    matching: Option<&RoutineRunRecord>,
    recheck: impl Fn() -> Result<(), RoutineStoreError>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    if !witness.is_same_generation(proof) {
        return Ok(InvalidTransition);
    }
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck()?;
    let Some(record) = run_by_id(&mut transaction, id).await? else {
        return Ok(NotFound);
    };
    if record
        .admission
        .as_ref()
        .is_none_or(|a| a.runtime != writer)
    {
        return Ok(WrongOwner);
    }
    if record.execution_scope.as_ref() != Some(witness.observation())
        || matching.is_some_and(|matching| &record != matching)
        || !witness.is_same_generation(proof)
    {
        return Ok(InvalidTransition);
    }
    if matching.is_some() {
        validate_inventory_admission(&record)?;
    }
    recheck()?;
    let result = release_terminal_scope_on(&mut transaction, &record, observed_at).await?;
    if matching.is_some() && matches!(result, Applied | Settled) {
        let expected = RoutineRunRecord {
            scope_cessation_at: if result == Applied {
                Some(timestamp(observed_at))
            } else {
                record.scope_cessation_at.clone()
            },
            ..record
        };
        // Reject ignored/rewritten SQL before publishing the scope release.
        // This does not change terminal history or permission/journal rules.
        if expected.scope_cessation_at.is_none()
            || expected.has_unreleased_execution_scope()
            || run_by_id(&mut transaction, id).await?.as_ref() != Some(&expected)
        {
            return Ok(InvalidTransition);
        }
        recheck()?;
    }
    transaction.commit().await?;
    Ok(result)
}

fn valid_scope_release_time(record: &RoutineRunRecord, released: &str) -> bool {
    fn canonical(time: &str) -> bool {
        DateTime::parse_from_rfc3339(time)
            .is_ok_and(|time_value| timestamp(time_value.with_timezone(&Utc)) == time)
    }

    record.execution_scope.is_some()
        && record.terminal_status.is_some()
        && canonical(released)
        && record
            .terminal_observed_at
            .as_ref()
            .is_some_and(|ended| canonical(ended) && released >= ended.as_str())
        && canonical(&record.updated_at)
        && released >= record.updated_at.as_str()
}

/// Both independent release paths must already have checked exact positive
/// cessation evidence under this transaction. Keep all history immutable.
async fn release_terminal_scope_on(
    connection: &mut SqliteConnection,
    record: &RoutineRunRecord,
    observed_at: DateTime<Utc>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let time = timestamp(observed_at);
    if !valid_scope_release_time(record, &time) {
        return Ok(InvalidTransition);
    }
    if record.scope_cessation_at.is_some() {
        return Ok(Settled);
    }
    if !super::automatic_admission::recovery_action_permitted(connection, record).await? {
        return Ok(InvalidTransition);
    }
    sqlx::query("UPDATE routine_runs SET scope_cessation_at = ? WHERE routine_run_id = ?")
        .bind(time)
        .bind(&record.routine_run_id)
        .execute(connection)
        .await?;
    Ok(Applied)
}

impl RoutineRunRecord {
    /// A preparation can open its gated launcher only for this exact
    /// unbound durable intent. This is not yet action permission: the
    /// binding transaction below must re-read it and check its journal.
    pub fn matches_unbound_execution_scope(
        &self,
        scope: &RoutineBootScope,
        expected_boot: &super::boot_witness::RoutineBootWitness,
        scope_id: Uuid,
    ) -> bool {
        self.terminal_status.is_none()
            && self.launch == RoutineRunLaunch::Acp
            && self.routine_run_id == scope.routine_run_id
            && self.routine_id == scope.routine_id
            && self.launch_id == scope.launch_id
            && self.execution_scope.is_none()
            && self.first_prompt_at.is_none()
            && self.source_session_id.is_none()
            && self.admission.as_ref().is_some_and(|admission| {
                admission.runtime == scope.runtime
                    && admission.project_id == scope.project_id
                    && admission.owner == scope.owner
                    && admission.boot_witness.as_ref() == Some(expected_boot)
                    && admission.execution_scope_id == Some(scope_id)
            })
    }
}

/// Bind the actual prepared OS scope once in the same operational store as
/// its accepted run. This transaction must commit before the process owner
/// releases the agent. A refused/cancelled/foreign/replayed binding admits
/// nothing. The host rechecks the exact physical owner and supplies its
/// pre-admission boot witness; the live scope witness cannot be deserialized.
pub async fn bind_admitted_execution_scope(
    pool: &SqlitePool,
    scope: &RoutineBootScope,
    expected_boot: &super::boot_witness::RoutineBootWitness,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    bind_admitted_execution_scope_inner(pool, scope, expected_boot, witness, None).await
}

/// The exact committed marked local automatic handoff must still own
/// the one-use automatic permission when the actual process scope is
/// crash-durably bound. Ordinary manual/legacy binding shares this owner.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub async fn bind_marked_local_automatic_execution_scope(
    pool: &SqlitePool,
    scope: &RoutineBootScope,
    expected_boot: &super::boot_witness::RoutineBootWitness,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
    request: &super::automatic_admission::AutomaticAdmission,
    expires_at: DateTime<Utc>,
    admitted: &RoutineRunRecord,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    bind_admitted_execution_scope_inner(
        pool,
        scope,
        expected_boot,
        witness,
        Some(super::automatic_admission::ExpectedMarkedAutomatic::Local(
            super::automatic_admission::ExpectedLocalAutomatic {
                request,
                expires_at,
                record: admitted,
            },
        )),
    )
    .await
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub async fn bind_marked_remote_automatic_execution_scope(
    pool: &SqlitePool,
    scope: &RoutineBootScope,
    expected_boot: &super::boot_witness::RoutineBootWitness,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
    action: &super::automatic_admission::MarkedRemoteAction,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    bind_admitted_execution_scope_inner(pool, scope, expected_boot, witness, Some(action.expect()))
        .await
}

async fn bind_admitted_execution_scope_inner(
    pool: &SqlitePool,
    scope: &RoutineBootScope,
    expected_boot: &super::boot_witness::RoutineBootWitness,
    witness: &crate::process::execution_scope::ExecutionScopeWitness,
    expected_automatic: Option<super::automatic_admission::ExpectedMarkedAutomatic<'_>>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some(record) = run_by_id(&mut transaction, &scope.routine_run_id).await? else {
        return Ok(NotFound);
    };
    let Some(admission) = &record.admission else {
        return Ok(WrongOwner);
    };
    if admission.runtime != scope.runtime {
        return Ok(WrongOwner);
    }
    if record.terminal_status.is_some() {
        return Ok(Settled);
    }
    let observed = witness.observation();
    if !record.matches_unbound_execution_scope(scope, expected_boot, observed.id)
        || !expected_boot.matches_execution_scope(observed)
        || !observed.valid()
        || !witness.awaiting_activation()
        || !super::automatic_admission::recovery_action_permitted(&mut transaction, &record).await?
    {
        return Ok(InvalidTransition);
    }
    if let Some(expected) = expected_automatic
        && !super::automatic_admission::exact_marked_action_permitted(
            &mut transaction,
            &record,
            &expected,
        )
        .await?
    {
        return Ok(InvalidTransition);
    }
    sqlx::query("UPDATE routine_runs SET execution_scope_json = ? WHERE routine_run_id = ?")
        .bind(encode_json(observed)?)
        .bind(&record.routine_run_id)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(Applied)
}

/// Settle the exact admitted local ACP run after a proven boot boundary.
/// The accepting host must independently establish the old owner's end and
/// the exact physical project and installation under its project lease
/// before supplying the verified scope and trusted local boot observation.
/// Neither this API nor a boot ID establishes that host-side authority.
///
/// Re-read the immutable boot witness and action permission in the same
/// write transaction as the settlement. The original owner is never
/// impersonated; a refused or already settled run is not changed, and no
/// work or dispatch permission is created.
pub async fn recover_admitted_run_after_boot(
    pool: &SqlitePool,
    verified_scope: &RoutineBootScope,
    verified_physical: &RoutinePhysicalBootBinding,
    observation: Option<LocalBootObservation>,
    observed_at: DateTime<Utc>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some(record) = run_by_id(&mut transaction, &verified_scope.routine_run_id).await? else {
        return Ok(NotFound);
    };
    let result = recover_boot_on(
        &mut transaction,
        &record,
        verified_scope,
        verified_physical,
        observation,
        observed_at,
    )
    .await?;
    transaction.commit().await?;
    Ok(result)
}

async fn recover_boot_on(
    connection: &mut SqliteConnection,
    record: &RoutineRunRecord,
    verified_scope: &RoutineBootScope,
    verified_physical: &RoutinePhysicalBootBinding,
    observation: Option<LocalBootObservation>,
    observed_at: DateTime<Utc>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    if record
        .admission
        .as_ref()
        .is_none_or(|metadata| metadata.runtime != verified_scope.runtime)
    {
        return Ok(WrongOwner);
    }
    if record
        .admission
        .as_ref()
        .and_then(|admission| admission.boot_witness.as_ref())
        .is_none_or(|witness| !witness.matches_physical(verified_physical))
        || record
            .prior_boot_cessation(verified_scope, observation)
            .is_none()
        || !super::automatic_admission::recovery_action_permitted(connection, record).await?
    {
        return Ok(InvalidTransition);
    }
    let result = apply_run_change(
        connection,
        record,
        observed_at,
        RoutineRunChange::Settle {
            status: RoutineRunTerminalStatus::Interrupted,
            reason: Some(RoutineRunReasonCode::OwnerLost),
            detail: None,
            refusal: None,
        },
        record.execution_scope.is_some(),
    )
    .await?;
    Ok(result)
}

/// Release a terminal scope after a proven prior boot ended. The accepting
/// host must verify the original physical project, installation and old
/// owner under the lease, just as for unsettled boot recovery. A retry
/// never changes the outcome already reported by that owner.
pub async fn release_admitted_scope_after_boot(
    pool: &SqlitePool,
    verified_scope: &RoutineBootScope,
    verified_physical: &RoutinePhysicalBootBinding,
    observation: Option<LocalBootObservation>,
    observed_at: DateTime<Utc>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some(record) = run_by_id(&mut transaction, &verified_scope.routine_run_id).await? else {
        return Ok(NotFound);
    };
    let result = release_boot_on(
        &mut transaction,
        &record,
        verified_scope,
        verified_physical,
        observation,
        observed_at,
    )
    .await?;
    transaction.commit().await?;
    Ok(result)
}

async fn release_boot_on(
    connection: &mut SqliteConnection,
    record: &RoutineRunRecord,
    verified_scope: &RoutineBootScope,
    verified_physical: &RoutinePhysicalBootBinding,
    observation: Option<LocalBootObservation>,
    observed_at: DateTime<Utc>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    if record
        .admission
        .as_ref()
        .is_none_or(|a| a.runtime != verified_scope.runtime)
    {
        return Ok(WrongOwner);
    }
    if record.terminal_status.is_none()
        || record.execution_scope.is_none()
        || record
            .admission
            .as_ref()
            .and_then(|a| a.boot_witness.as_ref())
            .is_none_or(|witness| !witness.matches_physical(verified_physical))
        || record.boot_cessation(verified_scope, observation).is_none()
    {
        return Ok(InvalidTransition);
    }
    let result = release_terminal_scope_on(connection, record, observed_at).await?;
    Ok(result)
}

/// The prepared startup host owns the original verified store and marker.
/// Derive the exact old ACP scope from the validated durable row within
/// the same writer transaction; no caller scope or changed-boot proof can
/// replace that row. Both outcome cases use the existing recovery writers.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) async fn recover_marked_acp_after_boot(
    pool: &SqlitePool,
    expected: &DiscoveryRunIdentity<'_>,
    observation: LocalBootObservation,
    observed_at: DateTime<Utc>,
    recheck: impl Fn() -> Result<(), RoutineStoreError>,
    recheck_prior_boot: impl Fn(
        &super::boot_witness::RoutineBootWitness,
    ) -> Result<(), RoutineStoreError>,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    // Waiting for the SQLite writer does not preserve any host evidence.
    recheck()?;
    let Some((record, _)) = read_discovery_inventory_row(&mut transaction, expected.run_id).await?
    else {
        return Ok(NotFound);
    };
    if !matches_discovery_identity(&record, expected) {
        return Ok(WrongOwner);
    }
    let admission = record.admission.as_ref().expect("exact admitted record");
    if expected.action != RoutineActionType::RunAgent
        || !matches!(admission.executor, RoutineExecutionAgent::Agent { .. })
        || record.launch != RoutineRunLaunch::Acp
        || expected.execution_scope_id.is_none()
        || record.execution_scope.as_ref().map(|scope| scope.id) != expected.execution_scope_id
        || !super::automatic_admission::recovery_action_permitted(&mut transaction, &record).await?
    {
        return Ok(InvalidTransition);
    }
    let scope = RoutineBootScope {
        project_id: admission.project_id.clone(),
        owner: admission.owner.clone(),
        runtime: admission.runtime,
        routine_id: record.routine_id.clone(),
        routine_run_id: record.routine_run_id.clone(),
        launch_id: record.launch_id.clone(),
    };
    if record.boot_cessation(&scope, Some(observation)).is_none() {
        return Ok(InvalidTransition);
    }
    let witness = admission
        .boot_witness
        .as_ref()
        .ok_or_else(|| RoutineStoreError::General("missing prior ACP admission witness".into()))?;
    if !witness.matches_physical(expected.physical) {
        return Ok(InvalidTransition);
    }
    recheck_prior_boot(witness)?;
    recheck()?;
    let result = if record.terminal_status.is_some() {
        release_boot_on(
            &mut transaction,
            &record,
            &scope,
            expected.physical,
            Some(observation),
            observed_at,
        )
        .await?
    } else {
        recover_boot_on(
            &mut transaction,
            &record,
            &scope,
            expected.physical,
            Some(observation),
            observed_at,
        )
        .await?
    };
    // If proof changed after the update, roll back rather than emit that
    // update under a stale marker, boot, owner or source observation.
    recheck()?;
    recheck_prior_boot(witness)?;
    transaction.commit().await?;
    Ok(result)
}

pub(super) async fn apply_run_change(
    connection: &mut SqliteConnection,
    record: &RoutineRunRecord,
    observed_at: DateTime<Utc>,
    change: RoutineRunChange<'_>,
    release_proven_scope: bool,
) -> Result<RoutineRunChangeResult, RoutineStoreError> {
    use RoutineRunChangeResult::*;
    let id = &record.routine_run_id;
    if release_proven_scope
        && (record.execution_scope.is_none() || !matches!(change, RoutineRunChange::Settle { .. }))
    {
        return Ok(InvalidTransition);
    }
    if record.terminal_status.is_some() && !matches!(change, RoutineRunChange::LinkSession { .. }) {
        return Ok(Settled);
    }
    let time = timestamp(observed_at);
    if time < record.updated_at && !matches!(change, RoutineRunChange::LinkSession { .. }) {
        return Ok(InvalidTransition);
    }
    if !super::automatic_admission::allows_run_change(connection, record, &change).await? {
        return Ok(InvalidTransition);
    }
    match change {
        RoutineRunChange::State(state) => {
            if state == RoutineRunLiveState::RequiresAction
                && record.launch != RoutineRunLaunch::Acp
            {
                return Ok(InvalidTransition);
            }
            sqlx::query("UPDATE routine_runs SET session_status = ?, updated_at = ? WHERE routine_run_id = ?")
                .bind(state.as_str()).bind(&time).bind(id).execute(&mut *connection).await?;
        }
        RoutineRunChange::FirstPrompt => {
            if record.launch != RoutineRunLaunch::Acp || record.first_prompt_at.is_some() {
                return Ok(InvalidTransition);
            }
            sqlx::query("UPDATE routine_runs SET first_prompt_at = ?, updated_at = ? WHERE routine_run_id = ?")
                .bind(&time).bind(&time).bind(id).execute(&mut *connection).await?;
        }
        RoutineRunChange::LinkSession {
            source_session_id,
            agent_session_id,
        } => {
            if record.launch != RoutineRunLaunch::Acp
                || source_session_id.is_empty()
                || agent_session_id.is_empty()
                || record.source_session_id.as_deref().is_some_and(|previous| {
                    previous != source_session_id || record.agent_session_id != agent_session_id
                })
            {
                return Ok(InvalidTransition);
            }
            sqlx::query("UPDATE routine_runs SET source_session_id = ?, agent_session_id = ? WHERE routine_run_id = ?")
                .bind(source_session_id).bind(agent_session_id).bind(id).execute(&mut *connection).await?;
        }
        RoutineRunChange::Settle {
            status,
            mut reason,
            detail,
            refusal,
        } => {
            if !valid_settlement(status, reason.as_ref(), refusal) {
                return Ok(InvalidTransition);
            }
            if refusal.is_some()
                && (record.launch != RoutineRunLaunch::Acp || record.first_prompt_at.is_some())
            {
                return Ok(InvalidTransition);
            }
            if let Some(RoutineRunReasonCode::WaitLimit { subject, .. }) = &mut reason {
                *subject = bounded_text(subject);
                if subject.is_empty() || record.launch != RoutineRunLaunch::Acp {
                    return Ok(InvalidTransition);
                }
            }
            let refusal = refusal.map(|refusal| {
                let mut refusal = refusal.clone();
                refusal.detail = refusal.detail.as_deref().map(bounded_text);
                refusal
            });
            let message = match &refusal {
                Some(refusal) => Some(bounded_text(&refusal.message())),
                None => detail.map(bounded_text),
            };
            sqlx::query(
                "UPDATE routine_runs SET terminal_status = ?, terminal_reason = ?, reason_code_json = ?, launch_refusal = ?, terminal_observed_at = ?, session_status = NULL, updated_at = ?, scope_cessation_at = ? WHERE routine_run_id = ?"
            )
            .bind(status.as_str())
            .bind(message)
            .bind(reason.as_ref().map(encode_json).transpose()?)
            .bind(refusal.as_ref().map(encode_json).transpose()?)
            .bind(&time)
            .bind(&time)
            .bind(release_proven_scope.then_some(&time))
            .bind(id)
            .execute(&mut *connection).await?;
            super::automatic_admission::finish_admitted_event(connection, id, status).await?;
        }
    }
    Ok(Applied)
}

pub async fn record_terminal_outcome(
    pool: &SqlitePool,
    routine_run_id: &str,
    status: RoutineRunTerminalStatus,
    exit_code: Option<i32>,
    reason: &str,
    observed_at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE routine_runs
        SET terminal_status = ?, terminal_exit_code = ?, terminal_reason = ?,
            terminal_observed_at = ?, session_status = NULL, updated_at = ?
        WHERE routine_run_id = ? AND admission_json IS NULL
        "#,
    )
    .bind(status.as_str())
    .bind(exit_code)
    .bind(reason)
    .bind(observed_at)
    .bind(observed_at)
    .bind(routine_run_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Records a run whose launch was refused before its first prompt: it
/// failed with the refusal's reason.
pub async fn record_launch_refusal(
    pool: &SqlitePool,
    routine_run_id: &str,
    refusal: &RoutineLaunchRefusal,
    observed_at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE routine_runs
        SET terminal_status = ?, terminal_exit_code = NULL, terminal_reason = ?,
            terminal_observed_at = ?, session_status = NULL, updated_at = ?,
            launch_refusal = ?
        WHERE routine_run_id = ? AND admission_json IS NULL
        "#,
    )
    .bind(RoutineRunTerminalStatus::Failed.as_str())
    .bind(refusal.message())
    .bind(observed_at)
    .bind(observed_at)
    .bind(serde_json::to_string(refusal).unwrap_or_default())
    .bind(routine_run_id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn reconcile_agent_session(
    pool: &SqlitePool,
    routine_run_id: &str,
    source_session_id: &str,
    agent_session_id: &str,
    session_status: &str,
    observed_at: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        UPDATE routine_runs
        SET source_session_id = ?, agent_session_id = ?, session_status = ?, updated_at = ?
        WHERE routine_run_id = ? AND admission_json IS NULL
        "#,
    )
    .bind(source_session_id)
    .bind(agent_session_id)
    .bind(session_status)
    .bind(observed_at)
    .bind(routine_run_id)
    .execute(pool)
    .await?;
    Ok(())
}

const RUN_PROJECTION: &str = "routine_run_id, routine_id, owner_path, launch_id, source, source_session_id, agent_session_id, created_at, terminal_status, terminal_exit_code, terminal_reason, terminal_observed_at, session_status, launch_transport, terminal_choice, terminal_choice_detail, launch_refusal, trigger_type, definition_fingerprint, definition_json, updated_at, admission_json, operation_key, first_prompt_at, reason_code_json, execution_scope_json, scope_cessation_at";

pub async fn latest_run(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RoutineRunRow>, sqlx::Error> {
    latest_run_on(&mut *pool.acquire().await?, owner_path, routine_id).await
}

async fn latest_run_on(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RoutineRunRow>, sqlx::Error> {
    let row = sqlx::query(&format!(
        "SELECT {RUN_PROJECTION} FROM routine_runs WHERE owner_path = ? AND routine_id = ? ORDER BY created_at DESC, routine_run_id DESC LIMIT 1"
    ))
    .bind(owner_path)
    .bind(routine_id)
    .fetch_optional(connection)
    .await?;
    row.map(routine_run_from_row).transpose()
}

/// The latest run of one Routine as the shared run projection.
pub async fn latest_run_record(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<RoutineRunRecord>, RoutineStoreError> {
    Ok(latest_run(pool, owner_path, routine_id).await?)
}

/// The shared latest-run rule: a newer claim without an observed local
/// run contributes only its remote time. Do not infer a terminal outcome.
pub fn remote_claim_is_latest(
    remote: Option<&RemoteRoutineClaim>,
    local: Option<&RoutineRunRecord>,
) -> bool {
    remote.is_some_and(|claim| local.is_none_or(|run| claim.claimed_at > run.created_at))
}

/// One bounded, read-only page and its latest/skip projection from the same
/// SQLite snapshot. Scope and liveness come from the accepting host, never
/// from a current definition, a historic agent ID or a caller claim.
pub(super) async fn read_history_page<E: Into<super::lifecycle::ExecutionEvidence>>(
    pool: &SqlitePool,
    source: RoutineHistorySource,
    cursor: Option<&RoutineHistoryCursor>,
    limit: u32,
    is_live: impl Fn(&RoutineRunRecord) -> E,
) -> Result<RoutineHistoryPage, RoutineStoreError> {
    if !(1..=100).contains(&limit)
        || source.routine_id.is_empty()
        || source.project_id.is_empty()
        || source.machine_id.is_nil()
        || cursor.is_some_and(|cursor| {
            cursor.source != source
                || cursor.created_at.is_empty()
                || cursor.routine_run_id.is_empty()
        })
    {
        return Err(RoutineStoreError::General(
            "invalid Routine history page".into(),
        ));
    }
    let owner = &source.owner.owner_path;
    let id = &source.routine_id;
    let mut tx = pool.begin().await?;
    let latest_record = latest_run_on(&mut tx, owner, id).await?;
    let remote = latest_remote_claim_on(&mut tx, owner, id).await?;
    let latest_skip = latest_confirmed_skip_on(&mut tx, owner, id).await?;
    let rows = if let Some(cursor) = cursor {
        sqlx::query(&format!(
            "SELECT {RUN_PROJECTION} FROM routine_runs WHERE owner_path = ? AND routine_id = ? AND (created_at < ? OR (created_at = ? AND routine_run_id < ?)) ORDER BY created_at DESC, routine_run_id DESC LIMIT ?"
        ))
        .bind(owner)
        .bind(id)
        .bind(&cursor.created_at)
        .bind(&cursor.created_at)
        .bind(&cursor.routine_run_id)
        .bind(i64::from(limit) + 1)
        .fetch_all(&mut *tx)
        .await?
    } else {
        sqlx::query(&format!(
            "SELECT {RUN_PROJECTION} FROM routine_runs WHERE owner_path = ? AND routine_id = ? ORDER BY created_at DESC, routine_run_id DESC LIMIT ?"
        ))
        .bind(owner)
        .bind(id)
        .bind(i64::from(limit) + 1)
        .fetch_all(&mut *tx)
        .await?
    };
    tx.commit().await?;

    let remote_latest = remote_claim_is_latest(remote.as_ref(), latest_record.as_ref());
    let complete = rows.len() <= limit as usize;
    let entries = rows
        .into_iter()
        .take(limit as usize)
        .map(|row| project_history_entry(&source, routine_run_from_row(row)?, &is_live))
        .collect::<Result<Vec<_>, RoutineStoreError>>()?;
    // The first page and its latest reference must agree even when the
    // host's live Work changes immediately after the database snapshot.
    let latest_local = latest_record
        .map(|row| {
            entries
                .iter()
                .find(|entry| entry.routine_run_id == row.routine_run_id)
                .cloned()
                .map(Ok)
                .unwrap_or_else(|| project_history_entry(&source, row, &is_live))
        })
        .transpose()?;
    let latest = if remote_latest {
        Some(RoutineHistoryLatest::Remote {
            claimed_at: remote.expect("checked remote claim").claimed_at,
        })
    } else {
        latest_local.map(|run| RoutineHistoryLatest::Local { run: Box::new(run) })
    };
    let next_cursor = (!complete).then(|| {
        let last = entries.last().expect("positive page limit");
        RoutineHistoryCursor {
            source: source.clone(),
            created_at: last.created_at.clone(),
            routine_run_id: last.routine_run_id.clone(),
        }
    });
    Ok(RoutineHistoryPage {
        source,
        entries,
        latest,
        latest_skip,
        complete,
        next_cursor,
    })
}

fn project_history_entry<E: Into<super::lifecycle::ExecutionEvidence>>(
    source: &RoutineHistorySource,
    row: RoutineRunRecord,
    is_live: &impl Fn(&RoutineRunRecord) -> E,
) -> Result<RoutineHistoryEntry, RoutineStoreError> {
    if row.routine_id != source.routine_id
        || row.owner_path != source.owner.owner_path
        || row.admission.as_ref().is_some_and(|admission| {
            admission.project_id != source.project_id
                || admission.runtime.machine_id != source.machine_id
                || admission.owner != source.owner
        })
    {
        return Err(RoutineStoreError::General(
            "Routine history source mismatch".into(),
        ));
    }
    use super::lifecycle::RunState;
    let state = row.run_state(is_live(&row).into());
    let outcome = match state {
        RunState::Finished { outcome, .. } => Some(outcome),
        _ => None,
    };
    let live_state = match state {
        RunState::Starting => Some(RoutineRunLiveState::Running),
        RunState::Active(state) => Some(state),
        _ => None,
    };
    // A legacy record may retain a definition snapshot, but must not
    // pretend the current definition or serving participant admitted it.
    let legacy_definition = row
        .admission
        .is_none()
        .then(|| serde_json::from_str::<RoutineDefinition>(&row.definition_json).ok())
        .flatten();
    let action = row
        .admission
        .as_ref()
        .map(|admission| match admission.executor {
            RoutineExecutionAgent::Agent { .. } => RoutineActionType::RunAgent,
            RoutineExecutionAgent::Runtime => RoutineActionType::UpdateProperties,
        })
        .or_else(|| {
            legacy_definition
                .as_ref()
                .map(|definition| definition.action.kind())
        });
    let source_agent = (!row.source.is_empty()).then(|| row.source.clone());
    let executor = row
        .admission
        .as_ref()
        .map(|admission| admission.executor.clone())
        .or_else(|| {
            let actor_id = legacy_definition.as_ref()?.action.executor()?.to_owned();
            Some(RoutineExecutionAgent::Agent {
                actor_id,
                agent: source_agent.clone(),
            })
        });
    let session = (row.launch != RoutineRunLaunch::Runtime && !row.agent_session_id.is_empty())
        .then(|| RoutineHistorySession {
            launch_id: row.launch_id.clone(),
            agent_session_id: row.agent_session_id.clone(),
            source_session_id: row.source_session_id.clone(),
            launch: row.launch.clone(),
        });
    Ok(RoutineHistoryEntry {
        routine_run_id: row.routine_run_id,
        created_at: row.created_at,
        trigger_type: row.trigger_type,
        trigger: row
            .admission
            .as_ref()
            .map(|metadata| metadata.trigger.clone()),
        action,
        executor,
        source_agent,
        initiator: row
            .admission
            .as_ref()
            .map(|metadata| metadata.initiator.clone()),
        runtime: row.admission.as_ref().map(|metadata| metadata.runtime),
        session,
        first_prompt_at: row.first_prompt_at,
        outcome,
        live_state,
        terminal_observed_at: row.terminal_observed_at,
        reason_code: row.reason_code,
        reason: row.terminal_reason,
        refusal: row.launch_refusal,
    })
}

/// A run found by the launch identity of its session: the launch id the
/// session carries or, for an ACP launch whose prompt carries no launch
/// marker, the canonical catalog id the run recorded at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchedRun {
    pub launch_id: String,
    pub routine_id: String,
    pub owner_path: String,
    pub agent_session_id: String,
    pub launch: RoutineRunLaunch,
}

const LAUNCH_LOOKUP_CHUNK: usize = 500;

/// The runs launched as `launch_ids` or recorded for `agent_session_ids`,
/// once each.
pub async fn runs_by_launch_identity(
    pool: &SqlitePool,
    launch_ids: &[String],
    agent_session_ids: &[String],
) -> Result<Vec<LaunchedRun>, sqlx::Error> {
    let mut runs = runs_where(pool, "launch_id", launch_ids).await?;
    for run in runs_where(pool, "agent_session_id", agent_session_ids).await? {
        if !runs.iter().any(|known| known.launch_id == run.launch_id) {
            runs.push(run);
        }
    }
    Ok(runs)
}

async fn runs_where(
    pool: &SqlitePool,
    column: &'static str,
    values: &[String],
) -> Result<Vec<LaunchedRun>, sqlx::Error> {
    let mut runs = Vec::new();
    for chunk in values.chunks(LAUNCH_LOOKUP_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT launch_id, routine_id, owner_path, agent_session_id, launch_transport, \
             terminal_choice, terminal_choice_detail FROM routine_runs WHERE {column} IN ({placeholders}) AND COALESCE(launch_transport, '') <> 'runtime'"
        );
        let mut query = sqlx::query(&sql);
        for value in chunk {
            query = query.bind(value);
        }
        for row in query.fetch_all(pool).await? {
            runs.push(LaunchedRun {
                launch_id: row.try_get("launch_id")?,
                routine_id: row.try_get("routine_id")?,
                owner_path: row.try_get("owner_path")?,
                agent_session_id: row.try_get("agent_session_id")?,
                launch: launch_from_row(&row)?,
            });
        }
    }
    Ok(runs)
}

/// The definition name the newest run of one Routine was launched with.
pub async fn last_launched_name(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let definition_json = sqlx::query_scalar::<_, String>(
        r#"
        SELECT definition_json FROM routine_runs
        WHERE owner_path = ? AND routine_id = ?
        ORDER BY created_at DESC, routine_run_id DESC
        LIMIT 1
        "#,
    )
    .bind(owner_path)
    .bind(routine_id)
    .fetch_optional(pool)
    .await?;
    Ok(definition_json
        .and_then(|json| serde_json::from_str::<RoutineDefinition>(&json).ok())
        .and_then(|definition| definition.name))
}

fn decode_json<T: serde::de::DeserializeOwned>(
    json: Option<String>,
) -> Result<Option<T>, sqlx::Error> {
    json.map(|json| {
        serde_json::from_str(&json).map_err(|error| sqlx::Error::Decode(Box::new(error)))
    })
    .transpose()
}

fn routine_run_from_row(row: sqlx::sqlite::SqliteRow) -> Result<RoutineRunRow, sqlx::Error> {
    let terminal_text = row.try_get::<Option<String>, _>("terminal_status")?;
    let terminal_status = terminal_text
        .as_deref()
        .and_then(RoutineRunTerminalStatus::parse);
    let admission: Option<RoutineRunAdmission> = decode_json(row.try_get("admission_json")?)?;
    let operation_key = row
        .try_get::<Option<String>, _>("operation_key")?
        .map(|key| Uuid::parse_str(&key).map_err(|error| sqlx::Error::Decode(Box::new(error))))
        .transpose()?;
    let reason_code = decode_json(row.try_get("reason_code_json")?)?;
    let refusal_json = row.try_get::<Option<String>, _>("launch_refusal")?;
    let launch_refusal = if admission.is_some() {
        decode_json(refusal_json)?
    } else {
        // A legacy refusal this version cannot read is no refusal.
        refusal_json.and_then(|json| serde_json::from_str(&json).ok())
    };
    let record = RoutineRunRow {
        routine_run_id: row.try_get("routine_run_id")?,
        routine_id: row.try_get("routine_id")?,
        owner_path: row.try_get("owner_path")?,
        launch_id: row.try_get("launch_id")?,
        source: row.try_get("source")?,
        source_session_id: row.try_get("source_session_id")?,
        agent_session_id: row.try_get("agent_session_id")?,
        created_at: row.try_get("created_at")?,
        terminal_status,
        terminal_exit_code: row.try_get("terminal_exit_code")?,
        terminal_reason: row.try_get("terminal_reason")?,
        terminal_observed_at: row.try_get("terminal_observed_at")?,
        session_status: row.try_get("session_status")?,
        launch: launch_from_row(&row)?,
        launch_refusal,
        trigger_type: row.try_get("trigger_type")?,
        definition_fingerprint: row.try_get("definition_fingerprint")?,
        definition_json: row.try_get("definition_json")?,
        updated_at: row.try_get("updated_at")?,
        admission,
        operation_key,
        first_prompt_at: row.try_get("first_prompt_at")?,
        reason_code,
        execution_scope: decode_json(row.try_get("execution_scope_json")?)?,
        scope_cessation_at: row.try_get("scope_cessation_at")?,
    };
    if let Some(metadata) = &record.admission {
        let valid_scope = metadata.owner.owner_path == record.owner_path
            && metadata.trigger.as_str() == record.trigger_type
            && valid_manual_request(metadata, record.operation_key);
        let valid_lifecycle = match record.terminal_status {
            Some(status) => {
                valid_settlement(
                    status,
                    record.reason_code.as_ref(),
                    record.launch_refusal.as_ref(),
                ) && record.terminal_observed_at.is_some()
                    && record.session_status.is_none()
            }
            None => {
                terminal_text.is_none()
                    && record.terminal_observed_at.is_none()
                    && record.reason_code.is_none()
                    && record.launch_refusal.is_none()
                    && matches!(
                        record.session_status.as_deref(),
                        Some("running" | "requires_action")
                    )
            }
        };
        let valid_action = match &metadata.executor {
            RoutineExecutionAgent::Agent { agent, .. } => {
                record.launch == RoutineRunLaunch::Acp
                    && record.source == agent.as_deref().unwrap_or_default()
            }
            RoutineExecutionAgent::Runtime => {
                record.launch == RoutineRunLaunch::Runtime
                    && record.source.is_empty()
                    && record.agent_session_id.is_empty()
                    && record.source_session_id.is_none()
                    && record.first_prompt_at.is_none()
            }
        };
        let valid_boot_witness = metadata.boot_witness.as_ref().is_none_or(|witness| {
            witness.matches(
                metadata,
                &record.routine_id,
                &record.routine_run_id,
                Some(&record.launch_id),
            )
        });
        let valid_execution_scope = metadata
            .execution_scope_id
            .is_none_or(|id| !id.is_nil() && record.launch == RoutineRunLaunch::Acp)
            && record.execution_scope.as_ref().is_none_or(|scope| {
                scope.valid()
                    && metadata.execution_scope_id == Some(scope.id)
                    && metadata
                        .boot_witness
                        .as_ref()
                        .is_some_and(|boot| boot.matches_execution_scope(scope))
            });
        let valid_scope_cessation = record
            .scope_cessation_at
            .as_deref()
            .is_none_or(|released| valid_scope_release_time(&record, released));
        if !(valid_scope
            && valid_lifecycle
            && valid_action
            && valid_boot_witness
            && valid_execution_scope
            && valid_scope_cessation)
        {
            return Err(sqlx::Error::Protocol(
                "invalid durable Routine run record".into(),
            ));
        }
    } else if record.execution_scope.is_some()
        || record.scope_cessation_at.is_some()
        || record.operation_key.is_some()
        || record.first_prompt_at.is_some()
        || record.reason_code.is_some()
        || record.launch == RoutineRunLaunch::Runtime
    {
        // New-record evidence without its metadata is not a legacy row.
        return Err(sqlx::Error::Protocol(
            "missing durable Routine run admission".into(),
        ));
    }
    Ok(record)
}

fn launch_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<RoutineRunLaunch, sqlx::Error> {
    Ok(RoutineRunLaunch::from_columns(
        row.try_get::<Option<String>, _>("launch_transport")?
            .as_deref(),
        row.try_get::<Option<String>, _>("terminal_choice")?
            .as_deref(),
        row.try_get("terminal_choice_detail")?,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use tempfile::tempdir;

    use super::*;
    use crate::routines::model::{
        RoutineDiagnostic, RoutineItem, RoutineLiveEvidence, RoutineOwnerDescriptor,
        RoutineTerminalChoice,
    };
    use crate::routines::storage;

    async fn routines_pool(path: &std::path::Path) -> SqlitePool {
        storage::open_pool(path, false).await.unwrap().pool
    }

    fn snapshot(owner_path: &str, items: Vec<RoutineItem>) -> RoutineCatalogSnapshot {
        RoutineCatalogSnapshot {
            owner: RoutineOwnerDescriptor {
                kind: RoutineOwnerKind::Collection,
                space_id: "root".into(),
                owner_path: owner_path.into(),
            },
            routines: items,
            diagnostics: vec![RoutineDiagnostic::new("catalog", "diagnostic")],
            catalog_fingerprint: "catalog".into(),
            refreshed_at: "2026-08-06T00:00:00Z".into(),
        }
    }

    fn item(id: &str) -> RoutineItem {
        RoutineItem {
            routine_id: Some(id.into()),
            portable_id: Some("01arz3ndektsv4rrffq69g5fav".into()),
            filename: format!("{id}.md"),
            path: format!("tasks/.routines/{id}.md"),
            name: id.into(),
            name_conflict: None,
            description: None,
            enabled: None,
            trigger_type: None,
            trigger_summary: None,
            action_type: None,
            action_summary: None,
            executor: None,
            last_run_at: None,
            last_run_origin: None,
            next_run_at: None,
            last_run: None,
            fingerprint: format!("fingerprint:{id}"),
            execution_fingerprint: format!("execution:{id}"),
            definition: None,
            diagnostics: Vec::new(),
        }
    }

    async fn owner_routine_ids(pool: &SqlitePool, owner_path: &str) -> Vec<Option<String>> {
        read_owner_rows_json(pool, owner_path)
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                serde_json::from_str::<RoutineItem>(&row)
                    .unwrap()
                    .routine_id
            })
            .collect()
    }

    #[tokio::test]
    async fn owner_replace_is_transactional_and_does_not_touch_siblings() {
        let temp = tempdir().unwrap();
        let pool = routines_pool(&temp.path().join("routines.db")).await;

        replace_catalog_snapshot(&pool, &snapshot("tasks", vec![item("one"), item("two")]))
            .await
            .unwrap();
        replace_catalog_snapshot(&pool, &snapshot("notes", vec![item("sibling")]))
            .await
            .unwrap();
        let mut invalid = item("invalid");
        invalid.routine_id = None;
        invalid.portable_id = None;
        replace_catalog_snapshot(&pool, &snapshot("tasks", vec![item("current"), invalid]))
            .await
            .unwrap();

        assert_eq!(
            owner_routine_ids(&pool, "tasks").await,
            vec![Some("current".into())]
        );
        assert_eq!(owner_routine_ids(&pool, "notes").await.len(), 1);
    }

    #[tokio::test]
    async fn event_queue_is_ordered_and_one_active_per_routine() {
        let temp = tempdir().unwrap();
        let pool = routines_pool(&temp.path().join("routines.db")).await;
        for (queue_key, routine_id, item_path, observed_at) in [
            (
                "second",
                "routine-a",
                "tasks/two.md",
                "2026-08-08T00:00:02Z",
            ),
            ("first", "routine-a", "tasks/one.md", "2026-08-08T00:00:01Z"),
            (
                "other",
                "routine-b",
                "tasks/three.md",
                "2026-08-08T00:00:03Z",
            ),
        ] {
            sqlx::query("INSERT INTO routine_event_queue (queue_key, event_key, owner_path, routine_id, definition_fingerprint, event_type, entry_path, payload_json, observed_at, state) VALUES (?, ?, 'tasks', ?, 'fp', 'collection.field_changed', ?, '{}', ?, 'pending')")
                .bind(queue_key)
                .bind(queue_key)
                .bind(routine_id)
                .bind(item_path)
                .bind(observed_at)
                .execute(&pool)
                .await
                .unwrap();
        }

        let first = next_pending_event(&pool, "tasks").await.unwrap().unwrap();
        assert_eq!(first.queue_key, "first");
        assert!(activate_event(&pool, "first", "run-first").await.unwrap());
        let next = next_pending_event(&pool, "tasks").await.unwrap().unwrap();
        assert_eq!(next.queue_key, "other");
        finish_event(&pool, "first", "completed").await.unwrap();
        assert_eq!(
            next_pending_event(&pool, "tasks")
                .await
                .unwrap()
                .unwrap()
                .queue_key,
            "second"
        );
    }

    #[tokio::test]
    async fn schedule_checkpoint_and_claim_evidence_are_durable() {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("routines.db");
        let pool = routines_pool(&db_path).await;

        write_schedule_state(
            &pool,
            ".",
            "routine-one",
            "fingerprint",
            "2026-08-07T09:00:00Z",
            "2026-08-08T09:00:00Z",
        )
        .await
        .unwrap();
        assert!(
            claim_local_run(
                &pool,
                "slot-one",
                "routine-one",
                "2026-08-07T09:00:00Z",
                "2026-08-07T09:05:00Z",
            )
            .await
            .unwrap()
        );
        assert!(
            !claim_local_run(
                &pool,
                "slot-one",
                "routine-one",
                "2026-08-07T09:00:01Z",
                "2026-08-07T09:05:01Z",
            )
            .await
            .unwrap()
        );
        record_remote_claim(
            &pool,
            ".",
            "routine-one",
            "slot-remote",
            "fingerprint",
            "device-two",
            "2026-08-07T10:00:00Z",
        )
        .await
        .unwrap();

        pool.close().await;
        let reopened = storage::reopen_current_pool(&db_path).await.unwrap();
        assert_eq!(
            schedule_state(&reopened, ".", "routine-one")
                .await
                .unwrap()
                .unwrap()
                .next_run_at,
            "2026-08-08T09:00:00Z"
        );
        assert_eq!(
            latest_remote_claim(&reopened, ".", "routine-one")
                .await
                .unwrap()
                .unwrap()
                .claimed_by,
            "device-two"
        );
    }

    fn new_run<'a>(id: &'a str, launch: &'a RoutineRunLaunch) -> NewRoutineRun<'a> {
        NewRoutineRun {
            routine_run_id: id,
            routine_id: "routine-one",
            owner_path: ".",
            trigger_type: "schedule",
            definition_fingerprint: "fingerprint",
            definition_json: "{}",
            launch_id: id,
            source: "codex",
            source_session_id: Some("source-one"),
            agent_session_id: "codex:source-one",
            created_at: id,
            launch,
        }
    }

    #[tokio::test]
    async fn run_launch_transport_and_terminal_reason_round_trip() {
        let temp = tempdir().unwrap();
        let pool = routines_pool(&temp.path().join("routines.db")).await;
        let launches = [
            RoutineRunLaunch::Acp,
            RoutineRunLaunch::Terminal {
                reason: Some(RoutineTerminalChoice::AcpFailedBeforePrompt),
                detail: Some("the agent refused mode".into()),
            },
            RoutineRunLaunch::Terminal {
                reason: None,
                detail: None,
            },
        ];
        for (index, launch) in launches.iter().enumerate() {
            let id = format!("2026-10-05T10:00:0{index}Z");
            create_run(&pool, new_run(&id, launch)).await.unwrap();
            let latest = latest_run_record(&pool, ".", "routine-one")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&latest.launch, launch);
        }
    }

    #[tokio::test]
    async fn a_refused_launch_is_a_failed_run_whose_reference_carries_the_refusal() {
        use crate::agent_actors::executor::ExecutorSource;
        use crate::routines::model::RoutineLaunchRefusalReason;
        let temp = tempdir().unwrap();
        let pool = routines_pool(&temp.path().join("routines.db")).await;
        let id = "2026-11-01T10:00:00Z";
        create_run(&pool, new_run(id, &RoutineRunLaunch::Acp))
            .await
            .unwrap();
        let refusal = RoutineLaunchRefusal::new(
            RoutineLaunchRefusalReason::SettingNotDeclared,
            Some(ExecutorSource::Binding),
            Some("codex".into()),
        )
        .with_value("model", "gpt-5.6");
        record_launch_refusal(&pool, id, &refusal, id)
            .await
            .unwrap();

        let run = latest_run_record(&pool, ".", "routine-one")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run.terminal_status, Some(RoutineRunTerminalStatus::Failed));
        assert_eq!(run.terminal_reason, Some(refusal.message()));
        assert_eq!(run.launch_refusal.as_ref(), Some(&refusal));
        let reference = run.to_ref(&RoutineLiveEvidence::default());
        assert!(!reference.active);
        assert_eq!(reference.refusal, Some(refusal));
    }

    #[tokio::test]
    async fn a_store_without_launch_columns_opens_and_reads_terminal_runs() {
        let temp = tempdir().unwrap();
        let db_path = temp.path().join("routines.db");
        let pool = routines_pool(&db_path).await;
        for index in [
            "idx_routine_runs_operation_key",
            "idx_routine_runs_unsettled",
        ] {
            sqlx::query(&format!("DROP INDEX {index}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        for column in [
            "launch_transport",
            "terminal_choice",
            "terminal_choice_detail",
            "launch_refusal",
            "admission_json",
            "operation_key",
            "first_prompt_at",
            "reason_code_json",
            "execution_scope_json",
            "scope_cessation_at",
        ] {
            sqlx::query(&format!("ALTER TABLE routine_runs DROP COLUMN {column}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query(
            r#"INSERT INTO routine_runs (
                routine_run_id, routine_id, owner_path, trigger_type,
                definition_fingerprint, definition_json, launch_id, pty_id, source,
                agent_session_id, created_at, updated_at
            ) VALUES ('run-old', 'routine-one', '.', 'manual', 'fingerprint', '{}',
                'launch-old', 'pty-old', 'codex', 'codex:launch:launch-old',
                '2026-09-01T10:00:00Z', '2026-09-01T10:00:00Z')"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let pool = routines_pool(&db_path).await;
        let old = latest_run_record(&pool, ".", "routine-one")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            old.launch,
            RoutineRunLaunch::Terminal {
                reason: None,
                detail: None,
            }
        );
        // Its terminal ended with the app that ran it.
        assert!(
            !old.blocks_relaunch(&RoutineLiveEvidence::new(HashSet::from([
                "run-old".to_string()
            ])))
        );
        create_run(
            &pool,
            new_run("2026-10-05T10:00:00Z", &RoutineRunLaunch::Acp),
        )
        .await
        .unwrap();
        assert_eq!(
            latest_run_record(&pool, ".", "routine-one")
                .await
                .unwrap()
                .unwrap()
                .launch,
            RoutineRunLaunch::Acp
        );
    }

    #[tokio::test]
    async fn legacy_acp_history_cannot_block_a_relaunch() {
        let temp = tempdir().unwrap();
        let pool = routines_pool(&temp.path().join("routines.db")).await;
        let id = "2026-10-05T10:00:00Z";
        create_run(&pool, new_run(id, &RoutineRunLaunch::Acp))
            .await
            .unwrap();
        reconcile_agent_session(&pool, id, "source-one", "codex:source-one", "active", id)
            .await
            .unwrap();
        let run = latest_run_record(&pool, ".", "routine-one")
            .await
            .unwrap()
            .unwrap();
        let live = RoutineLiveEvidence::new(HashSet::from([id.to_string()]));
        assert!(!run.blocks_relaunch(&live));
        assert!(!run.to_ref(&live).active);
        assert!(!run.blocks_relaunch(&RoutineLiveEvidence::default()));

        reconcile_agent_session(&pool, id, "source-one", "codex:source-one", "done", id)
            .await
            .unwrap();
        let done = latest_run_record(&pool, ".", "routine-one")
            .await
            .unwrap()
            .unwrap();
        assert!(!done.blocks_relaunch(&live));
    }
}

#[cfg(test)]
#[path = "run_record_tests.rs"]
mod run_record_tests;
