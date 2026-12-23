//! Exact live marked remote admission on the existing automatic journal.
//! No remote callback or read-only history can create a live submission or
//! action receipt. The ordinary Git CAS and SQLite transitions remain owners.

use super::super::store_state::DatabaseIncarnation;
use super::*;
use crate::git::{
    GitError,
    access::{PreparedRoutineRepository, RepositoryAccessReason, RoutineClaimObservation},
};

fn validate_prepared_remote(
    request: &AutomaticAdmission,
    attempt: &RoutineClaimAttempt,
) -> Result<(), RoutineStoreError> {
    request.validate()?;
    request.verify_attempt(attempt)?;
    validate_marked_automatic_request(request)
}

/// The same prepared transaction, granting a definite no-effect observation
/// only for a distinct proven non-admission (not an existing pending/lost
/// unknown candidate). A subsequent CAS requires a new committed prepare.
pub(in crate::routines) async fn prepare_marked_remote<
    F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
>(
    pool: &SqlitePool,
    request: &AutomaticAdmission,
    attempt: &RoutineClaimAttempt,
    clearance: operational::clearance_pending::TransactionClearance<'_>,
    recheck: impl FnOnce() -> F + Send,
) -> Result<
    (
        operational::clearance_pending::MarkedWriteResult<PrepareRemoteResult>,
        bool,
    ),
    RoutineStoreError,
> {
    use operational::clearance_pending::{ClearanceCheck, MarkedWriteResult, unknown_clearance};
    validate_prepared_remote(request, attempt)?;
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    recheck().await?;
    let refusal = read_automatic_refusal(&mut transaction, request).await?;
    let barrier = clearance.read(&mut transaction).await?;
    let known = !matches!(barrier, ClearanceCheck::Unknown);
    let result = match (refusal, barrier) {
        (Some(refusal), _) => MarkedWriteResult::Ordinary(refusal.remote()),
        (None, ClearanceCheck::Clear) => MarkedWriteResult::Ordinary(
            prepare_remote_effect(&mut transaction, request, attempt).await?,
        ),
        (None, ClearanceCheck::Pending(record)) => MarkedWriteResult::ClearancePending(record),
        (None, ClearanceCheck::Unknown) => return Err(unknown_clearance()),
    };
    let nonadmission = match &result {
        MarkedWriteResult::Ordinary(PrepareRemoteResult::Consumed) => {
            Some(AutomaticAdmitResult::Consumed)
        }
        MarkedWriteResult::Ordinary(PrepareRemoteResult::Blocked) => {
            Some(AutomaticAdmitResult::Blocked)
        }
        MarkedWriteResult::Ordinary(PrepareRemoteResult::Stale) => {
            Some(AutomaticAdmitResult::Stale)
        }
        _ => None,
    };
    let no_effect = if !known {
        false
    } else if let Some(nonadmission) = nonadmission {
        marked_attempt_absent(&mut transaction, request).await?
            && marked_nonadmission_is_known(&mut transaction, request, &nonadmission, true).await?
    } else if matches!(&result, MarkedWriteResult::ClearancePending(_)) {
        marked_attempt_absent(&mut transaction, request).await?
    } else {
        false
    };
    if matches!(
        &result,
        MarkedWriteResult::Ordinary(PrepareRemoteResult::Prepared)
    ) && !journal_by_key(&mut transaction, request.run_key())
        .await?
        .is_some_and(|row| {
            row.phase == "prepared"
                && row.attempt.as_ref() == Some(attempt)
                && row.intent.as_ref() == Some(request)
        })
    {
        return Err(invalid("exact remote prepared intent not confirmed"));
    }
    transaction.commit().await?;
    Ok((result, no_effect))
}

/// Produced only after the actual new marked prepare and its own committed
/// one-use CAS permit. Neither a saved journal nor a caller can construct this.
pub struct MarkedRemoteSubmission {
    request: AutomaticAdmission,
    attempt: RoutineClaimAttempt,
    permit: RoutineClaimPermit,
    database: DatabaseIncarnation,
    intent_id: uuid::Uuid,
    repository_witness: uuid::Uuid,
}

impl MarkedRemoteSubmission {
    pub(in crate::routines) async fn permit_new_prepared<
        F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
    >(
        pool: &SqlitePool,
        request: &AutomaticAdmission,
        attempt: &RoutineClaimAttempt,
        database: DatabaseIncarnation,
        intent_id: uuid::Uuid,
        repository: &PreparedRoutineRepository<'_>,
        recheck: impl FnOnce() -> F + Send,
    ) -> Result<Option<Self>, RoutineStoreError> {
        validate_prepared_remote(request, attempt)?;
        if repository.repository_id() != request.repository_id() {
            return Ok(None);
        }
        let permit = permit_remote_cas_inner(
            pool,
            attempt,
            request.admission.runtime,
            Some(request),
            recheck,
        )
        .await?;
        Ok(permit.map(|permit| Self {
            request: request.clone(),
            attempt: attempt.clone(),
            permit,
            database,
            intent_id,
            repository_witness: repository.witness_id(),
        }))
    }

    /// The only marked submission path consumes the original opaque permit
    /// in the actual Git owner. No observer or injectable remote callback.
    pub async fn submit(
        self,
        repository: &PreparedRoutineRepository<'_>,
    ) -> Result<MarkedRemoteObservation, GitError> {
        if repository.witness_id() != self.repository_witness {
            return Ok(MarkedRemoteObservation::Unresolved(
                RepositoryAccessReason::RemoteChanged,
            ));
        }
        match repository
            .submit_candidate(self.permit, &self.attempt)
            .await?
        {
            RoutineClaimObservation::Proven(proof) if proof.candidate() == &self.attempt => Ok(
                MarkedRemoteObservation::Conclusive(Box::new(MarkedRemoteSubmitted {
                    request: self.request,
                    proof: *proof,
                    database: self.database,
                    intent_id: self.intent_id,
                    repository_witness: self.repository_witness,
                })),
            ),
            RoutineClaimObservation::Unresolved(reason) => {
                Ok(MarkedRemoteObservation::Unresolved(reason))
            }
            _ => Ok(MarkedRemoteObservation::Unresolved(
                RepositoryAccessReason::AmbiguousRejection,
            )),
        }
    }
}

pub enum MarkedRemoteObservation {
    Conclusive(Box<MarkedRemoteSubmitted>),
    Unresolved(RepositoryAccessReason),
}

/// Direct conclusive result from the single actual marked submission only.
/// A read-only RoutineClaimProof cannot be converted to this receipt.
pub struct MarkedRemoteSubmitted {
    request: AutomaticAdmission,
    proof: RoutineClaimProof,
    database: DatabaseIncarnation,
    intent_id: uuid::Uuid,
    repository_witness: uuid::Uuid,
}

impl MarkedRemoteSubmitted {
    pub fn request(&self) -> &AutomaticAdmission {
        &self.request
    }
    pub fn candidate(&self) -> &RoutineClaimAttempt {
        self.proof.candidate()
    }

    pub(in crate::routines) fn matches_repository(
        &self,
        repository: &PreparedRoutineRepository<'_>,
    ) -> bool {
        self.repository_witness == repository.witness_id()
    }
    pub(in crate::routines) fn matches_marker(
        &self,
        database: DatabaseIncarnation,
        intent_id: uuid::Uuid,
    ) -> bool {
        self.database == database && self.intent_id == intent_id
    }

    pub(in crate::routines) async fn resolve<
        F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
    >(
        self,
        pool: &SqlitePool,
        recheck: impl Fn() -> F + Send + Sync,
    ) -> Result<MarkedRemoteResolved, RoutineStoreError> {
        let (result, loss, property) = resolve_remote_automatic_inner(
            pool,
            &self.proof,
            RemoteClaimResolver::AdmittingOwner(self.request.admission.runtime),
            Utc::now(),
            Some(ExpectedRemoteResolution {
                request: &self.request,
                prior_property_event: None,
            }),
            &recheck,
        )
        .await?;
        if loss && matches!(result, AutomaticAdmitResult::Consumed) && !self.proof.won() {
            return Ok(MarkedRemoteResolved::Lost(Box::new(MarkedRemoteLoss {
                submitted: self,
            })));
        }
        let AutomaticAdmitResult::Admitted(record) = result else {
            return Err(invalid("unknown marked remote resolution"));
        };
        if !self.proof.won() {
            return Err(invalid("remote admitted row without winning proof"));
        }
        if self.request.admission.executor == RoutineExecutionAgent::Runtime {
            let action =
                property.ok_or_else(|| invalid("missing committed remote property snapshot"))?;
            return Ok(MarkedRemoteResolved::PropertyAdmitted(Box::new(
                MarkedAdmittedPropertyAction::committed_remote(
                    action,
                    self.request,
                    self.proof,
                    self.database,
                    self.intent_id,
                    self.repository_witness,
                ),
            )));
        }
        if property.is_some() {
            return Err(invalid("unexpected remote property snapshot"));
        }
        let expected = ExpectedRemoteAutomatic {
            request: &self.request,
            proof: &self.proof,
            record: &record,
        };
        // Separate existing pre-action transaction, not a reconstructed
        // permission after a lost response or after ended-owner recovery.
        if !permit_automatic_action_inner(
            pool,
            &record.routine_run_id,
            self.request.admission.runtime,
            None,
            Some(ExpectedMarkedAutomatic::Remote(expected)),
            &recheck,
        )
        .await?
        {
            return Err(invalid("marked remote action permission not confirmed"));
        }
        Ok(MarkedRemoteResolved::Admitted(Box::new(
            MarkedRemoteAction {
                request: self.request,
                proof: self.proof,
                record: *record,
                repository_witness: self.repository_witness,
            },
        )))
    }
}

pub(in crate::routines) enum MarkedRemoteResolved {
    Admitted(Box<MarkedRemoteAction>),
    PropertyAdmitted(Box<MarkedAdmittedPropertyAction>),
    Lost(Box<MarkedRemoteLoss>),
}

/// Definite actual losing CAS has its own committed proof (not absence,
/// timeout, history lag or a fabricated never-submitted observation).
pub struct MarkedRemoteLoss {
    submitted: MarkedRemoteSubmitted,
}
impl MarkedRemoteLoss {
    pub fn matches_marker(
        self,
        database: DatabaseIncarnation,
        intent_id: uuid::Uuid,
        request: &AutomaticAdmission,
    ) -> bool {
        self.submitted.matches_marker(database, intent_id)
            && &self.submitted.request == request
            && !self.submitted.proof.won()
    }
}

/// Only positively committed remote Admitted + actual action-permission
/// returns this original in-process handoff to the shared scoped start.
pub struct MarkedRemoteAction {
    request: AutomaticAdmission,
    proof: RoutineClaimProof,
    record: RoutineRunRecord,
    repository_witness: uuid::Uuid,
}

impl MarkedRemoteAction {
    pub fn record(&self) -> &RoutineRunRecord {
        &self.record
    }
    pub fn candidate(&self) -> &RoutineClaimAttempt {
        self.proof.candidate()
    }

    pub async fn verify_repository(
        &self,
        repository: &PreparedRoutineRepository<'_>,
    ) -> Result<bool, GitError> {
        Ok(self.repository_witness == repository.witness_id()
            && repository
                .verify_current(Some(self.proof.candidate()))
                .await?)
    }
    /// Recheck this same original winning candidate and committed action
    /// permit after binding the actual process scope (and canonical link).
    /// The supplied bound run has already been verified by its scope owner.
    pub async fn verify_scoped_action(
        &self,
        pool: &SqlitePool,
        bound: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        let mut transaction = pool.begin().await?;
        let exact = if let Some(current) =
            operational::run_by_id(&mut transaction, &self.record.routine_run_id)
                .await?
                .filter(|current| current == bound && scoped_action_pending(current))
        {
            exact_marked_action_permitted(
                &mut transaction,
                &current,
                &ExpectedMarkedAutomatic::Remote(ExpectedRemoteAutomatic {
                    request: &self.request,
                    proof: &self.proof,
                    record: bound,
                }),
            )
            .await?
        } else {
            false
        };
        transaction.commit().await?;
        Ok(exact)
    }

    pub(in crate::routines) fn expect(&self) -> ExpectedMarkedAutomatic<'_> {
        ExpectedMarkedAutomatic::Remote(ExpectedRemoteAutomatic {
            request: &self.request,
            proof: &self.proof,
            record: &self.record,
        })
    }
}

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
        if self.request.admission.boot_witness.is_some()
            || self.request.admission.property_owner_boot_witness.is_some()
        {
            validate_marked_automatic_request(self.request)?;
        }
        self.matches_claim(connection, row, record).await
    }

    /// The immutable claim is shared with recovery of unmarked requests.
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
        && operational::marked_candidate_absent(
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
