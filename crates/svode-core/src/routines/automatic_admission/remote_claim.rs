//! Verify durable Git winners and their coordination state.
use super::*;
pub(in crate::routines) struct ExpectedRemoteAutomatic<'a> {
    pub(super) request: &'a AutomaticAdmission,
    pub(super) proof: &'a RoutineClaimProof,
    pub(super) record: &'a RoutineRunRecord,
}

impl ExpectedRemoteAutomatic<'_> {
    pub(super) async fn matches(
        &self,
        connection: &mut SqliteConnection,
        row: &JournalRow,
        record: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        Ok(self.matches_identity(connection, row, record).await?
            && resolved_coordination_matches(connection, self.request, true).await?)
    }

    pub(super) async fn matches_identity(
        &self,
        connection: &mut SqliteConnection,
        row: &JournalRow,
        record: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        self.matches_claim(connection, row, record).await
    }

    /// The immutable claim is shared with recovery of unrequests.
    /// This readback cannot grant live action permission.
    pub(super) async fn matches_claim(
        &self,
        connection: &mut SqliteConnection,
        row: &JournalRow,
        record: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        self.request.validate()?;
        self.request.verify_attempt(self.proof.candidate())?;
        if !self.proof.won()
            || row.attempt.as_ref() != Some(self.proof.candidate())
            || !exact_expected_record(self.request, self.record, row, record)?
        {
            return Ok(false);
        }
        recorded_winner_matches(
            connection,
            self.request.owner_path(),
            self.request.routine_id(),
            self.request.run_key(),
            self.proof.definition_hash(),
            self.proof.claimed_by(),
            self.proof.claimed_at(),
        )
        .await
    }
}

pub(super) async fn recorded_winner_matches(
    connection: &mut SqliteConnection,
    owner_path: &str,
    routine_id: &str,
    run_key: &str,
    definition_fingerprint: &str,
    claimed_by: &str,
    claimed_at: i64,
) -> Result<bool, RoutineStoreError> {
    let claimed_at = DateTime::from_timestamp(claimed_at, 0)
        .ok_or_else(|| invalid("invalid remote claim timestamp"))?;
    Ok(sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM routine_remote_claims WHERE run_key=? AND owner_path=? AND routine_id=? AND definition_fingerprint=? AND claimed_by=? AND claimed_at=?)")
        .bind(run_key).bind(owner_path).bind(routine_id).bind(definition_fingerprint).bind(claimed_by).bind(operational::timestamp(claimed_at))
        .fetch_one(connection).await?)
}

async fn resolved_coordination_matches(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
    won: bool,
) -> Result<bool, RoutineStoreError> {
    resolved_coordination_state(
        connection,
        request,
        won,
        if won { "active" } else { "completed" },
    )
    .await
}

pub(super) async fn resolved_coordination_state(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
    won: bool,
    state: &str,
) -> Result<bool, RoutineStoreError> {
    match &request.coordination {
        AutomaticCoordination::Schedule { next, .. } => Ok(operational::schedule_state_on(
            connection,
            request.owner_path(),
            request.routine_id(),
        )
        .await?
        .as_ref()
            == Some(next)),
        AutomaticCoordination::Event {
            queue_key,
            event_key,
        } => {
            let RoutineExecutionTrigger::Event { event, entry_path } = &request.admission.trigger
            else {
                return Ok(false);
            };
            let RoutineTrigger::Event { match_, .. } = &request.definition.trigger else {
                return Ok(false);
            };
            let property_key = match_.as_ref().map(|m| m.field.as_str());
            let payload = sqlx::query_scalar::<_, String>("SELECT payload_json FROM routine_event_queue WHERE queue_key=? AND event_key=? AND owner_path=? AND routine_id=? AND definition_fingerprint=? AND event_type=? AND entry_path=? AND property_key IS ? AND state=?")
                .bind(queue_key).bind(event_key).bind(request.owner_path()).bind(request.routine_id()).bind(request.definition_fingerprint()).bind(event.as_str()).bind(entry_path)
                .bind(property_key).bind(state).fetch_optional(connection).await?;
            let Some(payload) = payload else {
                return Ok(false);
            };
            if !selected_event_payload_matches(
                request,
                &payload,
                won.then_some(request.routine_run_id.as_str()),
            )? {
                return Ok(false);
            }
            let payload: super::super::observation::CollectionEventPayload = decode(&payload)?;
            Ok(payload.collection_path == request.owner_path()
                && payload.item_path == *entry_path
                && payload.event_type == event.as_str()
                && payload.property_key.as_deref() == property_key
                && payload.execution_run_id.as_deref()
                    == won.then_some(request.routine_run_id.as_str()))
        }
    }
}

pub(super) async fn exact_resolved_win(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
    proof: &RoutineClaimProof,
    record: &RoutineRunRecord,
) -> Result<bool, RoutineStoreError> {
    let Some(journal) = journal_by_key(connection, request.run_key()).await? else {
        return Ok(false);
    };
    let expected = ExpectedRemoteAutomatic {
        request,
        proof,
        record,
    };
    Ok(journal.phase == "admitted"
        && expected.matches(connection, &journal, record).await?
        && resolved_coordination_matches(connection, request, true).await?)
}

pub(super) async fn exact_resolved_loss(
    connection: &mut SqliteConnection,
    request: &AutomaticAdmission,
    proof: &RoutineClaimProof,
) -> Result<bool, RoutineStoreError> {
    let Some(journal) = journal_by_key(connection, request.run_key()).await? else {
        return Ok(false);
    };
    verify_scope(&journal, request)?;
    Ok(!proof.won()
        && journal.phase == "lost"
        && journal.attempt.as_ref() == Some(proof.candidate())
        && journal.run_id.is_none()
        && journal.intent.is_none()
        && journal.event_queue_key.as_deref() == request.queue_key()
        && recorded_winner_matches(
            connection,
            request.owner_path(),
            request.routine_id(),
            request.run_key(),
            proof.definition_hash(),
            proof.claimed_by(),
            proof.claimed_at(),
        )
        .await?
        && resolved_coordination_matches(connection, request, false).await?
        && operational::candidate_absent(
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
        .await?)
}
