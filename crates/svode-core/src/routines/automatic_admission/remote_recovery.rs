//! Recovery of an exact prior remote ACP claim before the run row existed.
//! This is not a route to CAS permission, action permission or scope release.

use super::super::{
    boot_witness::LocalBootObservation,
    model::{RoutineActionType, RoutineRunLaunch},
    operational::DiscoveryRunIdentity,
    store_state::DatabaseIncarnation,
};
use super::*;
use crate::git::access::{PreparedRoutineRepository, RoutineClaimObservation};
use uuid::Uuid;

fn matches_prior(
    request: &AutomaticAdmission,
    expected: &DiscoveryRunIdentity<'_>,
    observation: LocalBootObservation,
) -> bool {
    expected.action == RoutineActionType::RunAgent
        && expected.execution_scope_id.is_some()
        && expected.property_owner_boot_witness.is_none()
        && request.admission.project_id == expected.project_id
        && &request.admission.owner == expected.owner
        && request.routine_id == expected.routine_id
        && request.routine_run_id == expected.run_id
        && request.admission.runtime == expected.runtime
        && request.admission.execution_scope_id == expected.execution_scope_id
        && request.admission.property_owner_boot_witness.is_none()
        && super::super::parser::execution_fingerprint(&request.definition)
            == request.definition_fingerprint
        && matches!(
            request.admission.executor,
            RoutineExecutionAgent::Agent { agent: Some(_), .. }
        )
        && request
            .admission
            .boot_witness
            .as_ref()
            .is_some_and(|witness| {
                witness.matches_prior_admission_boot(
                    &request.admission,
                    &request.routine_id,
                    &request.routine_run_id,
                    request.launch_id.as_deref(),
                    expected.physical,
                    observation,
                )
            })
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
    request: &AutomaticAdmission,
    candidate: &RoutineClaimAttempt,
) -> Result<bool, RoutineStoreError> {
    if row.run_id.is_some()
        || row.attempt.as_ref() != Some(candidate)
        || row.intent.as_ref() != Some(request)
        || !matches!(row.phase.as_str(), "prepared" | "intent")
    {
        return Ok(false);
    }
    // Read the exact scoped pending key through its unique-index owner.
    // The existing marked no-effect conflict reader checks every relevant
    // run/launch and all pending intents except this already-validated one.
    Ok(
        pending_for_scope(connection, request.owner_path(), request.routine_id())
            .await?
            .is_some_and(|own| own.phase == row.phase && own.attempt.as_ref() == Some(candidate))
            && operational::marked_candidate_absent_except_pending(
                connection,
                request.owner_path(),
                request.routine_id(),
                &request.routine_run_id,
                request.launch_id.as_deref(),
                Some(request.run_key()),
            )
            .await?
            && remote_claim_absent(connection, request).await?,
    )
}

pub(super) async fn exact_unsubmitted_no_effect(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
) -> Result<bool, RoutineStoreError> {
    Ok(journal_by_key(connection, request.run_key())
        .await?
        .is_none()
        && operational::marked_candidate_absent(
            connection,
            request.owner_path(),
            request.routine_id(),
            &request.routine_run_id,
            request.launch_id.as_deref(),
        )
        .await?
        && remote_claim_absent(connection, request).await?
        && coordination_is_current(connection, request).await?)
}

/// The already-existing recovery settlement is an ordinary Failed outcome.
/// Its exact admitted (never permitted) journal, winner and immutable row
/// prove pre-action settlement, not cessation of a bound process scope.
pub(super) async fn exact_recovered_win(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
    proof: &RoutineClaimProof,
    record: &RoutineRunRecord,
) -> Result<bool, RoutineStoreError> {
    let Some(journal) = journal_by_key(connection, request.run_key()).await? else {
        return Ok(false);
    };
    operational::validate_inventory_admission(record)?;
    let expected = remote_marked::ExpectedRemoteAutomatic {
        request,
        proof,
        record,
    };
    Ok(journal.phase == "admitted"
        && record.launch == RoutineRunLaunch::Acp
        && record.terminal_status == Some(RoutineRunTerminalStatus::Failed)
        && record.reason_code == Some(RoutineRunReasonCode::DispatchFailed)
        && record.terminal_reason.as_deref() == Some(BEFORE_ACTION_FAILURE_DETAIL)
        && record.terminal_observed_at.as_ref() == Some(&record.updated_at)
        && record.session_status.is_none()
        && record.first_prompt_at.is_none()
        && record.source_session_id.is_none()
        && record.launch_refusal.is_none()
        && record.terminal_exit_code.is_none()
        && record.execution_scope.is_none()
        && record.scope_cessation_at.is_none()
        && expected
            .matches_identity(connection, &journal, record)
            .await?
        && remote_marked::resolved_coordination_state(connection, request, true, "failed").await?)
}

enum RecoveredOutcome {
    NeverSubmitted,
    Lost(RoutineClaimProof),
    Won(RoutineClaimProof, Box<RoutineRunRecord>),
}

/// Committed proof tied to the exact original pending attempt and marker.
/// Constructible only from this operation, not from an absent journal or
/// a terminal row encountered on a later startup.
pub struct PriorRemoteRecovery {
    database: DatabaseIncarnation,
    intent_id: Uuid,
    request: AutomaticAdmission,
    candidate: RoutineClaimAttempt,
    outcome: RecoveredOutcome,
}

impl PriorRemoteRecovery {
    pub fn matches_marker(
        &self,
        database: DatabaseIncarnation,
        intent_id: Uuid,
        expected: &DiscoveryRunIdentity<'_>,
        observation: LocalBootObservation,
    ) -> bool {
        self.database == database
            && self.intent_id == intent_id
            && matches_prior(&self.request, expected, observation)
    }

    async fn readback(&self, pool: &SqlitePool) -> Result<bool, RoutineStoreError> {
        let mut transaction = pool.begin().await?;
        let confirmed = match &self.outcome {
            RecoveredOutcome::NeverSubmitted => {
                exact_unsubmitted_no_effect(&mut transaction, &self.request).await?
            }
            RecoveredOutcome::Lost(proof) => {
                proof.candidate() == &self.candidate
                    && remote_marked::exact_resolved_loss(&mut transaction, &self.request, proof)
                        .await?
            }
            RecoveredOutcome::Won(proof, record) => {
                proof.candidate() == &self.candidate
                    && operational::run_by_id(&mut transaction, &self.request.routine_run_id)
                        .await?
                        .as_ref()
                        == Some(record.as_ref())
                    && exact_recovered_win(&mut transaction, &self.request, proof, record).await?
            }
        };
        transaction.commit().await?;
        Ok(confirmed)
    }
}

/// Derive the recovery candidate from the original verified store, never
/// from a request or a remote response. The repository owner validates the
/// same actual source/access identity before and around the existing writer.
pub(in crate::routines) async fn recover_prior_remote(
    pool: &SqlitePool,
    database: DatabaseIncarnation,
    intent_id: Uuid,
    expected: &DiscoveryRunIdentity<'_>,
    observation: LocalBootObservation,
    repository: &PreparedRoutineRepository<'_>,
    recheck: impl Fn() -> Result<(), RoutineStoreError>,
) -> Result<Option<PriorRemoteRecovery>, RoutineStoreError> {
    recheck()?;
    let mut read = pool.begin().await?;
    let Some(row) =
        pending_for_scope(&mut read, &expected.owner.owner_path, expected.routine_id).await?
    else {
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
    validate_marked_automatic_request(request)?;
    if !matches_prior(request, expected, observation)
        || !exact_pending_before_row(&mut read, &row, request, candidate).await?
        || !coordination_is_current(&mut read, request).await?
    {
        return Ok(None);
    }
    read.commit().await?;
    let verify = async || {
        recheck()?;
        if !repository
            .verify_current(Some(candidate))
            .await
            .map_err(|_| invalid("unverified prior remote repository"))?
        {
            return Err(invalid("prior remote repository changed"));
        }
        recheck()
    };
    verify().await?;
    let ended = EndedRoutineOwner {
        owner: request.admission.runtime,
    };
    let outcome = if row.phase == "prepared" {
        if !recover_unsubmitted_claim_inner(pool, candidate, ended, Some(request), &verify).await? {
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
            Some(request),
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
    let recovered = PriorRemoteRecovery {
        database,
        intent_id,
        request: request.clone(),
        candidate: candidate.clone(),
        outcome,
    };
    verify().await?;
    if !recovered.readback(pool).await? {
        return Err(invalid("exact prior remote recovery readback failed"));
    }
    verify().await?;
    Ok(Some(recovered))
}
