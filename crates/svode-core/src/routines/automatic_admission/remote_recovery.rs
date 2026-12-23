//! Recovery of an exact prior remote claim before the run row existed.
use super::super::model::RoutineRunLaunch;
use super::*;
use crate::git::access::{PreparedRoutineRepository, RoutineClaimObservation};
use std::path::{Path, PathBuf};

/// Preserve the original durable event's immutable payload while checking
/// the existing queue transition. The executionRunId is the only payload
/// field the existing activation writer may add.
#[derive(PartialEq)]
pub(super) struct PriorPropertyEvent {
    space: PathBuf,
    payload: serde_json::Value,
    observed_at: String,
}

impl PriorPropertyEvent {
    async fn read(
        connection: &mut SqliteConnection,
        request: &AutomaticAdmission,
        space: &Path,
        state: &str,
        run: Option<&str>,
    ) -> Result<Option<Self>, RoutineStoreError> {
        let Some(queue_key) = request.queue_key() else {
            return Ok(None);
        };
        let Some((payload, observed_at)) = sqlx::query_as::<_, (String, String)>(
            "SELECT payload_json, observed_at FROM routine_event_queue WHERE queue_key = ? AND state = ?",
        )
        .bind(queue_key)
        .bind(state)
        .fetch_optional(connection)
        .await?
        else {
            return Ok(None);
        };
        let event: super::super::observation::CollectionEventPayload = decode(&payload)?;
        if event.execution_run_id.as_deref() != run
            || !event_source_matches(&event, &observed_at, space)
            || !property_event_items_match(&event)
        {
            return Ok(None);
        }
        let mut payload: serde_json::Value = decode(&payload)?;
        let Some(object) = payload.as_object_mut() else {
            return Ok(None);
        };
        object.remove("executionRunId");
        Ok(Some(Self {
            space: space.to_owned(),
            payload,
            observed_at,
        }))
    }

    pub(super) async fn matches(
        &self,
        connection: &mut SqliteConnection,
        request: &AutomaticAdmission,
        state: &str,
        run: Option<&str>,
    ) -> Result<bool, RoutineStoreError> {
        Ok(Self::read(connection, request, &self.space, state, run)
            .await?
            .as_ref()
            == Some(self))
    }
}

async fn pending_for_scope(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
) -> Result<Option<JournalRow>, RoutineStoreError> {
    let mut rows = sqlx::query(&format!(
        "SELECT {JOURNAL_PROJECTION} FROM routine_automatic_admissions WHERE owner_path = ? AND routine_id = ? AND phase IN ('prepared', 'intent') LIMIT 2"
    ))
    .bind(owner_path)
    .bind(routine_id)
    .fetch_all(connection)
    .await?;
    if rows.len() > 1 {
        return Err(invalid("ambiguous prior remote intents"));
    }
    rows.pop().map(journal_row).transpose()
}

async fn remote_claim_absent(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
) -> Result<bool, RoutineStoreError> {
    Ok(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM routine_remote_claims WHERE run_key = ?)",
    )
    .bind(request.run_key())
    .fetch_one(connection)
    .await?)
}

pub(super) async fn exact_pending_before_row(
    connection: &mut SqliteConnection,
    row: &JournalRow,
    expected: ExpectedRemoteResolution<'_>,
    candidate: &RoutineClaimAttempt,
) -> Result<bool, RoutineStoreError> {
    let request = expected.request;
    if (request.admission.executor == RoutineExecutionAgent::Runtime)
        != expected.prior_property_event.is_some()
        || row.run_id.is_some()
        || row.attempt.as_ref() != Some(candidate)
        || row.intent.as_ref() != Some(request)
        || !matches!(row.phase.as_str(), "prepared" | "intent")
    {
        return Ok(false);
    }
    // Read the exact scoped pending key through its unique-index owner.
    // The existing no-effect conflict reader checks every relevant
    // run/launch and all pending intents except this already-validated one.
    Ok(
        pending_for_scope(connection, request.owner_path(), request.routine_id())
            .await?
            .is_some_and(|own| own.phase == row.phase && own.attempt.as_ref() == Some(candidate))
            && operational::candidate_absent_except_pending(
                connection,
                request.owner_path(),
                request.routine_id(),
                &request.routine_run_id,
                request.launch_id.as_deref(),
                Some(request.run_key()),
            )
            .await?
            && remote_claim_absent(connection, request).await?
            && expected.event_matches(connection, "pending", None).await?,
    )
}

pub(super) async fn exact_unsubmitted_no_effect(
    connection: &mut SqliteConnection,
    expected: ExpectedRemoteResolution<'_>,
) -> Result<bool, RoutineStoreError> {
    let request = expected.request;
    Ok(
        (request.admission.executor == RoutineExecutionAgent::Runtime)
            == expected.prior_property_event.is_some()
            && journal_by_key(connection, request.run_key())
                .await?
                .is_none()
            && operational::candidate_absent(
                connection,
                request.owner_path(),
                request.routine_id(),
                &request.routine_run_id,
                request.launch_id.as_deref(),
            )
            .await?
            && remote_claim_absent(connection, request).await?
            && coordination_is_current(connection, request).await?
            && expected.event_matches(connection, "pending", None).await?,
    )
}

/// The already-existing recovery settlement is an ordinary Failed outcome.
/// Its exact admitted (never permitted) journal, winner and immutable row
/// prove pre-action settlement, not cessation of a bound process scope or
/// permission for a property mutation.
pub(super) async fn exact_recovered_win(
    connection: &mut SqliteConnection,
    recovery: ExpectedRemoteResolution<'_>,
    proof: &RoutineClaimProof,
    record: &RoutineRunRecord,
) -> Result<bool, RoutineStoreError> {
    let request = recovery.request;
    let Some(journal) = journal_by_key(connection, request.run_key()).await? else {
        return Ok(false);
    };
    operational::validate_inventory_admission(record)?;
    let expected = remote_claim::ExpectedRemoteAutomatic {
        request,
        proof,
        record,
    };
    Ok(journal.phase == "admitted"
        && match request.admission.executor {
            RoutineExecutionAgent::Agent { .. } => record.launch == RoutineRunLaunch::Acp,
            RoutineExecutionAgent::Runtime => {
                record.launch == RoutineRunLaunch::Runtime
                    && recovery.prior_property_event.is_some()
                    && definitive_property_settlement(connection, record).await?
            }
        }
        && record.terminal_status == Some(RoutineRunTerminalStatus::Failed)
        && record.reason_code == Some(RoutineRunReasonCode::DispatchFailed)
        && record.terminal_reason.as_deref() == Some(BEFORE_ACTION_FAILURE_DETAIL)
        && record.terminal_observed_at.as_ref() == Some(&record.updated_at)
        && record.session_status.is_none()
        && record.first_prompt_at.is_none()
        && record.source_session_id.is_none()
        && record.launch_refusal.is_none()
        && record.terminal_exit_code.is_none()
        && expected.matches_claim(connection, &journal, record).await?
        && remote_claim::resolved_coordination_state(connection, request, true, "failed").await?
        && recovery
            .event_matches(connection, "failed", Some(&record.routine_run_id))
            .await?)
}

enum RecoveredOutcome {
    NeverSubmitted,
    Lost(RoutineClaimProof),
    Won(RoutineClaimProof, Box<RoutineRunRecord>),
}

pub(in crate::routines) struct RecoveredClaim {
    request: AutomaticAdmission,
    candidate: RoutineClaimAttempt,
    outcome: RecoveredOutcome,
    property_event: Option<PriorPropertyEvent>,
}

impl RecoveredClaim {
    async fn readback(&self, pool: &SqlitePool) -> Result<bool, RoutineStoreError> {
        let mut transaction = pool.begin().await?;
        let expected = ExpectedRemoteResolution {
            request: &self.request,
            prior_property_event: self.property_event.as_ref(),
        };
        let confirmed = match &self.outcome {
            RecoveredOutcome::NeverSubmitted => {
                exact_unsubmitted_no_effect(&mut transaction, expected).await?
            }
            RecoveredOutcome::Lost(proof) => {
                proof.candidate() == &self.candidate
                    && remote_claim::exact_resolved_loss(&mut transaction, &self.request, proof)
                        .await?
                    && expected
                        .event_matches(&mut transaction, "completed", None)
                        .await?
            }
            RecoveredOutcome::Won(proof, record) => {
                proof.candidate() == &self.candidate
                    && operational::run_by_id(&mut transaction, &self.request.routine_run_id)
                        .await?
                        .as_ref()
                        == Some(record.as_ref())
                    && exact_recovered_win(&mut transaction, expected, proof, record).await?
            }
        };
        transaction.commit().await?;
        Ok(confirmed)
    }
}

/// Derive the recovery candidate from the original verified store, never
/// from a request or a remote response. The repository owner validates the
/// same actual source/access identity before and around the existing writer.
/// Both the previous startup path and the addressed store use the same
/// exact intent, retained Git history, and transactional readback.
pub(in crate::routines) async fn reconcile_remote(
    pool: &SqlitePool,
    owner_path: &str,
    routine_id: &str,
    space: &Path,
    repository: &PreparedRoutineRepository<'_>,
    authorize: impl FnOnce(&AutomaticAdmission) -> Result<bool, RoutineStoreError>,
    recheck: impl Fn() -> Result<(), RoutineStoreError> + Sync,
    recheck_owner: impl Fn(&AutomaticAdmission) -> Result<(), RoutineStoreError> + Sync,
) -> Result<Option<RecoveredClaim>, RoutineStoreError> {
    recheck()?;
    let mut read = pool.begin().await?;
    let Some(row) = pending_for_scope(&mut read, owner_path, routine_id).await? else {
        return Ok(None);
    };
    let request = row
        .intent
        .as_ref()
        .ok_or_else(|| invalid("missing prior remote intent"))?;
    let candidate = row
        .attempt
        .as_ref()
        .ok_or_else(|| invalid("missing prior remote candidate"))?;
    if !authorize(request)? || !coordination_is_current(&mut read, request).await? {
        return Ok(None);
    }
    let property_event = if request.admission.executor == RoutineExecutionAgent::Runtime {
        let Some(event) =
            PriorPropertyEvent::read(&mut read, request, space, "pending", None).await?
        else {
            return Ok(None);
        };
        Some(event)
    } else {
        None
    };
    let recovery = ExpectedRemoteResolution {
        request,
        prior_property_event: property_event.as_ref(),
    };
    if !exact_pending_before_row(&mut read, &row, recovery, candidate).await? {
        return Ok(None);
    }
    read.commit().await?;
    let verify = || async {
        recheck_owner(request)?;
        recheck()?;
        if !repository
            .verify_current(Some(candidate))
            .await
            .map_err(|_| invalid("unverified prior remote repository"))?
        {
            return Err(invalid("prior remote repository changed"));
        }
        recheck()?;
        recheck_owner(request)?;
        Ok(())
    };
    verify().await?;
    let ended = EndedRoutineOwner {
        owner: request.admission.runtime,
    };
    let outcome = if row.phase == "prepared" {
        if !recover_unsubmitted_claim_inner(pool, candidate, ended, Some(recovery), &verify).await?
        {
            return Ok(None);
        }
        RecoveredOutcome::NeverSubmitted
    } else {
        let RoutineClaimObservation::Proven(proof) = repository
            .observe_candidate(candidate)
            .await
            .map_err(|_| invalid("cannot observe prior remote claim"))?
        else {
            return Ok(None);
        };
        if proof.candidate() != candidate {
            return Ok(None);
        }
        recheck()?;
        let (result, loss, property) = resolve_remote_automatic_inner(
            pool,
            &proof,
            RemoteClaimResolver::Recovery(ended),
            Utc::now(),
            Some(recovery),
            &verify,
        )
        .await?;
        match (result, loss, property) {
            (AutomaticAdmitResult::Consumed, true, None) if !proof.won() => {
                RecoveredOutcome::Lost(*proof)
            }
            (AutomaticAdmitResult::Admitted(record), false, None) if proof.won() => {
                RecoveredOutcome::Won(*proof, record)
            }
            _ => return Err(invalid("unverified prior remote resolution")),
        }
    };
    let recovered = RecoveredClaim {
        request: request.clone(),
        candidate: candidate.clone(),
        outcome,
        property_event,
    };
    verify().await?;
    if !recovered.readback(pool).await? {
        return Err(invalid("exact prior remote recovery readback failed"));
    }
    verify().await?;
    Ok(Some(recovered))
}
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
