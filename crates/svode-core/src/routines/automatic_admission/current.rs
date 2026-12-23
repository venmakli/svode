//! One-shot action returned only by the transaction which accepted this
//! exact slot or event. Reading a prior journal cannot recreate this value.
use super::*;
use crate::git::access::{
    PreparedRoutineRepository, RepositoryAccessReason, RoutineClaimObservation,
};

pub enum CurrentAutomaticResult {
    Admitted(Box<CurrentAutomaticAction>),
    Local(AutomaticAdmitResult),
    Remote(PrepareRemoteResult),
    Unresolved(RepositoryAccessReason),
    Lost,
}

pub struct CurrentAutomaticAction {
    request: AutomaticAdmission,
    record: RoutineRunRecord,
    proof: Option<RoutineClaimProof>,
    property: Option<AdmittedPropertyAction>,
}

impl CurrentAutomaticAction {
    pub fn record(&self) -> &RoutineRunRecord {
        &self.record
    }
    pub fn candidate(&self) -> Option<&RoutineClaimAttempt> {
        self.proof.as_ref().map(RoutineClaimProof::candidate)
    }
    pub fn into_property(self) -> Option<AdmittedPropertyAction> {
        self.property
    }

    fn expected<'a>(
        &'a self,
        record: &'a RoutineRunRecord,
    ) -> Result<ExpectedMarkedAutomatic<'a>, RoutineStoreError> {
        Ok(match &self.proof {
            Some(proof) => {
                ExpectedMarkedAutomatic::Remote(remote_marked::ExpectedRemoteAutomatic {
                    request: &self.request,
                    proof,
                    record,
                })
            }
            None => ExpectedMarkedAutomatic::Local(ExpectedLocalAutomatic {
                request: &self.request,
                expires_at: local_automatic_lease_expiry(self.request.run()?.accepted_at),
                record,
            }),
        })
    }

    pub async fn verify(
        &self,
        pool: &SqlitePool,
        record: &RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        if self.property.is_some()
            || record.terminal_status.is_some()
            || record.first_prompt_at.is_some()
        {
            return Ok(false);
        }
        let mut tx = pool.begin().await?;
        let valid = operational::run_by_id(&mut tx, &self.record.routine_run_id)
            .await?
            .as_ref()
            == Some(record)
            && exact_marked_action_permitted(&mut tx, record, &self.expected(record)?).await?
            && remote_marked::resolved_coordination_state(&mut tx, &self.request, true, "active")
                .await?;
        tx.commit().await?;
        Ok(valid)
    }
}

pub(in crate::routines) async fn admit_current(
    pool: &SqlitePool,
    request: &AutomaticAdmission,
    repository: &PreparedRoutineRepository<'_>,
    remote: bool,
    current: impl Fn() -> Result<(), RoutineStoreError> + Sync,
) -> Result<CurrentAutomaticResult, RoutineStoreError> {
    use CurrentAutomaticResult as ResultKind;
    let changed = || invalid("Automatic admission authority changed");
    let run = request.run()?;
    if run.admission.boot_witness.is_some()
        || run.admission.property_owner_boot_witness.is_some()
        || run.admission.execution_scope_id.is_some()
        || repository.repository_id() != request.repository_id()
    {
        return Err(changed());
    }
    let owner = run.admission.runtime;
    let verify = async |candidate: Option<&RoutineClaimAttempt>| {
        if !repository
            .verify_current(candidate)
            .await
            .map_err(|_| changed())?
        {
            return Err(changed());
        }
        current()
    };
    verify(None).await?;
    let (result, proof, property) = if remote {
        let candidate = repository
            .prepare_candidate(
                request.routine_id(),
                request.run_key(),
                request.definition_fingerprint(),
                run.accepted_at.timestamp(),
            )
            .await
            .map_err(|_| changed())?
            .ok_or_else(changed)?;
        request.validate()?;
        request.verify_attempt(&candidate)?;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        verify(Some(&candidate)).await?;
        let prepared = prepare_remote_on(&mut tx, request, &candidate).await?;
        tx.commit().await?;
        if !matches!(prepared, PrepareRemoteResult::Prepared) {
            return Ok(ResultKind::Remote(prepared));
        }
        let permit = permit_remote_cas_inner(pool, &candidate, owner, Some(request), || {
            verify(Some(&candidate))
        })
        .await?
        .ok_or_else(changed)?;
        verify(Some(&candidate)).await?;
        let proof = match repository
            .submit_candidate(permit, &candidate)
            .await
            .map_err(|_| changed())?
        {
            RoutineClaimObservation::Proven(proof) if proof.candidate() == &candidate => proof,
            RoutineClaimObservation::Unresolved(reason) => {
                return Ok(ResultKind::Unresolved(reason));
            }
            _ => return Err(changed()),
        };
        let (result, lost, property) = resolve_remote_automatic_inner(
            pool,
            &proof,
            RemoteClaimResolver::AdmittingOwner(owner),
            Utc::now(),
            Some(ExpectedRemoteResolution {
                request,
                prior_property_event: None,
            }),
            || verify(Some(&candidate)),
        )
        .await?;
        if lost && !proof.won() {
            return Ok(ResultKind::Lost);
        }
        (result, Some(*proof), property)
    } else {
        let expiry = local_automatic_lease_expiry(run.accepted_at);
        validate_local_request(request, expiry)?;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        verify(None).await?;
        let result = admit_local_automatic_on(&mut tx, request, expiry).await?;
        let property = if matches!(result, AutomaticAdmitResult::Admitted(_))
            && run.admission.executor == RoutineExecutionAgent::Runtime
        {
            Some(
                read_property_action_on(&mut tx, run.routine_run_id, owner, "admitted")
                    .await?
                    .ok_or_else(changed)?,
            )
        } else {
            None
        };
        current()?;
        tx.commit().await?;
        (result, None, property)
    };
    let AutomaticAdmitResult::Admitted(record) = result else {
        return Ok(ResultKind::Local(result));
    };
    let action = CurrentAutomaticAction {
        request: request.clone(),
        record: *record,
        proof,
        property,
    };
    if action.property.is_none()
        && !permit_automatic_action_inner(
            pool,
            run.routine_run_id,
            owner,
            None,
            Some(action.expected(action.record())?),
            || verify(action.candidate()),
        )
        .await?
    {
        return Err(changed());
    }
    Ok(ResultKind::Admitted(Box::new(action)))
}
