//! Admission arbitration for retained evidence whose row is no longer an
//! ordinary SQL blocker. No observation here is a settlement, no-effect
//! receipt, marker clearance or permission to admit or dispatch.

use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use crate::routines::{
    RoutineStoreError,
    boot_witness::{RoutineBootScope, RoutinePhysicalBootBinding},
    model::{
        RoutineActionType, RoutineExecutionAgent, RoutineExecutionOwner, RoutineOwnerDescriptor,
        RoutineOwnerKind, RoutineRunAdmission, RoutineRunRecord,
    },
    store_state::DatabaseIncarnation,
};

use super::{
    DiscoveryRunIdentity, RoutineAdmissionBlocker, marked_candidate_absent,
    matches_discovery_identity, read_admission_blocker, read_discovery_inventory_row,
};

/// Current exact source previously observed by the accepting host in its
/// existing physical claim, registration and verified store. These data
/// are comparisons only; they convey no claim or marker authority.
#[derive(Clone, Copy)]
pub struct RoutineClearanceSource<'a> {
    pub project_id: &'a str,
    pub owner: &'a RoutineOwnerDescriptor,
    pub routine_id: &'a str,
    pub runtime: RoutineExecutionOwner,
    pub physical: &'a RoutinePhysicalBootBinding,
}

impl RoutineClearanceSource<'_> {
    fn valid(&self) -> bool {
        !self.project_id.is_empty()
            && !self.owner.space_id.is_empty()
            && !self.owner.owner_path.is_empty()
            && (self.owner.kind == RoutineOwnerKind::Collection) == (self.owner.owner_path != ".")
            && !self.routine_id.is_empty()
            && !self.runtime.machine_id.is_nil()
            && !self.runtime.instance_id.is_nil()
            && self.physical.valid()
    }

    fn matches(
        &self,
        project: &str,
        owner: &RoutineOwnerDescriptor,
        routine: &str,
        runtime: RoutineExecutionOwner,
    ) -> bool {
        self.project_id == project
            && self.owner == owner
            && self.routine_id == routine
            && self.runtime == runtime
    }
}

/// Another marker selected from the actual namespace owner's verified
/// inventory. Never a caller path/ID lookup or an absent marker proof.
pub struct OtherRoutineMarker<'a> {
    pub intent_id: Uuid,
    pub database: DatabaseIncarnation,
    pub identity: DiscoveryRunIdentity<'a>,
}

impl OtherRoutineMarker<'_> {
    fn matches_source(
        &self,
        source: &RoutineClearanceSource<'_>,
        database: DatabaseIncarnation,
    ) -> bool {
        let identity = &self.identity;
        !self.intent_id.is_nil()
            && self.database == database
            && identity.physical == source.physical
            && !identity.run_id.is_empty()
            && source.matches(
                identity.project_id,
                identity.owner,
                identity.routine_id,
                identity.runtime,
            )
            && match identity.action {
                RoutineActionType::RunAgent => {
                    identity.execution_scope_id.is_some_and(|id| !id.is_nil())
                        && identity.property_owner_boot_witness.is_none()
                }
                RoutineActionType::UpdateProperties => {
                    identity.execution_scope_id.is_none()
                        && identity.property_owner_boot_witness.is_some_and(|witness| {
                            witness.matches_discovery_identity(
                                self.intent_id,
                                identity.project_id,
                                identity.owner,
                                identity.runtime,
                                identity.routine_id,
                                identity.run_id,
                                identity.action,
                                source.physical,
                            )
                        })
                }
            }
    }

    fn matches_record(&self, record: &RoutineRunRecord) -> bool {
        matches_discovery_identity(record, &self.identity)
            && record
                .admission
                .as_ref()
                .is_some_and(|admission| match self.identity.action {
                    RoutineActionType::RunAgent => {
                        matches!(
                            admission.executor,
                            RoutineExecutionAgent::Agent { agent: Some(_), .. }
                        ) && admission
                            .boot_witness
                            .as_ref()
                            .is_some_and(|witness| witness.matches_physical(self.identity.physical))
                    }
                    RoutineActionType::UpdateProperties => {
                        admission.executor == RoutineExecutionAgent::Runtime
                            && admission.property_owner_boot_witness.as_ref().is_some_and(
                                |witness| {
                                    witness.matches_intent(self.intent_id)
                                        && witness.matches_physical(self.identity.physical)
                                },
                            )
                    }
                })
    }
}

/// The original exact other retained generation observed in the existing
/// Lifecycle and physical claim. These immutable comparisons do not
/// retain a second Work, own a claim or reconstruct a release token.
pub enum OtherRetainedRoutineWork<'a> {
    Agent {
        scope: &'a RoutineBootScope,
        scope_id: Uuid,
    },
    Property {
        intent_id: Uuid,
        routine_id: &'a str,
        run_id: &'a str,
        admission: &'a RoutineRunAdmission,
    },
}

impl OtherRetainedRoutineWork<'_> {
    fn run_id(&self) -> &str {
        match self {
            Self::Agent { scope, .. } => &scope.routine_run_id,
            Self::Property { run_id, .. } => run_id,
        }
    }

    fn launch_id(&self) -> Option<&str> {
        match self {
            Self::Agent { scope, .. } => Some(&scope.launch_id),
            Self::Property { .. } => None,
        }
    }

    fn matches_source(&self, source: &RoutineClearanceSource<'_>) -> bool {
        match self {
            Self::Agent { scope, scope_id } => {
                scope.valid()
                    && !scope_id.is_nil()
                    && source.matches(
                        &scope.project_id,
                        &scope.owner,
                        &scope.routine_id,
                        scope.runtime,
                    )
            }
            Self::Property {
                intent_id,
                routine_id,
                run_id,
                admission,
            } => {
                source.matches(
                    &admission.project_id,
                    &admission.owner,
                    routine_id,
                    admission.runtime,
                ) && admission
                    .property_owner_boot_witness
                    .as_ref()
                    .is_some_and(|witness| {
                        witness.matches_intent(*intent_id)
                            && witness.matches_admission(admission, routine_id, run_id)
                            && witness.matches_physical(source.physical)
                    })
            }
        }
    }

    fn matches_marker(&self, marker: &OtherRoutineMarker<'_>) -> bool {
        let identity = &marker.identity;
        self.run_id() == identity.run_id
            && match self {
                Self::Agent { scope_id, .. } => {
                    identity.action == RoutineActionType::RunAgent
                        && identity.execution_scope_id == Some(*scope_id)
                }
                Self::Property {
                    intent_id,
                    admission,
                    ..
                } => {
                    identity.action == RoutineActionType::UpdateProperties
                        && marker.intent_id == *intent_id
                        && identity.property_owner_boot_witness
                            == admission.property_owner_boot_witness.as_deref()
                }
            }
    }

    fn matches_record(
        &self,
        record: &RoutineRunRecord,
        physical: &RoutinePhysicalBootBinding,
    ) -> bool {
        record.admission.as_ref().is_some_and(|actual| match self {
            Self::Agent { scope, scope_id } => {
                scope.matches(
                    actual,
                    &record.routine_id,
                    &record.routine_run_id,
                    Some(&record.launch_id),
                ) && actual.execution_scope_id == Some(*scope_id)
                    && actual.property_owner_boot_witness.is_none()
                    && actual
                        .boot_witness
                        .as_ref()
                        .is_some_and(|witness| witness.matches_physical(physical))
            }
            Self::Property {
                run_id,
                routine_id,
                admission,
                ..
            } => {
                record.routine_run_id.as_str() == *run_id
                    && record.routine_id.as_str() == *routine_id
                    && actual == *admission
            }
        })
    }
}

/// Only relevant *other* observations belonging to the same physical
/// source, verified database, owner and Routine. The host selects them
/// from its real namespace and retained Work, excluding the new
/// candidate's own marker/protection. A supplied mismatch is unknown, not
/// an independent permission to ignore that evidence.
#[derive(Default)]
pub struct OtherRoutineClearanceEvidence<'a> {
    pub markers: &'a [OtherRoutineMarker<'a>],
    pub retained_work: &'a [OtherRetainedRoutineWork<'a>],
}

#[derive(Debug, PartialEq, Eq)]
pub enum RoutineClearanceBlocker {
    /// Preserve the existing pending / active / unreleased scope result.
    Existing(RoutineAdmissionBlocker),
    /// The exact admitted row no longer blocks in the ordinary SQL
    /// predicate, but its marker or original Work still exists.
    ClearancePending(Box<RoutineRunRecord>),
    /// Retained evidence, row identity or journal cannot be established.
    Unknown,
}

/// This same predicate is usable in the existing admission transaction
/// and a verified read snapshot. It never writes, releases, or returns
/// an opaque admission/no-effect token. In particular, an absent other
/// sibling row with no journal is only a pre-row contender for the
/// purpose of this arbitration; it never clears that sibling's intent.
pub(in crate::routines) async fn read_clearance_admission_blocker(
    transaction: &mut Transaction<'_, Sqlite>,
    source: &RoutineClearanceSource<'_>,
    database: DatabaseIncarnation,
    other: &OtherRoutineClearanceEvidence<'_>,
) -> Result<Option<RoutineClearanceBlocker>, RoutineStoreError> {
    use RoutineClearanceBlocker::*;

    let connection = &mut **transaction;
    if !source.valid() || !database.is_complete_for_discovery() {
        return Ok(Some(Unknown));
    }
    if let Some(blocker) =
        read_admission_blocker(connection, &source.owner.owner_path, source.routine_id).await?
    {
        return Ok(Some(Existing(blocker)));
    }

    let mut clearance_pending = None;
    let owner_path = &source.owner.owner_path;

    for marker in other.markers {
        if !marker.matches_source(source, database) {
            return Ok(Some(Unknown));
        }
        let run_id = marker.identity.run_id;
        match read_discovery_inventory_row(connection, run_id).await? {
            Some((record, blocked)) => {
                if blocked || record.terminal_status.is_none() || !marker.matches_record(&record) {
                    return Ok(Some(Unknown));
                }
                clearance_pending.get_or_insert(record);
            }
            None if marked_candidate_absent(
                connection,
                owner_path,
                source.routine_id,
                run_id,
                None,
            )
            .await? =>
            {
                // Another exact pre-row marker is not a blanket latch.
                // No absence-based settlement or no-effect proof is made.
            }
            None => return Ok(Some(Unknown)),
        }
    }

    for work in other.retained_work {
        if !work.matches_source(source) {
            return Ok(Some(Unknown));
        }
        let run_id = work.run_id();
        // Pair only the same immutable intent, not merely a run ID.
        let mut has_marker = false;
        for marker in other
            .markers
            .iter()
            .filter(|marker| marker.identity.run_id == run_id)
        {
            if !work.matches_marker(marker) {
                return Ok(Some(Unknown));
            }
            has_marker = true;
        }

        match read_discovery_inventory_row(connection, run_id).await? {
            Some((record, blocked)) => {
                if blocked
                    || record.terminal_status.is_none()
                    || !work.matches_record(&record, source.physical)
                {
                    return Ok(Some(Unknown));
                }
                // Even if the marker is now absent, this exact original
                // retained generation still fences the released row.
                clearance_pending.get_or_insert(record);
            }
            None if has_marker
                && marked_candidate_absent(
                    connection,
                    owner_path,
                    source.routine_id,
                    run_id,
                    work.launch_id(),
                )
                .await? =>
            {
                // Same exact pre-row contender, not clearance of Work.
            }
            // Without the matching marker, an absent Work row is
            // ambiguous. The host must distinguish a genuine pre-marker
            // contender from unknown retained post-marker evidence.
            None => return Ok(Some(Unknown)),
        }
    }

    Ok(clearance_pending.map(|record| ClearancePending(Box::new(record))))
}

/// Exact host observation borrowed from the already-held namespace/claim.
/// The verified store supplies the database identity, never the caller.
pub struct MarkedAdmissionClearance<'a> {
    pub source: RoutineClearanceSource<'a>,
    pub other: OtherRoutineClearanceEvidence<'a>,
    /// The actual held host inventory contains a relevant but mismatched
    /// retained generation/marker attempt. Keep ordinary refusal priority,
    /// but never turn this observation into a new action or no-effect proof.
    pub retained_unknown: bool,
}

impl MarkedAdmissionClearance<'_> {
    /// Read the same SQL priority and exact retained evidence in a current
    /// neutral snapshot or marked admission. Host uncertainty is not a
    /// known-empty set, but cannot hide an existing ordinary blocker.
    pub(in crate::routines) async fn read_blocker(
        &self,
        transaction: &mut Transaction<'_, Sqlite>,
        database: DatabaseIncarnation,
    ) -> Result<Option<RoutineClearanceBlocker>, RoutineStoreError> {
        let blocker =
            read_clearance_admission_blocker(transaction, &self.source, database, &self.other)
                .await?;
        Ok(
            if self.retained_unknown
                && !matches!(blocker, Some(RoutineClearanceBlocker::Existing(_)))
            {
                Some(RoutineClearanceBlocker::Unknown)
            } else {
                blocker
            },
        )
    }

    pub(in crate::routines) fn matches_run(&self, run: &super::NewAdmittedRoutineRun<'_>) -> bool {
        let admission = run.admission;
        self.source.matches(
            &admission.project_id,
            &admission.owner,
            run.routine_id,
            admission.runtime,
        ) && match &admission.executor {
            RoutineExecutionAgent::Agent { .. } => admission
                .boot_witness
                .as_ref()
                .is_some_and(|witness| witness.matches_physical(self.source.physical)),
            RoutineExecutionAgent::Runtime => admission
                .property_owner_boot_witness
                .as_ref()
                .is_some_and(|witness| witness.matches_physical(self.source.physical)),
        }
    }
}

/// This is evaluated in the existing action admission writer after the
/// source recheck. Ordinary SQL precedence is handled by the existing
/// admission reader; only the additional clearance fence reaches this seam.
pub(in crate::routines) enum TransactionClearance<'a> {
    Verified {
        evidence: &'a MarkedAdmissionClearance<'a>,
        database: DatabaseIncarnation,
    },
    #[cfg(test)]
    HostFreeFixture,
}

pub(in crate::routines) enum ClearanceCheck {
    Clear,
    Pending(Box<RoutineRunRecord>),
    Unknown,
}

pub(in crate::routines) enum MarkedWriteResult<T> {
    Ordinary(T),
    ClearancePending(Box<RoutineRunRecord>),
}

impl<T> MarkedWriteResult<T> {
    #[cfg(test)]
    pub(in crate::routines) fn fixture_ordinary(self) -> T {
        match self {
            Self::Ordinary(value) => value,
            Self::ClearancePending(_) => panic!("host-free fixture has no retained evidence"),
        }
    }
}

impl TransactionClearance<'_> {
    pub(in crate::routines) async fn read(
        &self,
        transaction: &mut Transaction<'_, Sqlite>,
    ) -> Result<ClearanceCheck, RoutineStoreError> {
        let (evidence, database) = match self {
            Self::Verified { evidence, database } => (evidence, database),
            #[cfg(test)]
            Self::HostFreeFixture => return Ok(ClearanceCheck::Clear),
        };
        let blocker = evidence.read_blocker(transaction, *database).await?;
        if evidence.retained_unknown {
            return Ok(ClearanceCheck::Unknown);
        }
        Ok(match blocker {
            None | Some(RoutineClearanceBlocker::Existing(_)) => ClearanceCheck::Clear,
            Some(RoutineClearanceBlocker::ClearancePending(record)) => {
                ClearanceCheck::Pending(record)
            }
            Some(RoutineClearanceBlocker::Unknown) => ClearanceCheck::Unknown,
        })
    }
}

pub(in crate::routines) fn unknown_clearance() -> RoutineStoreError {
    RoutineStoreError::General("Cannot verify retained Routine clearance evidence".into())
}
