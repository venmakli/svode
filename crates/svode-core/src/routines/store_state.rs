use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use sqlx::SqlitePool;
use tokio::sync::Mutex;

use super::{RoutineStoreError, authority, storage};
use crate::index::{CurrentShortSourceGuard, IndexKey, check_short_source, db};

/// A prepared host's existing claimed/ready source admission. The opaque
/// operation hold retains that same physical claim while the store opens;
/// it does not grant dispatch/automatic authority or introduce a new lock.
pub trait RoutineStoreScopeGuard: Send + Sync {
    fn hold<'a>(
        &'a self,
        key: &'a IndexKey,
        space_dir: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn Send + Sync>, RoutineStoreError>> + Send + 'a>>;

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn hold_dormant(
        &self,
        _key: &IndexKey,
        _space_dir: &Path,
    ) -> Result<Box<dyn StartupRoutineStoreHold>, RoutineStoreError> {
        Err(unavailable_file())
    }

    /// Default/ordinary hosts cannot authorize startup-only source recovery.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn hold_startup(
        &self,
        _key: &IndexKey,
        _space_dir: &Path,
    ) -> Result<Box<dyn StartupRoutineStoreHold>, RoutineStoreError> {
        Err(unavailable_file())
    }
}

/// A retained exact registered source claim, independently reobserved
/// during the same startup store hold. It grants no ordinary store access.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub trait StartupRoutineStoreHold: Send + Sync {
    fn recheck(&self) -> Result<(), RoutineStoreError>;
}

#[derive(Default)]
pub struct RoutineStoreState {
    pools: Mutex<HashMap<IndexKey, CachedRoutinePool>>,
    open_locks: Mutex<HashMap<IndexKey, Arc<Mutex<()>>>>,
    // Immutable owner policy, chosen before any index/reader gets the Arc.
    protected_scope: Option<Arc<dyn RoutineStoreScopeGuard>>,
    startup_existing_only: bool,
    standalone: bool,
    standalone_existing_only: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
struct CachedRoutinePool {
    pool: SqlitePool,
    // File incarnation evidence retained by the existing pool owner. This
    // is not a project/Space Folder identity or a second ownership lock.
    verified_file: Option<DatabaseIncarnation>,
    // Source identity for protected ordinary readers as well as verified
    // execution. It is not a second pool/claim or a database proof.
    protected_dir: Option<Arc<same_file::Handle>>,
}

/// The existing per-key store lock and exact cached pool held during a
/// current short index observation. This gives neither discovery nor
/// Routine action/admission authority.
pub(crate) struct CurrentShortRoutineStore<'a> {
    store: &'a RoutineStoreState,
    source: &'a dyn CurrentShortSourceGuard,
    entry: CachedRoutinePool,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl CurrentShortRoutineStore<'_> {
    pub(crate) fn source(&self) -> &dyn CurrentShortSourceGuard {
        self.source
    }

    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.entry.pool
    }

    pub(crate) async fn recheck(&self) -> Result<(), RoutineStoreError> {
        self.source.recheck().await?;
        if self.entry.pool.is_closed() {
            return Err(unavailable_file());
        }
        self.store.use_cached(
            self.source.space_dir(),
            self.entry.clone(),
            ReopenPolicy::CurrentShortSource,
        )?;
        Ok(())
    }
}

/// Narrow discovery guard retaining the actual protected cache entry,
/// not a second pool or an independent dispatch/marker authority.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub struct VerifiedDiscoveryStore<'a> {
    store: &'a RoutineStoreState,
    space_dir: &'a Path,
    key: IndexKey,
    entry: CachedRoutinePool,
    identity: DatabaseIncarnation,
    _guard: tokio::sync::OwnedMutexGuard<()>,
    _scope: Option<Box<dyn Send + Sync>>,
    startup_scope: Option<Box<dyn StartupRoutineStoreHold>>,
    dormant: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn verify_marked_property_intent(
    admission: &super::model::RoutineRunAdmission,
    intent_id: uuid::Uuid,
) -> Result<(), RoutineStoreError> {
    if admission.executor == super::model::RoutineExecutionAgent::Runtime
        && !admission
            .property_owner_boot_witness
            .as_ref()
            .is_some_and(|witness| witness.matches_intent(intent_id))
    {
        return Err(unavailable_file());
    }
    Ok(())
}

/// A read of the existing exact key scope, not an admission permit. A
/// mismatching or unbound row can never be treated as an absent row.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[derive(Debug, PartialEq, Eq)]
pub enum ScopedManualKeyRead {
    Absent,
    Existing(Box<super::model::RoutineRunRecord>),
    Mismatch,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl VerifiedDiscoveryStore<'_> {
    pub fn incarnation(&self) -> DatabaseIncarnation {
        self.identity
    }

    /// Synchronously recheck the same physical cache before a native
    /// namespace effect. No second lock, pool or SQLite descriptor.
    pub fn recheck_incarnation(&self) -> Result<(), RoutineStoreError> {
        if self.entry.pool.is_closed() {
            return Err(unavailable_file());
        }
        if let Some(startup) = &self.startup_scope {
            startup.recheck()?;
            if !self
                .identity
                .matches_existing_recovery_store(self.space_dir)
            {
                return Err(unavailable_file());
            }
        }
        verify_storage_directory(self.space_dir)?;
        self.store.use_cached(
            self.space_dir,
            self.entry.clone(),
            ReopenPolicy::VerifiedCurrent,
        )?;
        Ok(())
    }

    fn require_ordinary(&self) -> Result<(), RoutineStoreError> {
        if self.startup_scope.is_some() {
            return Err(unavailable_file());
        }
        Ok(())
    }

    fn require_startup(&self) -> Result<(), RoutineStoreError> {
        if self.dormant || self.startup_scope.is_none() {
            return Err(unavailable_file());
        }
        Ok(())
    }

    fn execution_pool(&self) -> Result<&SqlitePool, RoutineStoreError> {
        self.require_ordinary()?;
        self.recheck_incarnation()?;
        Ok(&self.entry.pool)
    }

    async fn ensure_current_admission_index(&self) -> Result<(), RoutineStoreError> {
        let pool = self.execution_pool()?;
        if super::storage::has_legacy_scope_index(pool).await? {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            self.recheck_incarnation()?;
            super::storage::migrate_pending_runs(&mut tx).await?;
            self.recheck_incarnation()?;
            tx.commit().await?;
        }
        Ok(())
    }

    pub async fn admit_current_automatic(
        &self,
        request: &super::automatic_admission::AutomaticAdmission,
        repository: &crate::git::access::PreparedRoutineRepository<'_>,
        remote: bool,
        current: impl Fn() -> bool + Sync,
    ) -> Result<super::automatic_admission::CurrentAutomaticResult, RoutineStoreError> {
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.ensure_current_admission_index().await?;
        super::automatic_admission::current::admit_current(
            self.execution_pool()?,
            request,
            repository,
            remote,
            || {
                self.recheck_incarnation()?;
                if !current() {
                    return Err(unavailable_file());
                }
                Ok(())
            },
        )
        .await
    }

    pub async fn admit_current_manual(
        &self,
        run: super::operational::NewAdmittedRoutineRun<'_>,
        current: impl Fn() -> bool,
    ) -> Result<super::operational::RoutineRunAdmitResult, RoutineStoreError> {
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.ensure_current_admission_index().await?;
        let mut tx = self.execution_pool()?.begin_with("BEGIN IMMEDIATE").await?;
        let verify = || {
            self.recheck_incarnation()?;
            if !current() {
                return Err(unavailable_file());
            }
            Ok(())
        };
        verify()?;
        let result = super::operational::admit_run_in_transaction(&mut tx, run).await?;
        verify()?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn admission_blocker(
        &self,
        owner: &str,
        routine: &str,
    ) -> Result<Option<super::operational::RoutineAdmissionBlocker>, RoutineStoreError> {
        let mut tx = self.execution_pool()?.begin().await?;
        let result = super::operational::read_admission_blocker(&mut tx, owner, routine).await?;
        tx.commit().await?;
        self.recheck_incarnation()?;
        Ok(result)
    }

    /// Read history under the original verified physical store hold. Both
    /// startup and ordinary observations use this same reader, not an
    /// admission, migration or store initializer.
    pub async fn read_history<E: Into<super::lifecycle::ExecutionEvidence>>(
        &self,
        source: super::model::RoutineHistorySource,
        cursor: Option<&super::model::RoutineHistoryCursor>,
        limit: u32,
        is_live: impl Fn(&super::model::RoutineRunRecord) -> E,
    ) -> Result<super::model::RoutineHistoryPage, RoutineStoreError> {
        let _scope = if self.startup_scope.is_none() {
            Some(self.store.hold_scope(&self.key, self.space_dir).await?)
        } else {
            None
        };
        self.recheck_incarnation()?;
        let history =
            super::operational::read_history_page(&self.entry.pool, source, cursor, limit, is_live)
                .await?;
        let _scope = if self.startup_scope.is_none() {
            Some(self.store.hold_scope(&self.key, self.space_dir).await?)
        } else {
            None
        };
        self.recheck_incarnation()?;
        Ok(history)
    }

    /// Read an exact historical run while retaining this physical store.
    pub async fn read_run(
        &self,
        id: &str,
    ) -> Result<Option<super::model::RoutineRunRecord>, RoutineStoreError> {
        let _scope = if self.startup_scope.is_none() {
            Some(self.store.hold_scope(&self.key, self.space_dir).await?)
        } else {
            None
        };
        self.recheck_incarnation()?;
        let run = super::operational::read_run_by_id(&self.entry.pool, id).await?;
        self.recheck_incarnation()?;
        Ok(run)
    }

    /// Reconcile an existing pending claim only. A false result leaves
    /// admission blocked until the caller can establish a conclusive result.
    pub async fn reconcile_pending_claim(
        &self,
        owner: &super::model::RoutineOwnerDescriptor,
        routine_id: &str,
        repository: &crate::git::access::PreparedRoutineRepository<'_>,
        ended: impl Fn(&super::model::RoutineRunAdmission) -> Result<bool, RoutineStoreError> + Sync,
    ) -> Result<bool, RoutineStoreError> {
        self.require_ordinary()?;
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        let recovered = super::automatic_admission::remote_recovery::reconcile_remote(
            &self.entry.pool,
            &owner.owner_path,
            routine_id,
            self.space_dir,
            repository,
            |request| {
                let admission = request.run()?.admission;
                Ok(&admission.owner == owner && ended(admission)?)
            },
            || self.recheck_incarnation(),
            |request| {
                if !ended(request.run()?.admission)? {
                    return Err(unavailable_file());
                }
                Ok(())
            },
        )
        .await?;
        Ok(recovered.is_some())
    }

    /// Reconcile one previously read run while retaining this ordinary store.
    pub async fn reconcile_attempt(
        &self,
        expected: &super::model::RoutineRunRecord,
        interruption: super::lifecycle::Interruption,
        observed_at: chrono::DateTime<chrono::Utc>,
        recheck_owner: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<super::model::RoutineRunRecord, RoutineStoreError> {
        self.require_ordinary()?;
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        super::automatic_admission::reconcile_attempt(
            &self.entry.pool,
            expected,
            interruption,
            observed_at,
            || {
                self.recheck_incarnation()?;
                recheck_owner()
            },
        )
        .await
    }

    /// Read only an exact original scoped manual admission from this same
    /// verified store. Startup and ordinary holds both allow history; they
    /// retain their distinct scope checks. No row proves live execution,
    /// cessation, no-effect or permission to repeat a launch.
    pub async fn read_scoped_manual_run_by_key(
        &self,
        owner: &super::model::RoutineOwnerDescriptor,
        routine_id: &str,
        key: uuid::Uuid,
        project_id: &str,
        runtime: super::model::RoutineExecutionOwner,
        caller: crate::runtime::identity::CallerIdentity,
        projection: super::model::RoutineManualProjection,
        binding: &super::boot_witness::RoutinePhysicalBootBinding,
    ) -> Result<ScopedManualKeyRead, RoutineStoreError> {
        self.read_bound_manual_key(
            owner,
            Some(routine_id),
            key,
            project_id,
            runtime,
            caller,
            projection,
            binding,
        )
        .await
    }

    /// Read the original operation outcome with the authenticated outer
    /// Space address alone. Do not require today's definition or infer a
    /// Collection owner from the current filesystem.
    pub async fn read_scoped_manual_outcome_by_key(
        &self,
        space_owner: &super::model::RoutineOwnerDescriptor,
        key: uuid::Uuid,
        project_id: &str,
        runtime: super::model::RoutineExecutionOwner,
        caller: crate::runtime::identity::CallerIdentity,
        projection: super::model::RoutineManualProjection,
        binding: &super::boot_witness::RoutinePhysicalBootBinding,
    ) -> Result<ScopedManualKeyRead, RoutineStoreError> {
        self.read_bound_manual_key(
            space_owner,
            None,
            key,
            project_id,
            runtime,
            caller,
            projection,
            binding,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_bound_manual_key(
        &self,
        owner: &super::model::RoutineOwnerDescriptor,
        routine_id: Option<&str>,
        key: uuid::Uuid,
        project_id: &str,
        runtime: super::model::RoutineExecutionOwner,
        caller: crate::runtime::identity::CallerIdentity,
        projection: super::model::RoutineManualProjection,
        binding: &super::boot_witness::RoutinePhysicalBootBinding,
    ) -> Result<ScopedManualKeyRead, RoutineStoreError> {
        use super::model::{RoutineExecutionAgent, RoutineExecutionTrigger, RoutineRunInitiator};

        let _scope = if self.startup_scope.is_none() {
            Some(self.store.hold_scope(&self.key, self.space_dir).await?)
        } else {
            None
        };
        self.recheck_incarnation()?;
        // The ordinary history API filters mismatched owners. Admission
        // must distinguish a present mismatching row from actual absence,
        // using the very same SQL query and existing store hold.
        let (record, ambiguous) = match routine_id {
            Some(routine_id) => (
                super::operational::run_by_key(
                    &mut *self.entry.pool.acquire().await?,
                    &owner.owner_path,
                    routine_id,
                    key,
                )
                .await?,
                false,
            ),
            None => {
                let mut records = super::operational::runs_for_space_key(
                    &mut *self.entry.pool.acquire().await?,
                    key,
                )
                .await?;
                let ambiguous = records.len() > 1;
                (records.pop(), ambiguous)
            }
        };
        let _current_scope = if self.startup_scope.is_none() {
            Some(self.store.hold_scope(&self.key, self.space_dir).await?)
        } else {
            None
        };
        self.recheck_incarnation()?;
        if ambiguous {
            return Ok(ScopedManualKeyRead::Mismatch);
        }
        let Some(record) = record else {
            return Ok(ScopedManualKeyRead::Absent);
        };
        super::operational::validate_inventory_admission(&record)?;
        if record.admission.as_ref().is_some_and(|admission| {
            admission.project_id == project_id
                && (if routine_id.is_some() {
                    &admission.owner == owner
                } else {
                    admission.owner.space_id == owner.space_id
                })
                && admission.runtime == runtime
                && admission.trigger == RoutineExecutionTrigger::Manual
                && admission.initiator == RoutineRunInitiator::Explicit { caller }
                && admission
                    .manual_request
                    .as_ref()
                    .is_some_and(|request| request.projection == projection)
                && matches!(
                    &admission.executor,
                    RoutineExecutionAgent::Agent { agent: Some(_), .. }
                )
                && match (&admission.boot_witness, admission.execution_scope_id) {
                    (None, None) => true,
                    (Some(witness), Some(_)) => witness.matches_physical(binding),
                    _ => false,
                }
        }) {
            Ok(ScopedManualKeyRead::Existing(Box::new(record)))
        } else {
            Ok(ScopedManualKeyRead::Mismatch)
        }
    }

    /// A neutral current-source observation of the same admission
    /// blockers plus other exact retained marker/Work evidence. The
    /// actual host owns that evidence and its complete selection; this
    /// read snapshot is never an action, no-effect or admission permit.
    pub async fn clearance_admission_blocker(
        &self,
        evidence: &super::operational::clearance_pending::MarkedAdmissionClearance<'_>,
    ) -> Result<
        Option<super::operational::clearance_pending::RoutineClearanceBlocker>,
        RoutineStoreError,
    > {
        self.require_ordinary()?;
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.recheck_incarnation()?;
        let mut transaction = self.entry.pool.begin().await?;
        let blocker = evidence
            .read_blocker(&mut transaction, self.identity)
            .await?;
        transaction.commit().await?;
        let _current_scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.recheck_incarnation()?;
        Ok(blocker)
    }

    /// Read the exact saved schedule of the current ordinary store. Missing
    /// state remains missing; neutral selection cannot create a baseline.
    pub async fn automatic_schedule_state(
        &self,
        owner_path: &str,
        routine_id: &str,
    ) -> Result<Option<super::operational::RoutineScheduleState>, RoutineStoreError> {
        self.require_ordinary()?;
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.recheck_incarnation()?;
        let state =
            super::operational::schedule_state(&self.entry.pool, owner_path, routine_id).await?;
        let _current_scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.recheck_incarnation()?;
        Ok(state)
    }

    /// Scheduler-only maintenance of an already verified ordinary store.
    /// A claim-bearing transition belongs exclusively to automatic admission.
    /// The caller retains the exact current source and rechecks it after the
    /// SQLite writer wait; the saved row and any known running blocker are
    /// compared in the same transaction.
    pub async fn compare_scheduler_schedule(
        &self,
        owner_path: &str,
        routine_id: &str,
        expected: Option<&super::operational::RoutineScheduleState>,
        next: &super::operational::RoutineScheduleState,
        active: Option<&super::model::RoutineRunRecord>,
        skip: Option<&super::model::RoutineSkipRecord>,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<bool, RoutineStoreError> {
        use super::operational::{self, RoutineAdmissionBlocker};
        self.require_ordinary()?;
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        let mut transaction = self.entry.pool.begin_with("BEGIN IMMEDIATE").await?;
        self.recheck_incarnation()?;
        recheck()?;
        let state =
            operational::schedule_state_on(&mut transaction, owner_path, routine_id).await?;
        let blocker =
            operational::read_admission_blocker(&mut transaction, owner_path, routine_id).await?;
        let blocker_matches = match (blocker, active) {
            (None, None) => true,
            (Some(RoutineAdmissionBlocker::Nonterminal(record)), Some(active)) => {
                &*record == active
            }
            _ => false,
        };
        if state.as_ref() != expected || !blocker_matches {
            transaction.rollback().await?;
            return Ok(false);
        }
        operational::write_schedule_transition_on(
            &mut transaction,
            owner_path,
            routine_id,
            expected,
            next,
            skip,
        )
        .await?;
        self.recheck_incarnation()?;
        recheck()?;
        transaction.commit().await?;
        Ok(true)
    }

    /// Discard only the exact unaccepted pending head after its definition
    /// has become invalid. Never finish an accepted event or a possible CAS.
    pub async fn retire_invalid_scheduler_event(
        &self,
        event: &super::operational::QueuedRoutineEvent,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<bool, RoutineStoreError> {
        use super::operational;
        self.require_ordinary()?;
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        let mut transaction = self.entry.pool.begin_with("BEGIN IMMEDIATE").await?;
        self.recheck_incarnation()?;
        recheck()?;
        if !operational::retire_invalid_scheduler_event_on(&mut transaction, event).await? {
            transaction.rollback().await?;
            return Ok(false);
        }
        self.recheck_incarnation()?;
        recheck()?;
        transaction.commit().await?;
        Ok(true)
    }

    /// Observe the actual pending head using the existing queue selector,
    /// not a request-provided payload, key or execution fingerprint.
    pub async fn next_pending_automatic_event(
        &self,
        owner_path: &str,
    ) -> Result<Option<super::operational::QueuedRoutineEvent>, RoutineStoreError> {
        self.require_ordinary()?;
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.recheck_incarnation()?;
        let event = super::operational::next_pending_event(&self.entry.pool, owner_path).await?;
        let _current_scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.recheck_incarnation()?;
        Ok(event)
    }

    /// Reobserve the ordinary automatic coordination using the same
    /// transaction predicate as the existing admission writer. For events
    /// also retain the exact original selected head and full payload.
    /// This read is not permission to activate or advance anything.
    pub async fn automatic_coordination_is_current(
        &self,
        request: &super::automatic_admission::AutomaticAdmission,
    ) -> Result<bool, RoutineStoreError> {
        use super::automatic_admission::{AutomaticCoordination, coordination_is_current};
        self.require_ordinary()?;
        let _scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.recheck_incarnation()?;
        let mut transaction = self.entry.pool.begin().await?;
        let exact = match (request.coordination(), request.selected_event()) {
            (AutomaticCoordination::Schedule { .. }, None) => true,
            (
                AutomaticCoordination::Event {
                    queue_key,
                    event_key,
                },
                Some(event),
            ) if queue_key == &event.queue_key && event_key == &event.event_key => true,
            _ => false,
        };
        let current = exact && coordination_is_current(&mut transaction, request).await?;
        transaction.commit().await?;
        let _current_scope = self.store.hold_scope(&self.key, self.space_dir).await?;
        self.recheck_incarnation()?;
        Ok(current)
    }

    /// Unmarked attempts are reconciled by their ordinary owner on access.
    /// They cannot prevent publication of the project needed to do that.
    pub async fn has_marked_recovery_blockers(&self) -> Result<bool, RoutineStoreError> {
        self.recheck_incarnation()?;
        let marked = super::operational::read_recovery_blockers(&self.entry.pool)
            .await?
            .iter()
            .any(|run| {
                run.admission.as_ref().is_some_and(|a| {
                    a.boot_witness.is_some() || a.property_owner_boot_witness.is_some()
                })
            })
            || super::automatic_admission::has_marked_pending_claim(&self.entry.pool).await?;
        self.recheck_incarnation()?;
        Ok(marked)
    }

    /// Read both existing recovery inventories under this same verified
    /// cache/source hold. An invalid inventory is not an empty one.
    pub async fn has_recovery_blockers(&self) -> Result<bool, RoutineStoreError> {
        self.recheck_incarnation()?;
        let runs = super::operational::read_recovery_blockers(&self.entry.pool).await?;
        let pending = super::automatic_admission::pending_remote_claims(&self.entry.pool).await?;
        self.recheck_incarnation()?;
        Ok(!runs.is_empty() || !pending.is_empty())
    }

    /// Admit once through the existing manual or local-automatic transaction
    /// while retaining the same verified physical store. Only an actual
    /// committed local automatic admission may also commit its exact
    /// one-use action permission; failures return no handoff.
    pub async fn admit_marked_routine(
        &self,
        intent_id: uuid::Uuid,
        request: &MarkedRoutineAdmission<'_>,
        evidence: &super::operational::clearance_pending::MarkedAdmissionClearance<'_>,
        current_local_repository: Option<&crate::git::access::PreparedRoutineRepository<'_>>,
        recheck: impl Fn() -> Result<(), RoutineStoreError> + Sync,
    ) -> Result<(MarkedRoutineAdmitResult, Option<MarkedAdmissionNoEffect>), RoutineStoreError>
    {
        self.require_ordinary()?;
        use super::{automatic_admission, operational};
        use operational::clearance_pending::{MarkedWriteResult, TransactionClearance};
        if intent_id.is_nil() {
            return Err(unavailable_file());
        }
        let run = request.run()?;
        if !evidence.matches_run(&run) {
            return Err(unavailable_file());
        }
        let clearance = TransactionClearance::Verified {
            evidence,
            database: self.identity,
        };
        verify_marked_property_intent(run.admission, intent_id)?;
        self.recheck_incarnation()?;
        let proof = MarkedAdmissionNoEffect {
            database: self.identity,
            intent_id,
            run_id: run.routine_run_id.to_owned(),
            routine_id: run.routine_id.to_owned(),
            definition_fingerprint: run.definition_fingerprint.to_owned(),
            operation_key: run.operation_key,
            launch_id: run.launch_id.map(str::to_owned),
            admission: run.admission.clone(),
            automatic: request
                .automatic()
                .map(|(request, expiry)| (request.clone(), expiry)),
        };
        let check = || {
            self.recheck_incarnation()?;
            recheck()
        };
        let (result, no_effect) = match request {
            MarkedRoutineAdmission::Manual(_) => {
                if current_local_repository.is_some() {
                    return Err(unavailable_file());
                }
                let (result, no_effect) =
                    operational::admit_marked_manual(&self.entry.pool, run, clearance, &check)
                        .await?;
                (
                    match result {
                        MarkedWriteResult::Ordinary(result) => {
                            MarkedRoutineAdmitResult::Manual(Box::new(result))
                        }
                        MarkedWriteResult::ClearancePending(record) => {
                            MarkedRoutineAdmitResult::ClearancePending(record)
                        }
                    },
                    no_effect,
                )
            }
            MarkedRoutineAdmission::LocalAutomatic {
                request,
                expires_at,
            } => {
                let check_automatic = || async {
                    check()?;
                    if let Some(repository) = current_local_repository
                        && (!repository.is_local()
                            || repository.repository_id() != request.repository_id()
                            || !repository
                                .verify_current(None)
                                .await
                                .map_err(|_| unavailable_file())?)
                    {
                        return Err(unavailable_file());
                    }
                    check()
                };
                let (result, no_effect, property) =
                    automatic_admission::admit_marked_local_automatic(
                        &self.entry.pool,
                        request,
                        *expires_at,
                        clearance,
                        &check_automatic,
                    )
                    .await?;
                if let Some(action) = property {
                    // Property has its own existing one-use permit at the
                    // actual Page executor. Do not consume it on admission.
                    self.recheck_incarnation()?;
                    return Ok((
                        MarkedRoutineAdmitResult::LocalPropertyAdmitted(Box::new(
                            automatic_admission::MarkedAdmittedPropertyAction::committed(
                                action,
                                (*request).clone(),
                                *expires_at,
                                self.identity,
                                intent_id,
                                current_local_repository.map(|repository| repository.witness_id()),
                            ),
                        )),
                        None,
                    ));
                }
                if let MarkedWriteResult::Ordinary(
                    automatic_admission::AutomaticAdmitResult::Admitted(record),
                ) = &result
                {
                    // The admission transaction has committed. The existing
                    // separate automatic action-permission transaction must
                    // positively commit too, under the same marker/Work.
                    check_automatic().await?;
                    if !automatic_admission::permit_marked_local_automatic_action(
                        &self.entry.pool,
                        automatic_admission::ExpectedLocalAutomatic {
                            request,
                            expires_at: *expires_at,
                            record,
                        },
                        &check_automatic,
                    )
                    .await?
                    {
                        return Err(unavailable_file());
                    }
                }
                (
                    match result {
                        MarkedWriteResult::Ordinary(result) => {
                            MarkedRoutineAdmitResult::LocalAutomatic(result)
                        }
                        MarkedWriteResult::ClearancePending(record) => {
                            MarkedRoutineAdmitResult::ClearancePending(record)
                        }
                    },
                    no_effect,
                )
            }
        };
        self.recheck_incarnation()?;
        Ok((result, no_effect.then_some(proof)))
    }

    /// New exact marked remote preparation and its own existing one-use
    /// CAS permit, each under an independently rechecked SQLite writer.
    pub async fn prepare_marked_remote<
        F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
    >(
        &self,
        intent_id: uuid::Uuid,
        request: &super::automatic_admission::AutomaticAdmission,
        attempt: &crate::git::access::RoutineClaimAttempt,
        repository: &crate::git::access::PreparedRoutineRepository<'_>,
        evidence: &super::operational::clearance_pending::MarkedAdmissionClearance<'_>,
        recheck: impl Fn() -> F + Send + Sync,
    ) -> Result<MarkedRemotePrepareStoreResult, RoutineStoreError> {
        self.require_ordinary()?;
        use super::automatic_admission::{
            MarkedRemoteSubmission, PrepareRemoteResult, remote_marked::prepare_marked_remote,
        };
        use super::operational::clearance_pending::{MarkedWriteResult, TransactionClearance};
        if intent_id.is_nil() || !evidence.matches_run(&request.run()?) {
            return Err(unavailable_file());
        }
        verify_marked_property_intent(request.run()?.admission, intent_id)?;
        let clearance = TransactionClearance::Verified {
            evidence,
            database: self.identity,
        };
        let check = || async {
            self.recheck_incarnation()?;
            recheck().await?;
            self.recheck_incarnation()
        };
        check().await?;
        let (result, no_effect) =
            prepare_marked_remote(&self.entry.pool, request, attempt, clearance, &check).await?;
        if matches!(
            &result,
            MarkedWriteResult::Ordinary(PrepareRemoteResult::Prepared)
        ) {
            // No stored-row replay: only this positively committed new
            // preparation may enter the separate actual permit transition.
            check().await?;
            let submission = MarkedRemoteSubmission::permit_new_prepared(
                &self.entry.pool,
                request,
                attempt,
                self.identity,
                intent_id,
                repository,
                &check,
            )
            .await?
            .ok_or_else(unavailable_file)?;
            check().await?;
            return Ok(MarkedRemotePrepareStoreResult::Submit(Box::new(submission)));
        }
        check().await?;
        let no_effect = no_effect.then(|| {
            Box::new(MarkedRemoteNoEffect {
                database: self.identity,
                intent_id,
                request: request.clone(),
                attempt: attempt.clone(),
            })
        });
        Ok(match result {
            MarkedWriteResult::Ordinary(result) => {
                MarkedRemotePrepareStoreResult::Refused { result, no_effect }
            }
            MarkedWriteResult::ClearancePending(record) => {
                MarkedRemotePrepareStoreResult::ClearancePending { record, no_effect }
            }
        })
    }

    pub async fn resolve_marked_remote<
        F: std::future::Future<Output = Result<(), RoutineStoreError>> + Send,
    >(
        &self,
        intent_id: uuid::Uuid,
        submitted: super::automatic_admission::MarkedRemoteSubmitted,
        repository: &crate::git::access::PreparedRoutineRepository<'_>,
        recheck: impl Fn() -> F + Send + Sync,
    ) -> Result<MarkedRemoteResolveStoreResult, RoutineStoreError> {
        self.require_ordinary()?;
        use super::automatic_admission::remote_marked::MarkedRemoteResolved;
        verify_marked_property_intent(submitted.request().run()?.admission, intent_id)?;
        if !submitted.matches_marker(self.identity, intent_id)
            || !submitted.matches_repository(repository)
        {
            return Err(unavailable_file());
        }
        let check = || async {
            self.recheck_incarnation()?;
            recheck().await?;
            self.recheck_incarnation()
        };
        check().await?;
        let resolved = submitted.resolve(&self.entry.pool, &check).await?;
        check().await?;
        Ok(match resolved {
            MarkedRemoteResolved::Admitted(action) => {
                MarkedRemoteResolveStoreResult::Admitted(action)
            }
            MarkedRemoteResolved::PropertyAdmitted(action) => {
                MarkedRemoteResolveStoreResult::PropertyAdmitted(action)
            }
            MarkedRemoteResolved::Lost(proof) => MarkedRemoteResolveStoreResult::Lost(proof),
        })
    }

    /// The same marker-bound verified store and the actual admitted
    /// handoff are both mandatory for the existing property writer gate.
    pub async fn permit_marked_property_action(
        &self,
        intent_id: uuid::Uuid,
        action: super::automatic_admission::MarkedAdmittedPropertyAction,
        repository: Option<&crate::git::access::PreparedRoutineRepository<'_>>,
        recheck: impl Fn() -> Result<(), RoutineStoreError> + Sync,
    ) -> Result<Option<super::automatic_admission::PermittedPropertyAction>, RoutineStoreError>
    {
        self.require_ordinary()?;
        if !action.matches_marker(self.identity, intent_id) {
            return Err(unavailable_file());
        }
        let candidate = action.repository_candidate(repository)?;
        let check = || async {
            self.recheck_property_repository(repository, candidate.as_ref(), &recheck)
                .await
        };
        check().await?;
        let permit = super::automatic_admission::permit_marked_property_action(
            &self.entry.pool,
            action,
            &check,
        )
        .await?;
        check().await?;
        Ok(permit)
    }

    pub async fn fail_marked_property_action(
        &self,
        intent_id: uuid::Uuid,
        action: super::automatic_admission::MarkedAdmittedPropertyAction,
        detail: &str,
        repository: Option<&crate::git::access::PreparedRoutineRepository<'_>>,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<super::operational::RoutineRunChangeResult, RoutineStoreError> {
        self.require_ordinary()?;
        if !action.matches_marker(self.identity, intent_id) {
            return Err(unavailable_file());
        }
        let candidate = action.repository_candidate(repository)?;
        let check = async || {
            self.recheck_property_repository(repository, candidate.as_ref(), &recheck)
                .await
        };
        check().await?;
        let result = super::automatic_admission::fail_marked_property_action(
            &self.entry.pool,
            action,
            chrono::Utc::now(),
            detail,
            &check,
        )
        .await?;
        check().await?;
        Ok(result)
    }

    pub async fn settle_marked_property_action(
        &self,
        intent_id: uuid::Uuid,
        permit: super::automatic_admission::PermittedPropertyAction,
        owner: super::model::RoutineExecutionOwner,
        outcome: Result<(), &str>,
        repository: Option<&crate::git::access::PreparedRoutineRepository<'_>>,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<super::operational::RoutineRunChangeResult, RoutineStoreError> {
        self.require_ordinary()?;
        if !permit.matches_marker(self.identity, intent_id) {
            return Err(unavailable_file());
        }
        let candidate = permit.repository_candidate(repository)?;
        let check = async || {
            self.recheck_property_repository(repository, candidate.as_ref(), &recheck)
                .await
        };
        check().await?;
        let result = super::automatic_admission::settle_permitted_property_action_on(
            &self.entry.pool,
            permit,
            owner,
            chrono::Utc::now(),
            outcome,
            &check,
        )
        .await?;
        check().await?;
        Ok(result)
    }

    /// Recover only this exact old ACP marker's admitted, bound row in the
    /// same existing verified store and recovery transaction.
    pub async fn recover_marked_acp_after_boot(
        &self,
        expected: &super::operational::DiscoveryRunIdentity<'_>,
        observation: super::boot_witness::LocalBootObservation,
        observed_at: chrono::DateTime<chrono::Utc>,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
        recheck_prior_boot: impl Fn(
            &super::boot_witness::RoutineBootWitness,
        ) -> Result<(), RoutineStoreError>
        + Sync,
    ) -> Result<super::operational::RoutineRunChangeResult, RoutineStoreError> {
        self.require_startup()?;
        self.recheck_incarnation()?;
        let verify = || {
            self.recheck_incarnation()?;
            recheck()
        };
        super::operational::recover_marked_acp_after_boot(
            &self.entry.pool,
            expected,
            observation,
            observed_at,
            verify,
            recheck_prior_boot,
        )
        .await
    }

    /// Prior property recovery reuses this protected store/cache and the
    /// existing automatic run/queue settlement. It produces no action permit.
    pub async fn recover_marked_property_after_boot(
        &self,
        expected: &super::operational::DiscoveryRunIdentity<'_>,
        observation: super::boot_witness::LocalBootObservation,
        observed_at: chrono::DateTime<chrono::Utc>,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<super::operational::RoutineRunChangeResult, RoutineStoreError> {
        self.require_startup()?;
        self.recheck_incarnation()?;
        let verify = || {
            self.recheck_incarnation()?;
            recheck()
        };
        super::automatic_admission::property_recovery::recover_marked_property_after_boot(
            &self.entry.pool,
            expected,
            self.space_dir,
            observation,
            observed_at,
            verify,
        )
        .await
    }

    pub async fn read_exact_settlement(
        &self,
        expected: &super::operational::DiscoveryRunIdentity<'_>,
    ) -> Result<bool, RoutineStoreError> {
        self.read_exact_settlement_on(expected, None).await
    }

    /// Exact ordinary scoped no-send outcome in the current protected
    /// store. The actual host supplies the retained no-send proof and
    /// physical recheck separately. This never releases a scope.
    pub async fn record_scoped_no_send(
        &self,
        writer: super::model::RoutineExecutionOwner,
        witness: &crate::process::execution_scope::ExecutionScopeWitness,
        settlement: &super::operational::RoutineScopedNoSendSettlement,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<super::operational::RoutineRunChangeResult, RoutineStoreError> {
        self.require_ordinary()?;
        let check = || {
            self.recheck_incarnation()?;
            recheck()
        };
        check()?;
        super::operational::record_admitted_scoped_no_send_checked(
            &self.entry.pool,
            writer,
            witness,
            settlement,
            check,
        )
        .await
    }

    /// The live marked owner holds its same marker namespace and verified
    /// cache across the refusal transaction; there is no clearance grant.
    pub async fn record_marked_scoped_no_send(
        &self,
        expected: &super::operational::DiscoveryRunIdentity<'_>,
        witness: &crate::process::execution_scope::ExecutionScopeWitness,
        settlement: &super::operational::RoutineScopedNoSendSettlement,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<super::operational::RoutineRunChangeResult, RoutineStoreError> {
        use super::{
            model::RoutineActionType,
            operational::{self, RoutineRunChangeResult},
        };
        let before = settlement.before();
        if expected.action != RoutineActionType::RunAgent
            || expected.execution_scope_id != Some(witness.observation().id)
            || !operational::matches_discovery_identity(before, expected)
            || !before
                .admission
                .as_ref()
                .and_then(|admission| admission.boot_witness.as_ref())
                .is_some_and(|boot| boot.matches_physical(expected.physical))
        {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        }
        self.record_scoped_no_send(expected.runtime, witness, settlement, recheck)
            .await
    }

    /// Record this marked live ACP receipt through the same verified
    /// incarnation and existing ordinary outcome writer. The caller
    /// proves the opaque receipt; no process cessation is inferred.
    pub async fn record_marked_protocol_outcome(
        &self,
        expected: &super::operational::DiscoveryRunIdentity<'_>,
        before: &super::model::RoutineRunRecord,
        observed_at: chrono::DateTime<chrono::Utc>,
        outcome: super::operational::RoutineProtocolOutcome,
        detail: &str,
        witness: &crate::process::execution_scope::ExecutionScopeWitness,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<super::operational::RoutineRunChangeResult, RoutineStoreError> {
        use super::{
            model::RoutineActionType,
            operational::{self, RoutineRunChangeResult},
        };
        self.require_ordinary()?;
        let check = || {
            self.recheck_incarnation()?;
            recheck()
        };
        check()?;
        if expected.action != RoutineActionType::RunAgent
            || expected.execution_scope_id != Some(witness.observation().id)
            || !operational::matches_discovery_identity(before, expected)
            || !before
                .admission
                .as_ref()
                .and_then(|admission| admission.boot_witness.as_ref())
                .is_some_and(|boot| boot.matches_physical(expected.physical))
        {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        }
        let Some(source_session_id) = before.source_session_id.as_deref() else {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        };
        operational::record_admitted_run_protocol_outcome_checked(
            &self.entry.pool,
            expected.run_id,
            expected.runtime,
            observed_at,
            outcome,
            source_session_id,
            &before.agent_session_id,
            Some(detail),
            witness,
            Some(before),
            check,
        )
        .await
    }

    /// The same current marked scope's exact live cessation transaction.
    /// Never a startup proof or an independent pool; only the actual
    /// non-persistable native scope generation can perform this write.
    pub async fn release_marked_acp_scope_after_process_cessation(
        &self,
        expected: &super::operational::DiscoveryRunIdentity<'_>,
        before: &super::model::RoutineRunRecord,
        observed_at: chrono::DateTime<chrono::Utc>,
        witness: &crate::process::execution_scope::ExecutionScopeWitness,
        proof: &crate::process::execution_scope::ConfirmedExecutionCessation,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<super::operational::RoutineRunChangeResult, RoutineStoreError> {
        use super::{
            model::RoutineActionType,
            operational::{self, RoutineRunChangeResult},
        };
        self.require_ordinary()?;
        let check = || {
            self.recheck_incarnation()?;
            recheck()
        };
        check()?;
        if expected.action != RoutineActionType::RunAgent
            || expected.execution_scope_id != Some(witness.observation().id)
            || !operational::matches_discovery_identity(before, expected)
            || !before
                .admission
                .as_ref()
                .and_then(|admission| admission.boot_witness.as_ref())
                .is_some_and(|boot| boot.matches_physical(expected.physical))
        {
            return Ok(RoutineRunChangeResult::InvalidTransition);
        }
        operational::release_admitted_scope_after_process_cessation_checked(
            &self.entry.pool,
            expected.run_id,
            expected.runtime,
            observed_at,
            witness,
            proof,
            Some(before),
            check,
        )
        .await
    }

    /// Definitive settled readback matching the whole original release
    /// snapshot under the same current cache and SQLite read transaction.
    pub async fn read_exact_matching_settlement(
        &self,
        expected: &super::operational::DiscoveryRunIdentity<'_>,
        record: &super::model::RoutineRunRecord,
    ) -> Result<bool, RoutineStoreError> {
        self.require_ordinary()?;
        self.read_exact_settlement_on(expected, Some(record)).await
    }

    async fn read_exact_settlement_on(
        &self,
        expected: &super::operational::DiscoveryRunIdentity<'_>,
        record: Option<&super::model::RoutineRunRecord>,
    ) -> Result<bool, RoutineStoreError> {
        self.recheck_incarnation()?;
        let settled =
            super::operational::read_exact_discovery_settlement(&self.entry.pool, expected, record)
                .await?;
        self.recheck_incarnation()?;
        Ok(settled)
    }

    /// Resolve only the exact original pending remote action intent. The
    /// returned proof is neither a live action token nor a scope release.
    pub async fn recover_marked_remote(
        &self,
        intent_id: uuid::Uuid,
        expected: &super::operational::DiscoveryRunIdentity<'_>,
        observation: super::boot_witness::LocalBootObservation,
        repository: &crate::git::access::PreparedRoutineRepository<'_>,
        recheck: impl Fn() -> Result<(), RoutineStoreError> + Sync,
        recheck_prior_boot: impl Fn(
            &super::boot_witness::RoutineBootWitness,
        ) -> Result<(), RoutineStoreError>
        + Sync,
    ) -> Result<Option<super::automatic_admission::PriorRemoteRecovery>, RoutineStoreError> {
        self.require_startup()?;
        if intent_id.is_nil() {
            return Err(unavailable_file());
        }
        let verify = || {
            self.recheck_incarnation()?;
            recheck()
        };
        super::automatic_admission::remote_recovery::recover_prior_remote(
            &self.entry.pool,
            self.identity,
            intent_id,
            expected,
            observation,
            self.space_dir,
            repository,
            verify,
            recheck_prior_boot,
        )
        .await
    }

    async fn recheck_property_repository(
        &self,
        repository: Option<&crate::git::access::PreparedRoutineRepository<'_>>,
        candidate: Option<&crate::git::access::RoutineClaimAttempt>,
        recheck: impl Fn() -> Result<(), RoutineStoreError>,
    ) -> Result<(), RoutineStoreError> {
        self.recheck_incarnation()?;
        recheck()?;
        if let Some(repository) = repository {
            if !repository
                .verify_current(candidate)
                .await
                .map_err(|_| unavailable_file())?
            {
                return Err(unavailable_file());
            }
        }
        self.recheck_incarnation()?;
        recheck()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub enum MarkedRemotePrepareStoreResult {
    ClearancePending {
        record: Box<super::model::RoutineRunRecord>,
        no_effect: Option<Box<MarkedRemoteNoEffect>>,
    },
    Submit(Box<super::automatic_admission::MarkedRemoteSubmission>),
    Refused {
        result: super::automatic_admission::PrepareRemoteResult,
        no_effect: Option<Box<MarkedRemoteNoEffect>>,
    },
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub struct MarkedRemoteNoEffect {
    database: DatabaseIncarnation,
    intent_id: uuid::Uuid,
    request: super::automatic_admission::AutomaticAdmission,
    attempt: crate::git::access::RoutineClaimAttempt,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl MarkedRemoteNoEffect {
    pub fn matches(
        self,
        database: DatabaseIncarnation,
        intent_id: uuid::Uuid,
        request: &super::automatic_admission::AutomaticAdmission,
        attempt: &crate::git::access::RoutineClaimAttempt,
    ) -> bool {
        self.database == database
            && self.intent_id == intent_id
            && &self.request == request
            && &self.attempt == attempt
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub enum MarkedRemoteResolveStoreResult {
    Admitted(Box<super::automatic_admission::MarkedRemoteAction>),
    PropertyAdmitted(Box<super::automatic_admission::MarkedAdmittedPropertyAction>),
    Lost(Box<super::automatic_admission::MarkedRemoteLoss>),
}

/// One actual prepared admission request. The automatic branch retains
/// the existing immutable coordination request rather than substituting
/// a manual key or computing a second claim identity.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub enum MarkedRoutineAdmission<'a> {
    Manual(super::operational::NewAdmittedRoutineRun<'a>),
    LocalAutomatic {
        request: &'a super::automatic_admission::AutomaticAdmission,
        expires_at: chrono::DateTime<chrono::Utc>,
    },
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl MarkedRoutineAdmission<'_> {
    pub fn run(&self) -> Result<super::operational::NewAdmittedRoutineRun<'_>, RoutineStoreError> {
        match self {
            Self::Manual(run) => Ok(run.clone()),
            Self::LocalAutomatic { request, .. } => request.run(),
        }
    }

    fn automatic(
        &self,
    ) -> Option<(
        &super::automatic_admission::AutomaticAdmission,
        chrono::DateTime<chrono::Utc>,
    )> {
        match self {
            Self::Manual(_) => None,
            Self::LocalAutomatic {
                request,
                expires_at,
            } => Some((request, *expires_at)),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub enum MarkedRoutineAdmitResult {
    ClearancePending(Box<super::model::RoutineRunRecord>),
    Manual(Box<super::operational::RoutineRunAdmitResult>),
    LocalAutomatic(super::automatic_admission::AutomaticAdmitResult),
    LocalPropertyAdmitted(Box<super::automatic_admission::MarkedAdmittedPropertyAction>),
}

/// Opaque observation produced only by the definite non-admission branch
/// of an actual concluded transaction in the exact verified database.
/// A later absent-row read cannot construct this observation.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub struct MarkedAdmissionNoEffect {
    database: DatabaseIncarnation,
    intent_id: uuid::Uuid,
    run_id: String,
    routine_id: String,
    definition_fingerprint: String,
    operation_key: Option<uuid::Uuid>,
    launch_id: Option<String>,
    admission: super::model::RoutineRunAdmission,
    automatic: Option<(
        super::automatic_admission::AutomaticAdmission,
        chrono::DateTime<chrono::Utc>,
    )>,
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl MarkedAdmissionNoEffect {
    pub fn matches(
        self,
        database: DatabaseIncarnation,
        intent_id: uuid::Uuid,
        request: &MarkedRoutineAdmission<'_>,
    ) -> bool {
        let Ok(run) = request.run() else {
            return false;
        };
        self.database == database
            && self.intent_id == intent_id
            && self.run_id == run.routine_run_id
            && self.routine_id == run.routine_id
            && self.definition_fingerprint == run.definition_fingerprint
            && self.operation_key == run.operation_key
            && self.launch_id.as_deref() == run.launch_id
            && &self.admission == run.admission
            && self
                .automatic
                .as_ref()
                .map(|(request, expiry)| (request, *expiry))
                == request.automatic()
    }
}

/// A mutable database's incarnation, not a content fingerprint. Never
/// open or close an extra descriptor to a live SQLite file just to observe
/// identity on Unix: that can release the process's POSIX file locks.
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg(not(windows))]
pub struct DatabaseIncarnation {
    device: u64,
    inode: u64,
    created: Option<std::time::SystemTime>,
}

#[cfg(not(windows))]
impl DatabaseIncarnation {
    /// Durable discovery needs creation identity as well as the live cache's
    /// device and inode. Missing native creation evidence cannot distinguish
    /// a reused inode after an owner restart.
    pub fn is_complete_for_discovery(&self) -> bool {
        self.inode != 0
            && self
                .created
                .is_some_and(|creation| creation.duration_since(std::time::UNIX_EPOCH).is_ok())
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        (metadata.is_file() && metadata.nlink() == 1).then(|| Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            created: metadata.created().ok(),
        })
    }
}

/// Windows file-incarnation evidence only, not proof that a filesystem is
/// local or supported. Prepared execution still requires the accepting
/// host's verified physical project lease and filesystem applicability.
#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DatabaseIncarnation {
    volume: u64,
    file_id: [u8; 16],
    created: u64,
}

#[cfg(windows)]
impl DatabaseIncarnation {
    /// Durable discovery requires the exact full native file identity and
    /// creation time. This validates the evidence shape, not store authority.
    pub fn is_complete_for_discovery(&self) -> bool {
        self.volume != 0 && self.file_id != [0; 16] && self.created != 0
    }

    fn from_file(file: &std::fs::File) -> Result<Self, RoutineStoreError> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DEVICE, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ID_INFO, FILE_TYPE_DISK, FileIdInfo,
            GetFileInformationByHandle, GetFileInformationByHandleEx, GetFileType,
        };

        let handle = file.as_raw_handle();
        let mut metadata = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns a live handle and both outputs have their
        // native layouts; the queries do not read or lock database contents.
        if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
            return Err(unavailable_file());
        }
        if unsafe { GetFileInformationByHandle(handle, &mut metadata) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if metadata.dwFileAttributes
            & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DEVICE)
            != 0
            || metadata.nNumberOfLinks != 1
        {
            return Err(unavailable_file());
        }
        let created = (u64::from(metadata.ftCreationTime.dwHighDateTime) << 32)
            | u64::from(metadata.ftCreationTime.dwLowDateTime);
        let mut id = FILE_ID_INFO::default();
        // SAFETY: the handle remains live, and FileIdInfo selects exactly
        // the initialized FILE_ID_INFO buffer of the provided size.
        if unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        if id.FileId.Identifier == [0; 16] || id.VolumeSerialNumber == 0 || created == 0 {
            return Err(unavailable_file());
        }
        Ok(Self {
            volume: id.VolumeSerialNumber,
            file_id: id.FileId.Identifier,
            created,
        })
    }

    fn inspect(path: &Path) -> Result<Option<Self>, RoutineStoreError> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{
            Foundation::ERROR_FILE_NOT_FOUND,
            Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
                FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            },
        };

        // Attribute-only access, permit SQLite readers/writers and never
        // follow a final reparse point. Opening a directory is permitted so
        // its actual kind can be refused, rather than mistaken for absence.
        match std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => Self::from_file(&file).map(Some),
            Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
impl DatabaseIncarnation {
    /// Identify an existing verified recovery store without opening or creating it.
    pub fn existing_recovery_store(space_dir: &Path) -> Option<Self> {
        observe_database_file(space_dir)
            .filter(|identity| identity.matches_existing_recovery_store(space_dir))
    }

    /// Reobserve the exact existing source without opening a competing SQLite
    /// descriptor or creating/recovering storage. This is not a row or
    /// settlement proof; it only preserves a prepared startup cut's source.
    pub fn matches_existing_recovery_store(&self, space_dir: &Path) -> bool {
        self.is_complete_for_discovery()
            && verify_storage_directory(space_dir).is_ok()
            && authority::storage_was_created(space_dir).is_ok_and(|ready| ready)
            && authority::recovery_required(space_dir).is_ok_and(|required| !required)
            && observe_database_file(space_dir) == Some(*self)
    }
}

/// Unlike a passive cached-pool observation, initialization must
/// distinguish actual absence from a link or unreadable evidence.
fn inspect_database_file(
    space_dir: &Path,
) -> Result<Option<DatabaseIncarnation>, RoutineStoreError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        match std::fs::symlink_metadata(storage::database_path(space_dir)) {
            Ok(metadata) => DatabaseIncarnation::from_metadata(&metadata)
                .map(Some)
                .ok_or_else(unavailable_file),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(windows)]
    {
        verify_storage_directory(space_dir)?;
        DatabaseIncarnation::inspect(&storage::database_path(space_dir))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = space_dir;
        Err(unavailable_file())
    }
}

fn observe_database_file(space_dir: &Path) -> Option<DatabaseIncarnation> {
    inspect_database_file(space_dir).ok().flatten()
}

fn verified_file_after_open(
    before: Option<DatabaseIncarnation>,
    space_dir: &Path,
) -> Option<DatabaseIncarnation> {
    let before = before?;
    (observe_database_file(space_dir) == Some(before)).then_some(before)
}

fn unavailable_file() -> RoutineStoreError {
    RoutineStoreError::General("Cannot verify the physical Routines database of this pool".into())
}

fn verify_storage_directory(space_dir: &Path) -> Result<(), RoutineStoreError> {
    let metadata = std::fs::symlink_metadata(space_dir.join(".svode"))?;
    if !metadata.is_dir() {
        return Err(unavailable_file());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(unavailable_file());
        }
    }
    Ok(())
}

/// Check the actual local evidence paths before opening SQLite for a
/// prepared admission. A missing marker is meaningful only when its
/// pathname is absent, not a dangling link or an inaccessible location.
fn verify_initialization_paths(space_dir: &Path) -> Result<(), RoutineStoreError> {
    verify_storage_directory(space_dir)?;
    let path = space_dir.join(".svode").join("local.json");
    #[cfg(windows)]
    {
        DatabaseIncarnation::inspect(&path).map(|_| ())
    }
    #[cfg(not(windows))]
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let valid = DatabaseIncarnation::from_metadata(&metadata).is_some();
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            let valid = metadata.is_file();
            if valid {
                Ok(())
            } else {
                Err(unavailable_file())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Never initialize a new database over leftover SQLite recovery files.
/// Their presence means the absent main file is not a proven unused store.
fn require_absent_sidecars(space_dir: &Path) -> Result<(), RoutineStoreError> {
    let path = storage::database_path(space_dir);
    let name = path.file_name().ok_or_else(unavailable_file)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = name.to_os_string();
        sidecar.push(suffix);
        match std::fs::symlink_metadata(path.with_file_name(sidecar)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(unavailable_file()),
        }
    }
    Ok(())
}

/// Reserve the one new file exclusively and record its incarnation
/// before opening any SQLite connection. The creation descriptor is
/// closed *before* SQLite touches the file, never beside live readers.
fn reserve_initial_database(space_dir: &Path) -> Result<DatabaseIncarnation, RoutineStoreError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(storage::database_path(space_dir))?;
        let identity =
            DatabaseIncarnation::from_metadata(&file.metadata()?).ok_or_else(unavailable_file)?;
        drop(file);
        Ok(identity)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(storage::database_path(space_dir))?;
        let identity = DatabaseIncarnation::from_file(&file)?;
        drop(file);
        Ok(identity)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = space_dir;
        Err(unavailable_file())
    }
}

fn require_same_incarnation(
    space_dir: &Path,
    expected: DatabaseIncarnation,
) -> Result<(), RoutineStoreError> {
    if observe_database_file(space_dir) != Some(expected) {
        return Err(unavailable_file());
    }
    Ok(())
}

async fn create_verified_initial_pool(
    space_dir: &Path,
    source: Option<&dyn CurrentShortSourceGuard>,
) -> Result<(SqlitePool, DatabaseIncarnation), RoutineStoreError> {
    verify_initialization_paths(space_dir)?;
    authority::require_unused_storage(space_dir)?;
    require_absent_sidecars(space_dir)?;
    if let Some(source) = source {
        source.recheck().await?;
    }
    let storage_dir = space_dir.join(".svode");
    let storage_identity = same_file::Handle::from_path(&storage_dir)?;
    let identity = reserve_initial_database(space_dir)?;
    verify_initialization_paths(space_dir)?;
    require_same_incarnation(space_dir, identity)?;
    require_absent_sidecars(space_dir)?;
    authority::require_unused_storage(space_dir)?;
    // A reappeared/missing file must never be implicitly created by
    // SQLite. Check the reserved incarnation again before schema changes.
    let pool = storage::open_reserved_pool(&storage::database_path(space_dir)).await?;
    let initialized = async {
        if let Some(source) = source {
            source.recheck().await?;
        }
        verify_initialization_paths(space_dir)?;
        require_same_incarnation(space_dir, identity)?;
        authority::require_unused_storage(space_dir)?;
        storage::initialize_schema(&pool).await?;
        if let Some(source) = source {
            source.recheck().await?;
        }
        require_same_incarnation(space_dir, identity)?;
        verify_initialization_paths(space_dir)?;
        authority::mark_initial_storage_ready(space_dir, || {
            verify_initialization_paths(space_dir)?;
            if same_file::Handle::from_path(&storage_dir)? != storage_identity {
                return Err(unavailable_file());
            }
            require_same_incarnation(space_dir, identity)
        })?;
        require_same_incarnation(space_dir, identity)?;
        Ok::<(), RoutineStoreError>(())
    }
    .await;
    if let Err(error) = initialized {
        // This unpublished candidate may no longer correspond to the
        // pathname. Close only its owned handles; do not probe, delete,
        // quarantine or reopen whichever file is there now.
        pool.close().await;
        return Err(error);
    }
    Ok((pool, identity))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReopenPolicy {
    OrdinaryCreate,
    Current,
    VerifiedCurrent,
    PrepareVerifiedInitial,
    CurrentShortSource,
}

impl ReopenPolicy {
    fn verify_file(self) -> bool {
        matches!(
            self,
            Self::VerifiedCurrent | Self::PrepareVerifiedInitial | Self::CurrentShortSource
        )
    }

    fn prepare_initial(self) -> bool {
        self == Self::PrepareVerifiedInitial
    }
}

/// A valid cold database with no legacy storage-generation marker needs
/// the ordinary marker before it can become an admitted execution store.
/// Do not give permission to a new writer or clear a recovery decision.
fn mark_existing_storage_ready(space_dir: &Path) -> Result<(), RoutineStoreError> {
    verify_initialization_paths(space_dir)?;
    if !authority::storage_was_created(space_dir)? {
        authority::mark_storage_ready(space_dir)?;
    }
    Ok(())
}

impl RoutineStoreState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Short operations may open a legacy store without performing repair.
    pub(crate) fn for_standalone() -> Self {
        Self {
            standalone: true,
            ..Self::default()
        }
    }

    pub(crate) fn require_existing_standalone_store(&self) {
        self.standalone_existing_only
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn standalone_requires_existing_store(&self) -> bool {
        self.standalone_existing_only
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Opt-in for one actual local server composition. Every reader of the
    /// same store uses this policy from its first open, including index
    /// updates. Short standalone sessions and the existing default do not.
    pub fn protected_initial_open(scope: Arc<dyn RoutineStoreScopeGuard>) -> Self {
        Self {
            protected_scope: Some(scope),
            ..Self::default()
        }
    }

    /// Startup inspection must never turn a missing or unverified old store
    /// into a new empty operational database, even through an ordinary reader.
    pub fn protected_startup_recovery(scope: Arc<dyn RoutineStoreScopeGuard>) -> Self {
        Self {
            startup_existing_only: true,
            ..Self::protected_initial_open(scope)
        }
    }

    pub fn is_protected(&self) -> bool {
        self.protected_scope.is_some()
    }

    async fn hold_scope(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<Option<Box<dyn Send + Sync>>, RoutineStoreError> {
        match &self.protected_scope {
            Some(guard) => Ok(Some(guard.hold(key, space_dir).await?)),
            None => Ok(None),
        }
    }

    fn protected_dir(
        &self,
        space_dir: &Path,
    ) -> Result<Option<Arc<same_file::Handle>>, RoutineStoreError> {
        if self.is_protected() {
            Ok(Some(Arc::new(same_file::Handle::from_path(space_dir)?)))
        } else {
            Ok(None)
        }
    }

    fn require_protected_dir(
        &self,
        space_dir: &Path,
        expected: Option<&Arc<same_file::Handle>>,
    ) -> Result<(), RoutineStoreError> {
        if self.is_protected()
            && expected.is_none_or(|identity| {
                same_file::Handle::from_path(space_dir).ok().as_ref() != Some(identity.as_ref())
            })
        {
            return Err(unavailable_file());
        }
        Ok(())
    }

    pub fn get_or_create<'a>(
        &'a self,
        key: &'a IndexKey,
        space_dir: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<SqlitePool, RoutineStoreError>> + Send + 'a>> {
        // Index publication uses this owner inside deeply nested mutation
        // futures. Keep the single shared open/verification state machine
        // behind this async boundary rather than embedding it in every
        // consumer's future layout.
        Box::pin(self.open_inner(key, space_dir, ReopenPolicy::OrdinaryCreate))
    }

    /// The embedded compatibility reader uses only the already opened
    /// shared operational pool. It never creates, reopens or resets a store
    /// to display history. Protected placements must use their exact hold.
    pub async fn read_cached_history(
        &self,
        owner: &super::model::ResolvedRoutineOwner,
        source: super::model::RoutineHistorySource,
        cursor: Option<&super::model::RoutineHistoryCursor>,
        limit: u32,
        live: &super::model::RoutineLiveEvidence,
    ) -> Result<super::model::RoutineHistoryPage, RoutineStoreError> {
        if self.is_protected() || owner.descriptor != source.owner {
            return Err(unavailable_file());
        }
        let lock = self
            .open_locks
            .lock()
            .await
            .get(&owner.index_key)
            .cloned()
            .ok_or_else(unavailable_file)?;
        let _guard = lock.lock_owned().await;
        let entry = self
            .cached(&owner.index_key)
            .await
            .ok_or_else(unavailable_file)?;
        let identity = observe_database_file(&owner.space_path).ok_or_else(unavailable_file)?;
        let check = || {
            if entry.pool.is_closed()
                || authority::recovery_required(&owner.space_path)?
                || observe_database_file(&owner.space_path) != Some(identity)
                || entry
                    .verified_file
                    .is_some_and(|expected| expected != identity)
            {
                return Err(unavailable_file());
            }
            Ok(())
        };
        check()?;
        let page =
            super::operational::read_history_page(&entry.pool, source, cursor, limit, |record| {
                live.for_run(&record.routine_run_id)
            })
            .await?;
        check()?;
        Ok(page)
    }

    /// Reconnect a lifecycle sink to the current operational store without
    /// creating or recovering storage outside the shared per-owner lock.
    pub async fn reopen_current(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<SqlitePool, RoutineStoreError> {
        self.open_inner(key, space_dir, ReopenPolicy::Current).await
    }

    /// Recovery must not trust a cached connection opened against a different
    /// file that later moved/reappeared at the registered Space path. Keep
    /// the same single pool owner and refuse unknown/stale evidence without
    /// closing live readers or constructing a competing pool.
    pub async fn reopen_current_verified(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<SqlitePool, RoutineStoreError> {
        self.open_inner(key, space_dir, ReopenPolicy::VerifiedCurrent)
            .await
    }

    /// Opt-in preparation of the verified operational store for an
    /// accepting runtime holding the exact physical project lease. It may
    /// reserve a never-initialized database, but cannot recreate a lost or
    /// corrupt store, replace a live unverified pool, or admit any work.
    pub async fn prepare_verified_initial(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<SqlitePool, RoutineStoreError> {
        self.open_inner(key, space_dir, ReopenPolicy::PrepareVerifiedInitial)
            .await
    }

    /// Observe only the incarnation already verified by this protected
    /// store owner. No opening, initialization, fallback or extra SQLite
    /// file descriptor. This is discovery evidence, not admission authority.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn observe_verified_incarnation(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<DatabaseIncarnation, RoutineStoreError> {
        Ok(self
            .hold_verified_discovery_store(key, space_dir)
            .await?
            .incarnation())
    }

    /// Retain the existing per-key open/close lock and physical source
    /// hold across positive discovery readback and its immediate native
    /// clearance effect. Never reopen, create or recover a store.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn hold_verified_discovery_store<'a>(
        &'a self,
        key: &IndexKey,
        space_dir: &'a Path,
    ) -> Result<VerifiedDiscoveryStore<'a>, RoutineStoreError> {
        if !self.is_protected() {
            return Err(unavailable_file());
        }
        let _scope = self.hold_scope(key, space_dir).await?;
        let lock = self
            .open_locks
            .lock()
            .await
            .get(key)
            .cloned()
            .ok_or_else(unavailable_file)?;
        let guard = lock.lock_owned().await;
        let scope = self.hold_scope(key, space_dir).await?;
        let entry = self.cached(key).await.ok_or_else(unavailable_file)?;
        let identity = entry.verified_file.ok_or_else(unavailable_file)?;
        if !identity.is_complete_for_discovery() {
            return Err(unavailable_file());
        }
        let store = VerifiedDiscoveryStore {
            store: self,
            space_dir,
            key: key.clone(),
            entry,
            identity,
            _guard: guard,
            _scope: scope,
            startup_scope: None,
            dormant: false,
        };
        store.recheck_incarnation()?;
        Ok(store)
    }

    /// Obtain only an existing, verified current store under the same
    /// physical claim and cache lock, before ordinary index readiness.
    /// The resulting guard has recovery/inspection, never live admission.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn hold_startup_discovery_store<'a>(
        &'a self,
        key: &IndexKey,
        space_dir: &'a Path,
    ) -> Result<VerifiedDiscoveryStore<'a>, RoutineStoreError> {
        if !self.startup_existing_only {
            return Err(unavailable_file());
        }
        let scope = self
            .protected_scope
            .as_ref()
            .ok_or_else(unavailable_file)?
            .hold_startup(key, space_dir)?;
        self.hold_registered_discovery_store(key, space_dir, scope, false)
            .await
    }

    /// Keep a verified registered source readable across owner restart
    /// before the ordinary project index has been opened. This guard
    /// cannot authorize admission or ordinary mutations.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn hold_dormant_discovery_store<'a>(
        &'a self,
        key: &IndexKey,
        space_dir: &'a Path,
    ) -> Result<VerifiedDiscoveryStore<'a>, RoutineStoreError> {
        let scope = self
            .protected_scope
            .as_ref()
            .ok_or_else(unavailable_file)?
            .hold_dormant(key, space_dir)?;
        self.hold_registered_discovery_store(key, space_dir, scope, true)
            .await
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    async fn hold_registered_discovery_store<'a>(
        &'a self,
        key: &IndexKey,
        space_dir: &'a Path,
        scope: Box<dyn StartupRoutineStoreHold>,
        dormant: bool,
    ) -> Result<VerifiedDiscoveryStore<'a>, RoutineStoreError> {
        if !self.startup_existing_only {
            return Err(unavailable_file());
        }
        scope.recheck()?;
        let identity = inspect_database_file(space_dir)?.ok_or_else(unavailable_file)?;
        if !identity.matches_existing_recovery_store(space_dir) {
            return Err(unavailable_file());
        }
        let dir = self.protected_dir(space_dir)?;
        let guard = self.key_lock(key).await.lock_owned().await;
        let recheck = || {
            scope.recheck()?;
            self.require_protected_dir(space_dir, dir.as_ref())?;
            if !identity.matches_existing_recovery_store(space_dir) {
                return Err(unavailable_file());
            }
            Ok(())
        };
        recheck()?;
        let entry = if let Some(entry) = self.cached(key).await {
            self.use_cached(space_dir, entry.clone(), ReopenPolicy::VerifiedCurrent)?;
            entry
        } else {
            let (pool, verified_file) = Self::open_existing_verified(space_dir, identity).await?;
            let mut pools = self.pools.lock().await;
            if let Err(error) = recheck() {
                // The candidate was never published. Do not reopen, repair
                // or touch whatever file/source now occupies the pathname.
                drop(pools);
                pool.close().await;
                return Err(error);
            }
            let entry = CachedRoutinePool {
                pool,
                verified_file,
                protected_dir: dir.clone(),
            };
            pools.insert(key.clone(), entry.clone());
            entry
        };
        if entry.verified_file != Some(identity) {
            return Err(unavailable_file());
        }
        let store = VerifiedDiscoveryStore {
            store: self,
            space_dir,
            key: key.clone(),
            entry,
            identity,
            _guard: guard,
            _scope: None,
            startup_scope: Some(scope),
            dormant,
        };
        store.recheck_incarnation()?;
        Ok(store)
    }

    async fn key_lock(&self, key: &IndexKey) -> Arc<Mutex<()>> {
        self.open_locks
            .lock()
            .await
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn cached(&self, key: &IndexKey) -> Option<CachedRoutinePool> {
        self.pools
            .lock()
            .await
            .get(key)
            .cloned()
            .filter(|entry| !entry.pool.is_closed())
    }

    fn use_cached(
        &self,
        space_dir: &Path,
        entry: CachedRoutinePool,
        policy: ReopenPolicy,
    ) -> Result<SqlitePool, RoutineStoreError> {
        self.require_protected_dir(space_dir, entry.protected_dir.as_ref())?;
        if self.startup_existing_only || self.standalone {
            verify_initialization_paths(space_dir)?;
            if !authority::storage_was_created(space_dir)?
                || authority::recovery_required(space_dir)?
                || entry.verified_file.is_none()
                || observe_database_file(space_dir) != entry.verified_file
            {
                return Err(unavailable_file());
            }
            return Ok(entry.pool);
        }
        if self.is_protected() && policy.verify_file() && authority::recovery_required(space_dir)? {
            return Err(unavailable_file());
        }
        if policy.verify_file()
            && (entry.verified_file.is_none()
                || observe_database_file(space_dir) != entry.verified_file)
        {
            return Err(unavailable_file());
        }
        if policy.prepare_initial() {
            mark_existing_storage_ready(space_dir)?;
            require_same_incarnation(space_dir, entry.verified_file.ok_or_else(unavailable_file)?)?;
        }
        Ok(entry.pool)
    }

    async fn open_inner(
        &self,
        key: &IndexKey,
        space_dir: &Path,
        policy: ReopenPolicy,
    ) -> Result<SqlitePool, RoutineStoreError> {
        let _scope = self.hold_scope(key, space_dir).await?;
        if policy == ReopenPolicy::OrdinaryCreate {
            if let Some(entry) = self.cached(key).await {
                let _current = self.hold_scope(key, space_dir).await?;
                return self.use_cached(space_dir, entry, policy);
            }
        }
        let lock = self.key_lock(key).await;
        let _guard = lock.lock().await;
        let _current = self.hold_scope(key, space_dir).await?;
        self.open_locked(key, space_dir, policy, None).await
    }

    /// One current admitted short observation, never the startup/recovery
    /// or generic path-based scope. Keep the same open/close lock until the
    /// index projection has finished using this exact operational pool.
    pub(crate) async fn hold_current_short_source<'a>(
        &'a self,
        source: &'a dyn CurrentShortSourceGuard,
    ) -> Result<CurrentShortRoutineStore<'a>, RoutineStoreError> {
        if !self.startup_existing_only || !self.is_protected() {
            return Err(unavailable_file());
        }
        source.recheck().await?;
        let key = source.key();
        let dir = source.space_dir();
        let guard = self.key_lock(key).await.lock_owned().await;
        source.recheck().await?;
        self.open_locked(key, dir, ReopenPolicy::CurrentShortSource, Some(source))
            .await?;
        let entry = self.cached(key).await.ok_or_else(unavailable_file)?;
        let store = CurrentShortRoutineStore {
            store: self,
            source,
            entry,
            _guard: guard,
        };
        store.recheck().await?;
        Ok(store)
    }

    /// An exact, positively created topology source uses the same strict
    /// initializer as the current guarded source owner. The caller retains
    /// its native creation evidence and verifies topology through the guard.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn prepare_verified_topology_initial(
        &self,
        source: &dyn CurrentShortSourceGuard,
    ) -> Result<(), RoutineStoreError> {
        let store = self.hold_current_short_source(source).await?;
        store.recheck().await
    }

    /// The actual native creator of a not-yet-registered child can
    /// initialize its verified database before the separate registration
    /// call. This uses the same owner/key lock and initializer, closes the
    /// candidate pool before returning, and publishes no extra cache key.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn prepare_verified_detached_topology_initial(
        &self,
        source: &dyn CurrentShortSourceGuard,
    ) -> Result<(), RoutineStoreError> {
        if !self.startup_existing_only
            || !self.is_protected()
            || source.key() != &IndexKey::Root(source.space_dir().to_path_buf())
        {
            return Err(unavailable_file());
        }
        source.recheck().await?;
        let _guard = self.key_lock(source.key()).await.lock_owned().await;
        source.recheck().await?;
        if self.cached(source.key()).await.is_some() {
            return Err(unavailable_file());
        }
        let dir = source.space_dir();
        verify_initialization_paths(dir)?;
        let (pool, identity) = if let Some(identity) = inspect_database_file(dir)? {
            let (pool, _) = Self::open_existing_verified(dir, identity).await?;
            (pool, identity)
        } else {
            create_verified_initial_pool(dir, Some(source)).await?
        };
        pool.close().await;
        source.recheck().await?;
        if !identity.matches_existing_recovery_store(dir) {
            return Err(unavailable_file());
        }
        Ok(())
    }

    /// Verify an existing physical child before the registry refers to
    /// it. Unlike fresh creation, this never creates a file or changes
    /// local authority. The unpublished inspection pool closes before the
    /// actual registered key consumes the exact same incarnation.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn observe_verified_detached_topology_existing(
        &self,
        source: &dyn CurrentShortSourceGuard,
    ) -> Result<DatabaseIncarnation, RoutineStoreError> {
        if !self.startup_existing_only
            || !self.is_protected()
            || source.key() != &IndexKey::Root(source.space_dir().to_path_buf())
        {
            return Err(unavailable_file());
        }
        source.recheck().await?;
        let _guard = self.key_lock(source.key()).await.lock_owned().await;
        source.recheck().await?;
        if self.cached(source.key()).await.is_some() {
            return Err(unavailable_file());
        }
        let dir = source.space_dir();
        let identity = inspect_database_file(dir)?.ok_or_else(unavailable_file)?;
        let (pool, _) = Self::open_existing_verified(dir, identity).await?;
        let result = async {
            let runs = super::operational::read_recovery_blockers(&pool).await?;
            let pending = super::automatic_admission::pending_remote_claims(&pool).await?;
            source.recheck().await?;
            if !runs.is_empty()
                || !pending.is_empty()
                || !identity.matches_existing_recovery_store(dir)
            {
                return Err(unavailable_file());
            }
            Ok(identity)
        }
        .await;
        pool.close().await;
        result
    }

    /// Inspect an exact retained predecessor source without authorizing an
    /// ordinary pool, initializing an absent file or altering authority.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn inspect_controlled_legacy_existing(
        &self,
        source: &dyn CurrentShortSourceGuard,
    ) -> Result<DatabaseIncarnation, RoutineStoreError> {
        if !self.startup_existing_only || !self.is_protected() {
            return Err(unavailable_file());
        }
        source.recheck().await?;
        let dir = source.space_dir();
        let scope = self
            .protected_scope
            .as_ref()
            .ok_or_else(unavailable_file)?
            .hold_startup(source.key(), dir)?;
        scope.recheck()?;
        let _guard = self.key_lock(source.key()).await.lock_owned().await;
        scope.recheck()?;
        source.recheck().await?;
        verify_initialization_paths(dir)?;
        if self.cached(source.key()).await.is_some()
            || !authority::storage_was_created(dir)?
            || authority::recovery_required(dir)?
        {
            return Err(unavailable_file());
        }
        let identity = inspect_database_file(dir)?.ok_or_else(unavailable_file)?;
        if !identity.is_complete_for_discovery() {
            return Err(unavailable_file());
        }
        storage::inspect_controlled_legacy_pool(&storage::database_path(dir)).await?;
        scope.recheck()?;
        source.recheck().await?;
        require_same_incarnation(dir, identity)?;
        Ok(identity)
    }

    /// Add only the existing current schema to the exact inspected
    /// predecessor. Ordinary startup cannot call this implicitly.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    pub async fn migrate_controlled_legacy_existing(
        &self,
        source: &dyn CurrentShortSourceGuard,
        identity: DatabaseIncarnation,
    ) -> Result<(), RoutineStoreError> {
        if !self.startup_existing_only || !self.is_protected() {
            return Err(unavailable_file());
        }
        source.recheck().await?;
        let dir = source.space_dir();
        let scope = self
            .protected_scope
            .as_ref()
            .ok_or_else(unavailable_file)?
            .hold_startup(source.key(), dir)?;
        scope.recheck()?;
        let _guard = self.key_lock(source.key()).await.lock_owned().await;
        scope.recheck()?;
        source.recheck().await?;
        verify_initialization_paths(dir)?;
        if self.cached(source.key()).await.is_some()
            || !authority::storage_was_created(dir)?
            || authority::recovery_required(dir)?
        {
            return Err(unavailable_file());
        }
        require_same_incarnation(dir, identity)?;
        storage::migrate_controlled_legacy_pool(&storage::database_path(dir), async || {
            scope.recheck()?;
            source.recheck().await?;
            require_same_incarnation(dir, identity)
        })
        .await?;
        scope.recheck()?;
        source.recheck().await?;
        let (pool, _) = Self::open_existing_verified(dir, identity).await?;
        let result = async {
            if !super::operational::read_recovery_blockers(&pool)
                .await?
                .is_empty()
                || !super::automatic_admission::pending_remote_claims(&pool)
                    .await?
                    .is_empty()
            {
                return Err(unavailable_file());
            }
            scope.recheck()?;
            source.recheck().await?;
            require_same_incarnation(dir, identity)?;
            Ok(())
        }
        .await;
        pool.close().await;
        result
    }

    async fn open_locked(
        &self,
        key: &IndexKey,
        space_dir: &Path,
        policy: ReopenPolicy,
        source: Option<&dyn CurrentShortSourceGuard>,
    ) -> Result<SqlitePool, RoutineStoreError> {
        check_short_source(source, key, space_dir).await?;
        if policy.prepare_initial() {
            verify_initialization_paths(space_dir)?;
            // Malformed authority cannot open/change even a cold DB.
            authority::storage_was_created(space_dir)?;
        }
        if let Some(entry) = self.cached(key).await {
            check_short_source(source, key, space_dir).await?;
            return self.use_cached(space_dir, entry, policy);
        }
        self.pools.lock().await.remove(key);
        check_short_source(source, key, space_dir).await?;
        let protected_dir = self.protected_dir(space_dir)?;
        let (pool, verified_file) = if self.is_protected() {
            self.open_protected(space_dir, policy, key, protected_dir.as_ref(), source)
                .await?
        } else if self.standalone {
            verify_initialization_paths(space_dir)?;
            let existing_only = self.standalone_requires_existing_store();
            match inspect_database_file(space_dir)? {
                Some(identity) if existing_only => {
                    Self::open_existing_verified(space_dir, identity).await?
                }
                Some(identity) => {
                    if authority::recovery_required(space_dir)? {
                        return Err(unavailable_file());
                    }
                    // Ordinary legacy stores keep their non-resetting
                    // additive schema upgrade. The same file must survive it.
                    let (pool, verified) =
                        Self::open_current(space_dir, ReopenPolicy::VerifiedCurrent, false).await?;
                    if let Err(error) = require_same_incarnation(space_dir, identity)
                        .and_then(|()| mark_existing_storage_ready(space_dir))
                    {
                        pool.close().await;
                        return Err(error);
                    }
                    (pool, verified)
                }
                None if !existing_only && policy == ReopenPolicy::OrdinaryCreate => {
                    let (pool, identity) = create_verified_initial_pool(space_dir, None).await?;
                    (pool, Some(identity))
                }
                None => return Err(unavailable_file()),
            }
        } else if policy == ReopenPolicy::OrdinaryCreate {
            Self::open_ordinary(space_dir, false).await?
        } else {
            Self::open_current(space_dir, policy, policy.prepare_initial()).await?
        };
        if self.is_protected() {
            let checked = async {
                let _scope = if source.is_none() {
                    self.hold_scope(key, space_dir).await?
                } else {
                    check_short_source(source, key, space_dir).await?;
                    None
                };
                self.require_protected_dir(space_dir, protected_dir.as_ref())
            }
            .await;
            if let Err(error) = checked {
                // Close only the unpublished handles; never touch the path
                // again when source admission/identity changed.
                pool.close().await;
                return Err(error);
            }
        }
        let entry = CachedRoutinePool {
            pool: pool.clone(),
            verified_file,
            protected_dir,
        };
        let mut pools = self.pools.lock().await;
        if let Some(source) = source {
            let checked = async {
                source.recheck().await?;
                // The pool-map lock may also have waited. Reverify the
                // exact file before publishing this cache generation.
                self.use_cached(space_dir, entry.clone(), policy)?;
                Ok::<(), RoutineStoreError>(())
            }
            .await;
            if let Err(error) = checked {
                drop(pools);
                pool.close().await;
                return Err(error);
            }
        }
        pools.insert(key.clone(), entry);
        Ok(pool)
    }

    async fn open_ordinary(
        space_dir: &Path,
        protected_fallback: bool,
    ) -> Result<(SqlitePool, Option<DatabaseIncarnation>), RoutineStoreError> {
        let before = observe_database_file(space_dir);
        let previously_created = authority::storage_was_created(space_dir)?;
        // A protected fallback must not turn lost/corrupt historical data
        // into a future execution proof. A preexisting file or retained
        // authority/recovery matters even if its old generation marker
        // is absent. Preserve the existing recovery/acknowledgement flow.
        let prior = previously_created
            || (protected_fallback
                && (before.is_some() || !authority::storage_is_unused(space_dir)?));
        let outcome = storage::open_pool(&storage::database_path(space_dir), prior).await?;
        if let Some(evidence) = outcome.recovery {
            if let Err(error) = authority::record_recovery(space_dir, evidence) {
                db::close_pool(&outcome.pool).await;
                return Err(error);
            }
        } else if !previously_created {
            if let Err(error) = authority::mark_storage_ready(space_dir) {
                db::close_pool(&outcome.pool).await;
                return Err(error);
            }
        }
        let verified = if protected_fallback {
            None
        } else {
            verified_file_after_open(before, space_dir)
        };
        Ok((outcome.pool, verified))
    }

    /// Attempt the exact same prepared initializer as an explicit execution
    /// open, before publishing any ordinary cold cache in this composition.
    /// Ordinary read recovery is allowed only on the still exact safe path;
    /// its file witness is deliberately discarded, including for a valid
    /// file opened after a refused preparation. No cached retrofit.
    async fn open_protected(
        &self,
        space_dir: &Path,
        policy: ReopenPolicy,
        key: &IndexKey,
        protected_dir: Option<&Arc<same_file::Handle>>,
        source: Option<&dyn CurrentShortSourceGuard>,
    ) -> Result<(SqlitePool, Option<DatabaseIncarnation>), RoutineStoreError> {
        verify_initialization_paths(space_dir)?;
        let before = inspect_database_file(space_dir)?;
        authority::storage_was_created(space_dir)?;
        if before.is_none() {
            require_absent_sidecars(space_dir)?;
        }
        if policy == ReopenPolicy::CurrentShortSource {
            // The actual startup-gated short scope may initialize only a
            // truly unused source. Existing protected storage is opened
            // strict/non-migrating; no ordinary recovery fallback.
            let source = source.ok_or_else(unavailable_file)?;
            source.recheck().await?;
            self.require_protected_dir(space_dir, protected_dir)?;
            if let Some(identity) = before {
                return Self::open_existing_verified(space_dir, identity).await;
            }
            let (pool, identity) = create_verified_initial_pool(space_dir, Some(source)).await?;
            return Ok((pool, Some(identity)));
        }
        if self.startup_existing_only {
            if before.is_none()
                || !authority::storage_was_created(space_dir)?
                || authority::recovery_required(space_dir)?
            {
                return Err(unavailable_file());
            }
            return Self::open_existing_verified(space_dir, before.ok_or_else(unavailable_file)?)
                .await;
        }
        let allow_create = matches!(
            policy,
            ReopenPolicy::OrdinaryCreate | ReopenPolicy::PrepareVerifiedInitial
        );
        let prepared = if authority::recovery_required(space_dir)? {
            Err(unavailable_file())
        } else {
            Self::open_current(
                space_dir,
                ReopenPolicy::PrepareVerifiedInitial,
                allow_create,
            )
            .await
        };
        match prepared {
            Ok(entry) => Ok(entry),
            Err(error) if policy.verify_file() => Err(error),
            Err(_preparation_error) => {
                let _scope = self.hold_scope(key, space_dir).await?;
                self.require_protected_dir(space_dir, protected_dir)?;
                verify_initialization_paths(space_dir)?;
                if inspect_database_file(space_dir)? != before {
                    return Err(unavailable_file());
                }
                if before.is_none() {
                    require_absent_sidecars(space_dir)?;
                }
                if policy == ReopenPolicy::OrdinaryCreate {
                    Self::open_ordinary(space_dir, true).await
                } else {
                    // A reconnect remains non-creating, even in this
                    // prepared composition; it never grants a witness
                    // for an ordinary recovery fallback.
                    let (pool, _) =
                        Self::open_current(space_dir, ReopenPolicy::Current, false).await?;
                    Ok((pool, None))
                }
            }
        }
    }

    async fn open_existing_verified(
        space_dir: &Path,
        identity: DatabaseIncarnation,
    ) -> Result<(SqlitePool, Option<DatabaseIncarnation>), RoutineStoreError> {
        verify_initialization_paths(space_dir)?;
        if !authority::storage_was_created(space_dir)? || authority::recovery_required(space_dir)? {
            return Err(unavailable_file());
        }
        require_same_incarnation(space_dir, identity)?;
        let pool = storage::reopen_existing_pool(&storage::database_path(space_dir)).await?;
        let checked = || {
            verify_initialization_paths(space_dir)?;
            if !authority::storage_was_created(space_dir)?
                || authority::recovery_required(space_dir)?
            {
                return Err(unavailable_file());
            }
            require_same_incarnation(space_dir, identity)
        };
        if let Err(error) = checked() {
            pool.close().await;
            return Err(error);
        }
        Ok((pool, Some(identity)))
    }

    async fn open_current(
        space_dir: &Path,
        policy: ReopenPolicy,
        allow_create: bool,
    ) -> Result<(SqlitePool, Option<DatabaseIncarnation>), RoutineStoreError> {
        let before = if policy.prepare_initial() {
            inspect_database_file(space_dir)?
        } else {
            observe_database_file(space_dir)
        };
        if policy.prepare_initial() && allow_create && before.is_none() {
            let (pool, identity) = create_verified_initial_pool(space_dir, None).await?;
            return Ok((pool, Some(identity)));
        }
        if policy.verify_file() && before.is_none() {
            return Err(unavailable_file());
        }
        if policy.prepare_initial() {
            require_same_incarnation(space_dir, before.ok_or_else(unavailable_file)?)?;
        }
        let pool = storage::reopen_current_pool(&storage::database_path(space_dir)).await?;
        let verified_file = verified_file_after_open(before, space_dir);
        if policy.verify_file() && verified_file.is_none() {
            if policy.prepare_initial() {
                pool.close().await;
            } else {
                db::close_pool(&pool).await;
            }
            return Err(unavailable_file());
        }
        if policy.prepare_initial() {
            let result = mark_existing_storage_ready(space_dir).and_then(|()| {
                require_same_incarnation(space_dir, verified_file.ok_or_else(unavailable_file)?)
            });
            if let Err(error) = result {
                pool.close().await;
                return Err(error);
            }
        }
        Ok((pool, verified_file))
    }

    pub async fn owner_paths(
        &self,
        key: &IndexKey,
        space_dir: &Path,
    ) -> Result<Vec<String>, RoutineStoreError> {
        let pool = self.get_or_create(key, space_dir).await?;
        Ok(sqlx::query_scalar::<_, String>(
            "SELECT owner_path FROM routine_owner_roots ORDER BY owner_path",
        )
        .fetch_all(&pool)
        .await?)
    }

    pub async fn close_key(&self, key: &IndexKey) {
        let lock = self.key_lock(key).await;
        let _guard = lock.lock().await;
        if let Some(pool) = self.pools.lock().await.remove(key) {
            tracing::info!(?key, "closing routines pool");
            db::close_pool(&pool.pool).await;
        }
    }

    pub async fn close_project(&self, project: &Path) {
        let mut keys = self
            .pools
            .lock()
            .await
            .keys()
            .filter(|key| key.project() == project)
            .cloned()
            .collect::<HashSet<_>>();
        keys.extend(
            self.open_locks
                .lock()
                .await
                .keys()
                .filter(|key| key.project() == project)
                .cloned(),
        );
        for key in keys {
            self.close_key(&key).await;
        }
    }

    pub async fn reconcile_project(
        &self,
        index_state: &crate::index::state::IndexRuntimeState,
        project: &Path,
    ) -> Result<(), super::service::RoutineServiceError> {
        let desired = index_state
            .keys_for_project(project)
            .await
            .into_iter()
            .collect::<HashSet<_>>();
        let stale = self
            .open_keys_for_project(project)
            .await
            .into_iter()
            .filter(|key| !desired.contains(key))
            .collect::<Vec<_>>();
        for key in stale {
            self.close_key(&key).await;
        }
        for key in desired {
            let dir = index_state.dir_for_key(&key).await?;
            self.get_or_create(&key, &dir).await?;
        }
        Ok(())
    }

    pub async fn close_all(&self) {
        let keys = self
            .open_locks
            .lock()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            self.close_key(&key).await;
        }
    }

    pub async fn open_keys_for_project(&self, project: &Path) -> Vec<IndexKey> {
        self.pools
            .lock()
            .await
            .keys()
            .filter(|key| key.project() == project)
            .cloned()
            .collect()
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
mod prepared_tests {
    use super::*;
    use std::fs;
    use std::io::ErrorKind;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::time::Duration;

    fn fixture() -> (tempfile::TempDir, IndexKey) {
        let root = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::create_dir(root.path().join(".svode")).unwrap();
        let key = IndexKey::Root(root.path().to_path_buf());
        (root, key)
    }

    async fn schema_version(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT version FROM schema_version")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    struct IsolatedScope;

    impl RoutineStoreScopeGuard for IsolatedScope {
        fn hold<'a>(
            &'a self,
            key: &'a IndexKey,
            space_dir: &'a Path,
        ) -> Pin<
            Box<dyn Future<Output = Result<Box<dyn Send + Sync>, RoutineStoreError>> + Send + 'a>,
        > {
            Box::pin(async move {
                if key.project() != space_dir {
                    return Err(unavailable_file());
                }
                Ok(Box::new(()) as Box<dyn Send + Sync>)
            })
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[derive(Default)]
    struct TestStartupScope {
        current: Arc<std::sync::atomic::AtomicBool>,
        ready: std::sync::atomic::AtomicBool,
    }

    #[tokio::test]
    async fn standalone_store_preserves_missing_and_corrupt_history() {
        let project = tempfile::tempdir().unwrap();
        let dir = project.path();
        std::fs::create_dir(dir.join(".svode")).unwrap();
        let key = IndexKey::Root(dir.to_path_buf());
        let database = storage::database_path(dir);
        let store = RoutineStoreState::for_standalone();

        store.get_or_create(&key, dir).await.unwrap();
        store.close_all().await;
        std::fs::remove_file(&database).unwrap();
        let authority = std::fs::read(dir.join(".svode/local.json")).unwrap();
        assert!(store.get_or_create(&key, dir).await.is_err());
        assert!(!database.exists());
        assert_eq!(
            std::fs::read(dir.join(".svode/local.json")).unwrap(),
            authority
        );

        let corrupt = b"unreadable prior history";
        std::fs::write(&database, corrupt).unwrap();
        assert!(store.get_or_create(&key, dir).await.is_err());
        assert_eq!(std::fs::read(&database).unwrap(), corrupt);
        assert_eq!(
            std::fs::read(dir.join(".svode/local.json")).unwrap(),
            authority
        );
        assert_eq!(
            std::fs::read_dir(dir.join(".svode"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().contains("quarantine"))
                .count(),
            0
        );

        let unproved = tempfile::tempdir().unwrap();
        let dir = unproved.path();
        std::fs::create_dir(dir.join(".svode")).unwrap();
        store.require_existing_standalone_store();
        assert!(
            store
                .get_or_create(&IndexKey::Root(dir.to_path_buf()), dir)
                .await
                .is_err()
        );
        assert!(!storage::database_path(dir).exists());
        assert!(!dir.join(".svode/local.json").exists());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    struct TestStartupHold(Arc<std::sync::atomic::AtomicBool>);

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    impl StartupRoutineStoreHold for TestStartupHold {
        fn recheck(&self) -> Result<(), RoutineStoreError> {
            if !self.0.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(unavailable_file());
            }
            Ok(())
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    impl RoutineStoreScopeGuard for TestStartupScope {
        fn hold<'a>(
            &'a self,
            key: &'a IndexKey,
            space_dir: &'a Path,
        ) -> Pin<
            Box<dyn Future<Output = Result<Box<dyn Send + Sync>, RoutineStoreError>> + Send + 'a>,
        > {
            Box::pin(async move {
                if key.project() != space_dir
                    || !self.ready.load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(unavailable_file());
                }
                Ok(Box::new(()) as Box<dyn Send + Sync>)
            })
        }

        fn hold_dormant(
            &self,
            key: &IndexKey,
            space_dir: &Path,
        ) -> Result<Box<dyn StartupRoutineStoreHold>, RoutineStoreError> {
            self.hold_startup(key, space_dir)
        }

        fn hold_startup(
            &self,
            key: &IndexKey,
            space_dir: &Path,
        ) -> Result<Box<dyn StartupRoutineStoreHold>, RoutineStoreError> {
            if key.project() != space_dir {
                return Err(unavailable_file());
            }
            let hold = TestStartupHold(self.current.clone());
            hold.recheck()?;
            Ok(Box::new(hold))
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    struct CurrentShortFixture {
        key: IndexKey,
        current: std::sync::atomic::AtomicBool,
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    impl CurrentShortSourceGuard for CurrentShortFixture {
        fn key(&self) -> &IndexKey {
            &self.key
        }

        fn space_dir(&self) -> &Path {
            self.key.project()
        }

        fn recheck(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<(), crate::index::IndexError>> + Send + '_>>
        {
            Box::pin(async move {
                if self.current.load(std::sync::atomic::Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err(crate::index::IndexError::Index(
                        "Current source lost".into(),
                    ))
                }
            })
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn guarded_short_targeted_publication_rechecks_after_actual_sql_writer_wait() {
        use crate::index::{
            state::IndexRuntimeState,
            update::{IndexUpdateState, publish_managed_path},
        };
        use crate::page::dates::SystemGitDateExecutor;
        use std::sync::atomic::Ordering::SeqCst;

        let (root, key) = fixture();
        let dir = root.path();
        crate::page::test_support::scaffold_space(dir, "Short");
        let item = dir.join("tasks/item.md");
        fs::create_dir(item.parent().unwrap()).unwrap();
        fs::write(dir.join("tasks/schema.yaml"), "columns: []\nviews: []\n").unwrap();
        fs::write(&item, "---\ntitle: Item\n---\nInitial\n").unwrap();

        let source = CurrentShortFixture {
            key: key.clone(),
            current: true.into(),
        };
        let owner = Arc::new(RoutineStoreState::protected_startup_recovery(Arc::new(
            TestStartupScope::default(),
        )));
        let original = owner.hold_current_short_source(&source).await.unwrap();
        let routines_pool = original.pool().clone();
        drop(original);
        let index = IndexRuntimeState::default();
        let index_pool = index
            .get_or_create_current_short_source(&source)
            .await
            .unwrap();
        let updates = IndexUpdateState::new(owner.clone());
        let sources: [&dyn CurrentShortSourceGuard; 1] = [&source];
        let scoped = updates.with_current_short_sources(&sources);
        let writer = routines_pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let mut pending = Box::pin(publish_managed_path(
            &index,
            &scoped,
            None::<&SystemGitDateExecutor>,
            dir,
            &item,
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut pending)
                .await
                .is_err()
        );
        assert!(
            owner.key_lock(&key).await.try_lock().is_err(),
            "the admitted publication must retain the same operational store while waiting"
        );
        source.current.store(false, SeqCst);
        writer.rollback().await.unwrap();
        assert!(pending.await.is_err());
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM routine_observation_baseline")
            .fetch_one(&routines_pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pages")
            .fetch_one(&index_pool)
            .await
            .unwrap();
        assert_eq!(count, 0);

        // Ordinary scope is not widened, including by a successful guarded
        // publication. The exact retained pool is reused on retry.
        assert!(updates.routines_pool(&index, &key).await.is_err());
        source.current.store(true, SeqCst);
        publish_managed_path(&index, &scoped, None::<&SystemGitDateExecutor>, dir, &item)
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM routine_observation_baseline")
            .fetch_one(&routines_pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pages WHERE file_path = 'tasks/item.md'")
                .fetch_one(&index_pool)
                .await
                .unwrap();
        assert_eq!(count, 1);
        assert_eq!(owner.open_keys_for_project(dir).await, [key]);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn guarded_short_compound_rollback_refuses_retargeted_sources() {
        use crate::index::update::IndexUpdateState;
        use crate::page::{PageError, write::SourceSnapshot};
        use std::sync::atomic::Ordering::SeqCst;
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("source");
        fs::create_dir(&root).unwrap();
        let path = root.join("note.md");
        fs::write(&path, b"before").unwrap();
        let source = CurrentShortFixture {
            key: IndexKey::Root(root.clone()),
            current: true.into(),
        };
        let updates = IndexUpdateState::new(Arc::new(
            RoutineStoreState::protected_startup_recovery(Arc::new(TestStartupScope::default())),
        ));
        let sources: [&dyn CurrentShortSourceGuard; 1] = [&source];
        let scoped = updates.with_current_short_sources(&sources);
        let snapshot = SourceSnapshot::capture(std::slice::from_ref(&path), None).unwrap();
        fs::write(&path, b"partially applied").unwrap();
        let original = parent.path().join("original");
        fs::rename(&root, &original).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(&path, b"replacement").unwrap();
        source.current.store(false, SeqCst);
        let error = snapshot
            .rollback_current(PageError::General("compound step failed".into()), &scoped)
            .await;
        assert!(
            matches!(error, PageError::Recovery { paths, .. } if paths == [path.display().to_string()])
        );
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert_eq!(
            fs::read(original.join("note.md")).unwrap(),
            b"partially applied"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn current_short_store_shares_key_lock_without_widening_ordinary_or_startup_scope() {
        use std::sync::atomic::Ordering::SeqCst;
        let (root, key) = fixture();
        let dir = root.path();
        let source = CurrentShortFixture {
            key: key.clone(),
            current: true.into(),
        };
        let ordinary = Arc::new(TestStartupScope::default());
        let owner = RoutineStoreState::protected_startup_recovery(ordinary.clone());
        assert!(owner.get_or_create(&key, dir).await.is_err());
        assert!(owner.hold_startup_discovery_store(&key, dir).await.is_err());
        assert!(!storage::database_path(dir).exists());

        let store = owner.hold_current_short_source(&source).await.unwrap();
        assert!(authority::storage_was_created(dir).unwrap());
        assert!(store.recheck().await.is_ok());
        let original = store.entry.verified_file.unwrap();
        let existing_pool = store.pool().clone();
        assert!(owner.get_or_create(&key, dir).await.is_err());
        assert!(owner.hold_startup_discovery_store(&key, dir).await.is_err());

        let mut queued = Box::pin(owner.hold_current_short_source(&source));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut queued)
                .await
                .is_err()
        );
        source.current.store(false, SeqCst);
        assert!(store.recheck().await.is_err());
        drop(store);
        assert!(queued.await.is_err());
        assert!(!existing_pool.is_closed());
        source.current.store(true, SeqCst);
        let again = owner.hold_current_short_source(&source).await.unwrap();
        assert!(again.entry.verified_file == Some(original));
        assert_eq!(owner.open_keys_for_project(dir).await, [key.clone()]);
        drop(again);
        ordinary.ready.store(true, SeqCst);
        assert!(owner.get_or_create(&key, dir).await.is_ok());
        owner.close_key(&key).await;
        assert!(existing_pool.is_closed());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn current_short_store_initial_marker_refuses_replaced_reservation_under_local_lock() {
        let (root, _) = fixture();
        let dir = root.path();
        let identity = reserve_initial_database(dir).unwrap();
        let original_path = storage::database_path(dir);
        let parked = dir.join(".svode/parked.db");
        fs::rename(&original_path, parked).unwrap();
        fs::write(&original_path, b"different file").unwrap();

        assert!(
            authority::mark_initial_storage_ready(dir, || {
                require_same_incarnation(dir, identity)
            })
            .is_err()
        );
        assert!(!authority::storage_was_created(dir).unwrap());
        assert_eq!(fs::read(&original_path).unwrap(), b"different file");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn current_short_store_refuses_lost_corrupt_unmarked_or_old_storage_without_repair() {
        for mode in ["lost", "corrupt", "unmarked", "old"] {
            let (root, key) = fixture();
            let dir = root.path();
            let path = storage::database_path(dir);
            let marker = dir.join(".svode/local.json");
            let old = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
            let pool = old.prepare_verified_initial(&key, dir).await.unwrap();
            if mode == "old" {
                let mut writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
                sqlx::query("DROP TABLE routine_event_queue")
                    .execute(&mut *writer)
                    .await
                    .unwrap();
                writer.commit().await.unwrap();
            }
            old.close_key(&key).await;
            match mode {
                "lost" => fs::remove_file(&path).unwrap(),
                "corrupt" => fs::write(&path, b"not sqlite").unwrap(),
                "unmarked" => fs::remove_file(&marker).unwrap(),
                _ => {}
            }
            let before = fs::read(&path).ok();
            let authority_before = fs::read(&marker).ok();
            let owner = RoutineStoreState::protected_startup_recovery(Arc::new(
                TestStartupScope::default(),
            ));
            let source = CurrentShortFixture {
                key,
                current: true.into(),
            };
            assert!(
                owner.hold_current_short_source(&source).await.is_err(),
                "{mode}"
            );
            assert!(owner.open_keys_for_project(dir).await.is_empty());
            assert_eq!(fs::read(&path).ok(), before, "{mode}");
            assert_eq!(fs::read(&marker).ok(), authority_before, "{mode}");
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn startup_existing_only_reuses_lock_cache_and_separates_ordinary_authority() {
        use std::sync::atomic::Ordering::SeqCst;
        let (root, key) = fixture();
        let dir = root.path();
        let old = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
        old.prepare_verified_initial(&key, dir).await.unwrap();
        let original = old.observe_verified_incarnation(&key, dir).await.unwrap();
        old.close_key(&key).await;
        let scope = Arc::new(TestStartupScope::default());
        scope.current.store(true, SeqCst);
        let store = RoutineStoreState::protected_startup_recovery(scope.clone());
        use super::super::operational::clearance_pending::{
            MarkedAdmissionClearance, OtherRoutineClearanceEvidence, RoutineClearanceSource,
        };
        use super::super::{
            boot_witness::RoutinePhysicalBootBinding,
            model::{RoutineExecutionOwner, RoutineOwnerDescriptor, RoutineOwnerKind},
        };
        let descriptor = RoutineOwnerDescriptor {
            kind: RoutineOwnerKind::Project,
            space_id: "root".into(),
            owner_path: ".".into(),
        };
        let physical = RoutinePhysicalBootBinding::new(
            "p-1-1".into(),
            "p-1-2".into(),
            "p-1-3".into(),
            "p-1-3".into(),
        )
        .unwrap();
        let evidence = MarkedAdmissionClearance {
            source: RoutineClearanceSource {
                project_id: "project",
                owner: &descriptor,
                routine_id: "routine",
                runtime: RoutineExecutionOwner {
                    machine_id: uuid::Uuid::new_v4(),
                    instance_id: uuid::Uuid::new_v4(),
                },
                physical: &physical,
            },
            other: OtherRoutineClearanceEvidence::default(),
            retained_unknown: false,
        };
        let dormant = store.hold_dormant_discovery_store(&key, dir).await.unwrap();
        assert!(dormant.incarnation() == original);
        assert!(dormant.require_ordinary().is_err());
        assert!(dormant.require_startup().is_err());
        drop(dormant);
        let verified = store.hold_startup_discovery_store(&key, dir).await.unwrap();
        assert!(verified.incarnation() == original);
        assert!(!verified.has_recovery_blockers().await.unwrap());
        assert!(
            verified
                .clearance_admission_blocker(&evidence)
                .await
                .is_err()
        );
        assert!(verified.require_ordinary().is_err());
        assert!(verified.require_startup().is_ok());
        assert!(store.get_or_create(&key, dir).await.is_err());
        assert!(
            store
                .hold_verified_discovery_store(&key, dir)
                .await
                .is_err()
        );

        // Same key lock retains the source throughout a queued open. A
        // changed claim cannot be substituted for the original attempt.
        let cached = store.cached(&key).await.unwrap().pool;
        let mut queued = Box::pin(store.hold_startup_discovery_store(&key, dir));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut queued)
                .await
                .is_err()
        );
        scope.current.store(false, SeqCst);
        assert!(verified.recheck_incarnation().is_err());
        drop(verified);
        assert!(queued.await.is_err());
        assert!(!cached.is_closed());

        // After ordinary readiness the same store/cache and no startup
        // permission are available; closing the owner closes both handles.
        scope.ready.store(true, SeqCst);
        let ordinary = store.get_or_create(&key, dir).await.unwrap();
        let guard = store
            .hold_verified_discovery_store(&key, dir)
            .await
            .unwrap();
        assert!(guard.incarnation() == original);
        assert!(guard.require_ordinary().is_ok());
        assert!(
            guard
                .clearance_admission_blocker(&evidence)
                .await
                .unwrap()
                .is_none()
        );
        assert!(guard.require_startup().is_err());
        drop(guard);
        store.close_key(&key).await;
        assert!(cached.is_closed() && ordinary.is_closed());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn scoped_manual_key_readback_validates_bound_history_and_both_store_holds() {
        use super::super::{
            boot_witness::{
                LocalBootObservation, RoutineBootScope, RoutineBootWitness,
                RoutinePhysicalBootBinding,
            },
            model::{
                RoutineAction, RoutineDefinition, RoutineExecutionAgent, RoutineExecutionOwner,
                RoutineExecutionTrigger, RoutineManualProjection, RoutineManualRequest,
                RoutineOwnerDescriptor, RoutineOwnerKind, RoutineRunAdmission, RoutineRunInitiator,
                RoutineTrigger,
            },
            operational::{
                NewAdmittedRoutineRun, RoutineRunAdmitResult, admit_run, read_run_by_id,
            },
        };
        use crate::runtime::identity::CallerIdentity;
        use std::sync::atomic::Ordering::SeqCst;
        use uuid::Uuid;

        let (root, key) = fixture();
        let dir = root.path();
        let original_store = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
        let pool = original_store
            .prepare_verified_initial(&key, dir)
            .await
            .unwrap();
        let operation = Uuid::new_v4();
        let caller = CallerIdentity {
            participant_id: Uuid::new_v4(),
            device_id: Uuid::new_v4(),
        };
        let runtime = RoutineExecutionOwner {
            machine_id: Uuid::new_v4(),
            instance_id: Uuid::new_v4(),
        };
        // A historical Collection need not exist today; the original
        // exact owner remains in the one Space store.
        let owner = RoutineOwnerDescriptor {
            kind: RoutineOwnerKind::Collection,
            space_id: "root".into(),
            owner_path: "Former Collection".into(),
        };
        let physical = RoutinePhysicalBootBinding::new(
            "p-1-1".into(),
            "p-1-2".into(),
            "p-1-3".into(),
            "p-1-3".into(),
        )
        .unwrap();
        let boot =
            LocalBootObservation::from_macos_read(runtime.machine_id, Uuid::new_v4()).unwrap();
        let boot_scope = RoutineBootScope {
            project_id: "project".into(),
            owner: owner.clone(),
            runtime,
            routine_id: "routine".into(),
            routine_run_id: "accepted".into(),
            launch_id: "launch".into(),
        };
        let mut admission = RoutineRunAdmission {
            project_id: boot_scope.project_id.clone(),
            owner: owner.clone(),
            runtime,
            executor: RoutineExecutionAgent::Agent {
                actor_id: "actor".into(),
                agent: Some("codex".into()),
            },
            trigger: RoutineExecutionTrigger::Manual,
            initiator: RoutineRunInitiator::Explicit { caller },
            manual_request: Some(RoutineManualRequest {
                confirmed_previous_run_id: None,
                projection: RoutineManualProjection::Interface,
                expected_fingerprint: None,
            }),
            boot_witness: RoutineBootWitness::new_bound(boot_scope.clone(), boot, physical.clone()),
            execution_scope_id: Some(Uuid::new_v4()),
            property_owner_boot_witness: None,
        };
        let definition = RoutineDefinition {
            name: Some("Example".into()),
            description: None,
            enabled: None,
            trigger: RoutineTrigger::Manual,
            action: RoutineAction::RunAgent {
                executor: "actor".into(),
            },
            body: "Original".into(),
        };
        let RoutineRunAdmitResult::Admitted(accepted) = admit_run(
            &pool,
            NewAdmittedRoutineRun {
                routine_run_id: "accepted",
                routine_id: "routine",
                definition_fingerprint: "fingerprint",
                definition: &definition,
                admission: &admission,
                operation_key: Some(operation),
                launch_id: Some("launch"),
                accepted_at: "2026-12-05T12:00:00Z".parse().unwrap(),
            },
        )
        .await
        .unwrap() else {
            panic!("fixture admitted record");
        };
        let ordinary = original_store
            .hold_verified_discovery_store(&key, dir)
            .await
            .unwrap();
        assert_eq!(
            ordinary
                .read_scoped_manual_run_by_key(
                    &owner,
                    "routine",
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical
                )
                .await
                .unwrap(),
            ScopedManualKeyRead::Existing(Box::new(accepted.clone())),
        );
        let space_owner = RoutineOwnerDescriptor {
            kind: RoutineOwnerKind::Project,
            space_id: "root".into(),
            owner_path: ".".into(),
        };
        assert_eq!(
            ordinary
                .read_scoped_manual_outcome_by_key(
                    &space_owner,
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical,
                )
                .await
                .unwrap(),
            ScopedManualKeyRead::Existing(Box::new(accepted.clone())),
        );
        // An outer key is scoped to the original address/instance/caller,
        // even if multiple historical per-definition keys exist in this Store.
        let second_scope = RoutineBootScope {
            routine_id: "second".into(),
            routine_run_id: "other-row".into(),
            launch_id: "another-launch".into(),
            ..boot_scope.clone()
        };
        let second_admission = RoutineRunAdmission {
            boot_witness: RoutineBootWitness::new_bound(
                second_scope.clone(),
                boot,
                physical.clone(),
            ),
            execution_scope_id: Some(Uuid::new_v4()),
            ..admission.clone()
        };
        assert!(matches!(
            admit_run(
                &pool,
                NewAdmittedRoutineRun {
                    routine_run_id: &second_scope.routine_run_id,
                    routine_id: &second_scope.routine_id,
                    definition_fingerprint: "fingerprint",
                    definition: &definition,
                    admission: &second_admission,
                    operation_key: Some(operation),
                    launch_id: Some(&second_scope.launch_id),
                    accepted_at: "2026-12-05T12:00:00Z".parse().unwrap(),
                },
            )
            .await
            .unwrap(),
            RoutineRunAdmitResult::Admitted(_)
        ));
        assert_eq!(
            ordinary
                .read_scoped_manual_outcome_by_key(
                    &space_owner,
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical,
                )
                .await
                .unwrap(),
            ScopedManualKeyRead::Mismatch,
        );
        sqlx::query("DELETE FROM routine_runs WHERE routine_run_id = 'other-row'")
            .execute(&pool)
            .await
            .unwrap();

        let wrong_physical = RoutinePhysicalBootBinding::new(
            "p-1-1".into(),
            "p-1-2".into(),
            "p-1-3".into(),
            "p-1-4".into(),
        )
        .unwrap();
        for (candidate_key, project, runtime, caller, physical) in [
            (Uuid::new_v4(), "project", runtime, caller, &physical),
            (operation, "other-project", runtime, caller, &physical),
            (
                operation,
                "project",
                RoutineExecutionOwner {
                    instance_id: Uuid::new_v4(),
                    ..runtime
                },
                caller,
                &physical,
            ),
            (
                operation,
                "project",
                RoutineExecutionOwner {
                    machine_id: Uuid::new_v4(),
                    ..runtime
                },
                caller,
                &physical,
            ),
            (
                operation,
                "project",
                runtime,
                CallerIdentity {
                    device_id: Uuid::new_v4(),
                    ..caller
                },
                &physical,
            ),
            (
                operation,
                "project",
                runtime,
                CallerIdentity {
                    participant_id: Uuid::new_v4(),
                    ..caller
                },
                &physical,
            ),
            (operation, "project", runtime, caller, &wrong_physical),
        ] {
            assert_eq!(
                ordinary
                    .read_scoped_manual_outcome_by_key(
                        &space_owner,
                        candidate_key,
                        project,
                        runtime,
                        caller,
                        RoutineManualProjection::Interface,
                        physical,
                    )
                    .await
                    .unwrap(),
                if candidate_key == operation {
                    ScopedManualKeyRead::Mismatch
                } else {
                    ScopedManualKeyRead::Absent
                },
            );
            assert_eq!(
                ordinary
                    .read_scoped_manual_run_by_key(
                        &owner,
                        "routine",
                        candidate_key,
                        project,
                        runtime,
                        caller,
                        RoutineManualProjection::Interface,
                        physical
                    )
                    .await
                    .unwrap(),
                if candidate_key == operation {
                    ScopedManualKeyRead::Mismatch
                } else {
                    ScopedManualKeyRead::Absent
                }
            );
        }
        assert_eq!(
            ordinary
                .read_scoped_manual_run_by_key(
                    &owner,
                    "routine",
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Agent,
                    &physical
                )
                .await
                .unwrap(),
            ScopedManualKeyRead::Mismatch,
        );
        let other_owner = RoutineOwnerDescriptor {
            space_id: "another-space".into(),
            ..owner.clone()
        };
        assert_eq!(
            ordinary
                .read_scoped_manual_run_by_key(
                    &other_owner,
                    "routine",
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical
                )
                .await
                .unwrap(),
            ScopedManualKeyRead::Mismatch,
        );
        assert_eq!(
            read_run_by_id(&pool, "accepted").await.unwrap(),
            Some(accepted.clone())
        );
        let incarnation = ordinary.incarnation();
        drop(ordinary);
        original_store.close_key(&key).await;
        assert!(pool.is_closed());

        let scope = Arc::new(TestStartupScope::default());
        scope.current.store(true, SeqCst);
        let recovery_store = RoutineStoreState::protected_startup_recovery(scope.clone());
        let recovery = recovery_store
            .hold_startup_discovery_store(&key, dir)
            .await
            .unwrap();
        assert!(recovery.incarnation() == incarnation);
        assert_eq!(
            recovery
                .read_scoped_manual_run_by_key(
                    &owner,
                    "routine",
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical
                )
                .await
                .unwrap(),
            ScopedManualKeyRead::Existing(Box::new(accepted.clone())),
        );
        assert_eq!(
            recovery
                .read_scoped_manual_outcome_by_key(
                    &space_owner,
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical,
                )
                .await
                .unwrap(),
            ScopedManualKeyRead::Existing(Box::new(accepted.clone())),
        );
        scope.current.store(false, SeqCst);
        assert!(
            recovery
                .read_scoped_manual_run_by_key(
                    &owner,
                    "routine",
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical
                )
                .await
                .is_err()
        );
        scope.current.store(true, SeqCst);

        // Fixture-only row changes: a previously bound physical admission
        // without original request metadata remains readable as history,
        // but is neither an absent key nor exact replay authority.
        let pool = &recovery.entry.pool;
        let original_request = admission.manual_request.take().unwrap();
        sqlx::query("UPDATE routine_runs SET admission_json = ? WHERE routine_run_id = 'accepted'")
            .bind(serde_json::to_string(&admission).unwrap())
            .execute(pool)
            .await
            .unwrap();
        assert!(
            read_run_by_id(pool, "accepted")
                .await
                .unwrap()
                .unwrap()
                .admission
                .unwrap()
                .manual_request
                .is_none()
        );
        assert_eq!(
            recovery
                .read_scoped_manual_run_by_key(
                    &owner,
                    "routine",
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical
                )
                .await
                .unwrap(),
            ScopedManualKeyRead::Mismatch,
        );
        // A corrupt bound request is not legacy and cannot establish
        // history. Neither a wrong projection nor invalid shape is absence.
        let mut corrupted = serde_json::to_value(&admission).unwrap();
        corrupted["manualRequest"] = serde_json::json!({
            "projection": "unexpected",
            "expectedFingerprint": null,
        });
        sqlx::query("UPDATE routine_runs SET admission_json = ? WHERE routine_run_id = 'accepted'")
            .bind(serde_json::to_string(&corrupted).unwrap())
            .execute(pool)
            .await
            .unwrap();
        assert!(
            recovery
                .read_scoped_manual_run_by_key(
                    &owner,
                    "routine",
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical
                )
                .await
                .is_err()
        );

        // A missing physical binding is likewise refused, even with an
        // exact original request.
        admission.manual_request = Some(original_request);
        admission.boot_witness = RoutineBootWitness::new(boot_scope, boot);
        sqlx::query("UPDATE routine_runs SET admission_json = ? WHERE routine_run_id = 'accepted'")
            .bind(serde_json::to_string(&admission).unwrap())
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(
            recovery
                .read_scoped_manual_run_by_key(
                    &owner,
                    "routine",
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical
                )
                .await
                .unwrap(),
            ScopedManualKeyRead::Mismatch,
        );
        sqlx::query("UPDATE routine_runs SET admission_json = ?, definition_json = 'invalid' WHERE routine_run_id = 'accepted'")
            .bind(serde_json::to_string(&accepted.admission).unwrap())
            .execute(pool).await.unwrap();
        assert!(
            recovery
                .read_scoped_manual_run_by_key(
                    &owner,
                    "routine",
                    operation,
                    "project",
                    runtime,
                    caller,
                    RoutineManualProjection::Interface,
                    &physical
                )
                .await
                .is_err()
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn startup_existing_only_cold_open_rejects_file_replaced_while_waiting_for_key() {
        use std::sync::atomic::Ordering::SeqCst;
        let (root, key) = fixture();
        let dir = root.path();
        let old = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
        old.prepare_verified_initial(&key, dir).await.unwrap();
        old.close_key(&key).await;
        let scope = Arc::new(TestStartupScope::default());
        scope.current.store(true, SeqCst);
        let store = RoutineStoreState::protected_startup_recovery(scope);
        let held = store.key_lock(&key).await.lock_owned().await;
        let mut queued = Box::pin(store.hold_startup_discovery_store(&key, dir));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut queued)
                .await
                .is_err()
        );
        let path = storage::database_path(dir);
        let original = path.with_extension("original");
        fs::rename(&path, &original).unwrap();
        fs::copy(&original, &path).unwrap();
        drop(held);
        assert!(queued.await.is_err());
        assert!(store.cached(&key).await.is_none());
        assert!(original.is_file() && path.is_file());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn startup_existing_only_refuses_missing_corrupt_old_and_modified_schema_without_repair()
    {
        use sqlx::sqlite::SqliteConnectOptions;
        use std::sync::atomic::Ordering::SeqCst;
        for mode in [
            "absent",
            "corrupt",
            "old",
            "modified",
            "missing-table",
            "unmarked",
            "non-wal",
        ] {
            let (root, key) = fixture();
            let dir = root.path();
            let db_path = storage::database_path(dir);
            let authority_path = dir.join(".svode/local.json");
            let old = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
            let pool = old.prepare_verified_initial(&key, dir).await.unwrap();
            // Hold a single schema writer for the fixture DDL, avoiding
            // stale statement/schema views on a different pool connection.
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            match mode {
                "old" => {
                    sqlx::query("DROP INDEX idx_routine_runs_unsettled")
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                    sqlx::query("ALTER TABLE routine_runs DROP COLUMN scope_cessation_at")
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
                "modified" => {
                    sqlx::query("DROP INDEX idx_routine_runs_unsettled")
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                    sqlx::query("CREATE UNIQUE INDEX idx_routine_runs_unsettled ON routine_runs(owner_path, routine_id) WHERE terminal_status IS NULL").execute(&mut *tx).await.unwrap();
                }
                "missing-table" => {
                    sqlx::query("DROP TABLE routine_event_queue")
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
                _ => (),
            }
            tx.commit().await.unwrap();
            old.close_key(&key).await;
            if mode == "non-wal" {
                let current = SqlitePool::connect_with(
                    SqliteConnectOptions::new()
                        .filename(&db_path)
                        .create_if_missing(false),
                )
                .await
                .unwrap();
                assert_eq!(
                    sqlx::query_scalar::<_, String>("PRAGMA journal_mode=DELETE")
                        .fetch_one(&current)
                        .await
                        .unwrap(),
                    "delete"
                );
                current.close().await;
            }
            match mode {
                "absent" => fs::remove_file(&db_path).unwrap(),
                "corrupt" => fs::write(&db_path, b"not sqlite").unwrap(),
                "unmarked" => fs::remove_file(&authority_path).unwrap(),
                _ => (),
            }
            let schema = async || {
                let pool = SqlitePool::connect_with(
                    SqliteConnectOptions::new()
                        .filename(&db_path)
                        .create_if_missing(false),
                )
                .await
                .unwrap();
                let schema = sqlx::query_scalar::<_, String>(
                    "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
                pool.close().await;
                schema
            };
            let before_schema = if matches!(mode, "old" | "modified" | "missing-table") {
                Some(schema().await)
            } else {
                None
            };
            let authority = fs::read(&authority_path).ok();
            let scope = Arc::new(TestStartupScope::default());
            scope.current.store(true, SeqCst);
            let store = RoutineStoreState::protected_startup_recovery(scope.clone());
            assert!(
                store.hold_startup_discovery_store(&key, dir).await.is_err(),
                "{mode}"
            );
            assert!(store.cached(&key).await.is_none());
            // The post-clean ordinary protected policy must not migrate
            // or repair these stores either.
            scope.ready.store(true, SeqCst);
            assert!(store.get_or_create(&key, dir).await.is_err(), "{mode}");
            assert!(
                store.prepare_verified_initial(&key, dir).await.is_err(),
                "{mode}"
            );
            assert_eq!(fs::read(&authority_path).ok(), authority, "{mode}");
            if let Some(before) = before_schema {
                assert_eq!(schema().await, before, "{mode}");
            }
            if mode == "absent" {
                assert!(!db_path.exists());
            }
            if mode == "corrupt" {
                assert_eq!(fs::read(&db_path).unwrap(), b"not sqlite");
            }
            if mode == "non-wal" {
                let current = SqlitePool::connect_with(
                    SqliteConnectOptions::new()
                        .filename(&db_path)
                        .create_if_missing(false),
                )
                .await
                .unwrap();
                assert_eq!(
                    sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
                        .fetch_one(&current)
                        .await
                        .unwrap(),
                    "delete"
                );
                current.close().await;
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn discovery_incarnation_observes_only_the_current_verified_cache() {
        let (root, key) = fixture();
        let store = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
        assert!(
            store
                .observe_verified_incarnation(&key, root.path())
                .await
                .is_err()
        );
        assert!(!storage::database_path(root.path()).exists());
        let pool = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        let first = store
            .observe_verified_incarnation(&key, root.path())
            .await
            .unwrap();
        assert!(first.is_complete_for_discovery());
        let serialized = serde_json::to_vec(&first).unwrap();
        let decoded = serde_json::from_slice::<DatabaseIncarnation>(&serialized).unwrap();
        assert!(first == decoded);
        assert!(!pool.is_closed());

        // The same physical file moved out and a different regular file
        // given the same name must not be mistaken for this live cache.
        let db_path = storage::database_path(root.path());
        let moved = root.path().join("original.sqlite");
        fs::rename(&db_path, &moved).unwrap();
        fs::copy(&moved, &db_path).unwrap();
        assert!(
            store
                .observe_verified_incarnation(&key, root.path())
                .await
                .is_err()
        );
        assert!(!pool.is_closed());
        fs::remove_file(&db_path).unwrap();
        fs::rename(&moved, &db_path).unwrap();
        assert!(
            first
                == store
                    .observe_verified_incarnation(&key, root.path())
                    .await
                    .unwrap()
        );
        store.close_key(&key).await;
        assert!(
            store
                .observe_verified_incarnation(&key, root.path())
                .await
                .is_err()
        );

        // A separately opened default owner is not a source of this proof.
        let ordinary = RoutineStoreState::new();
        ordinary.get_or_create(&key, root.path()).await.unwrap();
        assert!(
            ordinary
                .observe_verified_incarnation(&key, root.path())
                .await
                .is_err()
        );
        ordinary.close_key(&key).await;
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn scheduler_maintenance_compares_original_row_and_rechecks_before_commit() {
        use crate::routines::{
            model::{RoutineSkipReason, RoutineSkipRecord},
            operational::{RoutineScheduleState, latest_confirmed_skip},
        };
        let (root, key) = fixture();
        let store = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
        store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        let verified = store
            .hold_verified_discovery_store(&key, root.path())
            .await
            .unwrap();
        let baseline = RoutineScheduleState {
            definition_fingerprint: "initial".into(),
            checkpoint_at: "2026-08-01T00:00:00Z".into(),
            next_run_at: "2026-08-01T09:00:00Z".into(),
        };
        assert!(
            verified
                .compare_scheduler_schedule(".", "id", None, &baseline, None, None, || Ok(()))
                .await
                .unwrap()
        );
        let next = RoutineScheduleState {
            checkpoint_at: "2026-08-02T00:00:00Z".into(),
            next_run_at: "2026-08-02T09:00:00Z".into(),
            ..baseline.clone()
        };
        assert!(
            !verified
                .compare_scheduler_schedule(".", "id", None, &next, None, None, || Ok(()))
                .await
                .unwrap()
        );
        assert_eq!(
            verified.automatic_schedule_state(".", "id").await.unwrap(),
            Some(baseline.clone())
        );
        let skip = RoutineSkipRecord::new(
            "2026-08-01T09:00:00Z".parse().unwrap(),
            RoutineSkipReason::MissedSchedulePolicy,
        );
        // Fail the repeated real pre-commit source check after the state
        // update, proving rollback instead of a partial checkpoint change.
        let checks = std::cell::Cell::new(0);
        assert!(
            verified
                .compare_scheduler_schedule(
                    ".",
                    "id",
                    Some(&baseline),
                    &next,
                    None,
                    Some(&skip),
                    || {
                        checks.set(checks.get() + 1);
                        if checks.get() == 2 {
                            Err(RoutineStoreError::General("changed source".into()))
                        } else {
                            Ok(())
                        }
                    }
                )
                .await
                .is_err()
        );
        assert_eq!(checks.get(), 2);
        assert_eq!(
            latest_confirmed_skip(&verified.entry.pool, ".", "id")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            verified.automatic_schedule_state(".", "id").await.unwrap(),
            Some(baseline.clone())
        );
        assert!(
            verified
                .compare_scheduler_schedule(
                    ".",
                    "id",
                    Some(&baseline),
                    &next,
                    None,
                    Some(&skip),
                    || Ok(())
                )
                .await
                .unwrap()
        );
        assert_eq!(
            verified.automatic_schedule_state(".", "id").await.unwrap(),
            Some(next)
        );
        assert_eq!(
            latest_confirmed_skip(&verified.entry.pool, ".", "id")
                .await
                .unwrap(),
            Some(skip)
        );
    }

    #[tokio::test]
    async fn protected_first_reader_and_preparation_share_the_same_verified_pool() {
        let (root, key) = fixture();
        let store = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
        assert!(store.reopen_current(&key, root.path()).await.is_err());
        assert!(!storage::database_path(root.path()).exists());
        let (ordinary, explicit) = tokio::join!(
            store.get_or_create(&key, root.path()),
            store.prepare_verified_initial(&key, root.path()),
        );
        let ordinary = ordinary.unwrap();
        let explicit = explicit.unwrap();
        let verified = store
            .reopen_current_verified(&key, root.path())
            .await
            .unwrap();
        assert_eq!(schema_version(&ordinary).await, 1);
        assert!(!authority::recovery_required(root.path()).unwrap());
        assert!(!authority::read_key(root.path(), "root").unwrap());
        store.close_key(&key).await;
        assert!(ordinary.is_closed() && explicit.is_closed() && verified.is_closed());

        // Cold reconnect of the existing current file also uses preparation.
        let reopened = store.reopen_current(&key, root.path()).await.unwrap();
        let verified = store
            .reopen_current_verified(&key, root.path())
            .await
            .unwrap();
        store.close_key(&key).await;
        assert!(reopened.is_closed() && verified.is_closed());
    }

    #[tokio::test]
    async fn protected_lost_and_corrupt_history_stay_unverified_even_after_reopen() {
        for corrupt in [false, true] {
            let (root, key) = fixture();
            let path = storage::database_path(root.path());
            if corrupt {
                fs::write(&path, b"invalid database").unwrap();
                // A corrupt existing file is prior evidence even without a
                // generation marker (e.g. from an old reader).
            } else {
                authority::mark_storage_ready(root.path()).unwrap();
            }
            authority::set_key(root.path(), "root", true).unwrap();
            let store = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
            let ordinary = store.get_or_create(&key, root.path()).await.unwrap();
            assert_eq!(schema_version(&ordinary).await, 1);
            assert!(authority::recovery_required(root.path()).unwrap());
            assert!(!authority::read_key(root.path(), "root").unwrap());
            for _ in 0..2 {
                assert!(
                    store
                        .prepare_verified_initial(&key, root.path())
                        .await
                        .is_err()
                );
                assert!(
                    store
                        .reopen_current_verified(&key, root.path())
                        .await
                        .is_err()
                );
                assert!(
                    store
                        .pools
                        .lock()
                        .await
                        .get(&key)
                        .unwrap()
                        .verified_file
                        .is_none()
                );
            }
            store.close_key(&key).await;
            let read = store.reopen_current(&key, root.path()).await.unwrap();
            assert_eq!(schema_version(&read).await, 1);
            assert!(
                store
                    .reopen_current_verified(&key, root.path())
                    .await
                    .is_err()
            );
            assert!(authority::recovery_required(root.path()).unwrap());
            store.close_key(&key).await;
        }
    }

    #[tokio::test]
    async fn protected_unknown_paths_never_fall_back_to_ordinary_creation() {
        let (root, key) = fixture();
        let store = RoutineStoreState::protected_initial_open(Arc::new(IsolatedScope));
        let path = storage::database_path(root.path());
        let orphan = path.with_file_name(format!(
            "{}-wal",
            path.file_name().unwrap().to_string_lossy()
        ));
        fs::write(&orphan, b"orphan").unwrap();
        assert!(store.get_or_create(&key, root.path()).await.is_err());
        assert!(!path.exists());
        assert_eq!(fs::read(&orphan).unwrap(), b"orphan");
        assert!(!authority::storage_was_created(root.path()).unwrap());

        fs::remove_file(orphan).unwrap();
        let local = root.path().join(".svode/local.json");
        fs::write(&local, b"{bad").unwrap();
        assert!(store.get_or_create(&key, root.path()).await.is_err());
        assert!(!path.exists());
        assert_eq!(fs::read(&local).unwrap(), b"{bad");
    }

    #[tokio::test]
    async fn verified_fresh_initialization_publishes_one_pool_and_reuses_it_with_live_readers() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        assert!(inspect_database_file(root.path()).unwrap().is_none());
        let (first, second) = tokio::join!(
            store.prepare_verified_initial(&key, root.path()),
            store.prepare_verified_initial(&key, root.path()),
        );
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(schema_version(&first).await, 1);
        assert_eq!(schema_version(&second).await, 1);
        assert!(authority::storage_was_created(root.path()).unwrap());
        assert!(!authority::recovery_required(root.path()).unwrap());
        assert!(!authority::read_key(root.path(), "root").unwrap());
        #[cfg(unix)]
        {
            let metadata = fs::symlink_metadata(storage::database_path(root.path())).unwrap();
            assert_eq!(metadata.nlink(), 1);
            assert_eq!(metadata.mode() & 0o077, 0);
        }
        let observed = inspect_database_file(root.path()).unwrap().unwrap();
        assert!(store.pools.lock().await.get(&key).unwrap().verified_file == Some(observed));

        let mut held = first.acquire().await.unwrap();
        let verified = tokio::time::timeout(
            Duration::from_secs(2),
            store.reopen_current_verified(&key, root.path()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!first.is_closed() && !second.is_closed() && !verified.is_closed());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&mut *held)
                .await
                .unwrap(),
            1
        );
        drop(held);
        store.close_key(&key).await;
        // Closing the single cached owner closes every acquired clone.
        assert!(first.is_closed() && second.is_closed() && verified.is_closed());
    }

    #[tokio::test]
    async fn preparation_never_retrofits_or_closes_a_live_unverified_ordinary_pool() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let ordinary = store.get_or_create(&key, root.path()).await.unwrap();
        assert!(
            store
                .pools
                .lock()
                .await
                .get(&key)
                .unwrap()
                .verified_file
                .is_none()
        );
        let mut connection = ordinary.acquire().await.unwrap();
        let before = fs::read(root.path().join(".svode/local.json")).unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(2),
                store.prepare_verified_initial(&key, root.path()),
            )
            .await
            .unwrap()
            .is_err()
        );
        assert!(!ordinary.is_closed());
        assert!(
            store
                .pools
                .lock()
                .await
                .get(&key)
                .unwrap()
                .verified_file
                .is_none()
        );
        assert_eq!(
            fs::read(root.path().join(".svode/local.json")).unwrap(),
            before
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&mut *connection)
                .await
                .unwrap(),
            1
        );
        drop(connection);
        store.close_key(&key).await;
    }

    #[tokio::test]
    async fn verified_existing_file_is_reopened_and_marked_without_using_a_second_pool_owner() {
        let (root, key) = fixture();
        let original = storage::open_pool(&storage::database_path(root.path()), false)
            .await
            .unwrap()
            .pool;
        // A valid existing DB from an older reader may have no authority
        // marker; retain its contents and establish the ordinary marker.
        sqlx::query("INSERT INTO routine_owner_roots(owner_path) VALUES ('existing')")
            .execute(&original)
            .await
            .unwrap();
        db::close_pool(&original).await;
        assert!(!authority::storage_was_created(root.path()).unwrap());

        let store = RoutineStoreState::new();
        let local = root.path().join(".svode/local.json");
        let path = storage::database_path(root.path());
        let original_bytes = fs::read(&path).unwrap();
        fs::write(&local, "{invalid").unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&local).unwrap(), "{invalid");
        assert_eq!(fs::read(&path).unwrap(), original_bytes);
        fs::remove_file(local).unwrap();

        let pool = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        assert!(authority::storage_was_created(root.path()).unwrap());
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT owner_path FROM routine_owner_roots")
                .fetch_one(&pool)
                .await
                .unwrap(),
            "existing"
        );
        let verified = store
            .reopen_current_verified(&key, root.path())
            .await
            .unwrap();
        store.close_key(&key).await;
        assert!(pool.is_closed() && verified.is_closed());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preparation_refuses_a_replaced_cached_file_and_never_closes_the_original_pool() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let pool = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        let mut reader = pool.acquire().await.unwrap();
        let path = storage::database_path(root.path());
        let parked = path.with_extension("parked");
        fs::rename(&path, &parked).unwrap();
        fs::copy(&parked, &path).unwrap();
        let replacement = fs::read(&path).unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(2),
                store.prepare_verified_initial(&key, root.path()),
            )
            .await
            .unwrap()
            .is_err()
        );
        assert!(!pool.is_closed());
        assert_eq!(fs::read(&path).unwrap(), replacement);
        fs::rename(&parked, &path).unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&mut *reader)
                .await
                .unwrap(),
            1
        );
        drop(reader);
        let verified = store
            .reopen_current_verified(&key, root.path())
            .await
            .unwrap();
        store.close_key(&key).await;
        assert!(pool.is_closed() && verified.is_closed());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_attribute_observation_does_not_disturb_a_live_sqlite_writer() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let pool = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        let before = inspect_database_file(root.path()).unwrap().unwrap();
        let mut writer = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO routine_owner_roots(owner_path) VALUES ('writing')")
            .execute(&mut *writer)
            .await
            .unwrap();

        // Attribute queries share the database's content handles and do
        // not acquire byte-range locks or retain a second serving owner.
        let verified = store
            .reopen_current_verified(&key, root.path())
            .await
            .unwrap();
        assert!(require_same_incarnation(root.path(), before).is_ok());
        assert_eq!(schema_version(&verified).await, 1);
        writer.commit().await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT owner_path FROM routine_owner_roots")
                .fetch_one(&verified)
                .await
                .unwrap(),
            "writing"
        );
        assert!(require_same_incarnation(root.path(), before).is_ok());
        store.close_key(&key).await;
        assert!(pool.is_closed() && verified.is_closed());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_stale_incarnation_refuses_cached_pool_without_closing_it() {
        let (root, key) = fixture();
        let path = storage::database_path(root.path());
        let stale = reserve_initial_database(root.path()).unwrap();
        // Preserve the former file to ensure the replacement really has
        // a distinct Windows file identity (not merely different bytes).
        fs::rename(&path, path.with_extension("retained")).unwrap();
        let store = RoutineStoreState::new();
        let pool = store
            .prepare_verified_initial(&key, root.path())
            .await
            .unwrap();
        let current = inspect_database_file(root.path()).unwrap().unwrap();
        assert!(current != stale);
        // SQLite's Win32 VFS does not grant delete sharing on ordinary
        // connections. Test the retained stale witness policy independently
        // of that OS protection, using the actual earlier file identity.
        store
            .pools
            .lock()
            .await
            .get_mut(&key)
            .unwrap()
            .verified_file = Some(stale);
        let mut reader = pool.acquire().await.unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(
            store
                .reopen_current_verified(&key, root.path())
                .await
                .is_err()
        );
        assert!(!pool.is_closed());
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT version FROM schema_version")
                .fetch_one(&mut *reader)
                .await
                .unwrap(),
            1
        );
        drop(reader);
        assert!(require_same_incarnation(root.path(), current).is_ok());
        store
            .pools
            .lock()
            .await
            .get_mut(&key)
            .unwrap()
            .verified_file = Some(current);
        assert!(
            store
                .reopen_current_verified(&key, root.path())
                .await
                .is_ok()
        );
        store.close_key(&key).await;
        assert!(pool.is_closed());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_refuses_database_directory_and_hard_linked_authority_marker() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let path = storage::database_path(root.path());
        fs::create_dir(&path).unwrap();
        assert!(inspect_database_file(root.path()).is_err());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(path.is_dir());
        fs::remove_dir(&path).unwrap();

        let outside = root.path().join("other-local.json");
        fs::write(&outside, "{}").unwrap();
        let marker = root.path().join(".svode/local.json");
        fs::hard_link(&outside, &marker).unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "{}");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "{}");
        assert!(!path.exists());
        assert!(store.pools.lock().await.is_empty());
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires native Windows symlink creation capability for the temporary reparse fixtures"]
    async fn windows_refuses_reparse_evidence_without_following_targets() {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let path = storage::database_path(root.path());
        let outside = root.path().join("outside");
        // A dangling link is not proven absence; a valid link is not an
        // ordinary single-link regular file at the registered path.
        symlink_file(&outside, &path).unwrap();
        assert!(inspect_database_file(root.path()).is_err());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(!outside.exists());
        fs::write(&outside, "independent").unwrap();
        assert!(inspect_database_file(root.path()).is_err());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "independent");
        fs::remove_file(&path).unwrap();

        let marker = root.path().join(".svode/local.json");
        symlink_file(&outside, &marker).unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "independent");
        assert!(!path.exists());
        fs::remove_file(&marker).unwrap();

        let outside_dir = root.path().join("other-storage");
        fs::create_dir(&outside_dir).unwrap();
        let local_storage = root.path().join(".svode");
        fs::remove_dir(&local_storage).unwrap();
        symlink_dir(&outside_dir, &local_storage).unwrap();
        assert!(inspect_database_file(root.path()).is_err());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(fs::read_dir(&outside_dir).unwrap().next().is_none());
        fs::remove_dir(&local_storage).unwrap();
        assert!(store.pools.lock().await.is_empty());
    }

    #[tokio::test]
    async fn preparation_refuses_lost_or_corrupt_prior_storage_and_preserves_authority() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        authority::mark_storage_ready(root.path()).unwrap();
        authority::set_key(root.path(), "root", true).unwrap();
        let config = root.path().join(".svode/local.json");
        let before = fs::read(&config).unwrap();
        let path = storage::database_path(root.path());
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert!(!path.exists());
        assert_eq!(fs::read(&config).unwrap(), before);
        fs::write(&path, "not a SQLite database").unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "not a SQLite database");
        assert_eq!(fs::read(&config).unwrap(), before);
        assert!(authority::read_key(root.path(), "root").unwrap());
        assert!(store.pools.lock().await.is_empty());
        assert!(
            !fs::read_dir(root.path().join(".svode"))
                .unwrap()
                .any(|entry| entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("routines.db.corrupt-"))
        );
    }

    #[tokio::test]
    async fn preparation_refuses_orphan_sidecars_links_and_unknown_local_evidence() {
        let (root, key) = fixture();
        let store = RoutineStoreState::new();
        let path = storage::database_path(root.path());
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = path.with_file_name(format!("routines.db{suffix}"));
            fs::write(&sidecar, "retained").unwrap();
            assert!(
                store
                    .prepare_verified_initial(&key, root.path())
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&sidecar).unwrap(), "retained");
            assert!(!path.exists());
            fs::remove_file(sidecar).unwrap();
        }
        assert!(!authority::storage_was_created(root.path()).unwrap());
        let outside = root.path().join("outside");
        #[cfg(unix)]
        {
            symlink(&outside, &path).unwrap();
            assert!(
                store
                    .prepare_verified_initial(&key, root.path())
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_link(&path).unwrap(), outside);
            assert!(!outside.exists());
            fs::remove_file(&path).unwrap();
        }
        fs::write(&outside, "independent").unwrap();
        fs::hard_link(&outside, &path).unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "independent");
        fs::remove_file(&path).unwrap();

        let local = root.path().join(".svode/local.json");
        fs::write(&local, "{invalid").unwrap();
        assert!(
            store
                .prepare_verified_initial(&key, root.path())
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&local).unwrap(), "{invalid");
        assert!(!path.exists());
        fs::remove_file(&local).unwrap();
        #[cfg(unix)]
        {
            let absent = root.path().join("absent-config");
            symlink(&absent, &local).unwrap();
            assert!(
                store
                    .prepare_verified_initial(&key, root.path())
                    .await
                    .is_err()
            );
            assert_eq!(fs::read_link(&local).unwrap(), absent);
            assert!(!path.exists() && !absent.exists());
            fs::remove_file(&local).unwrap();
            let outside_dir = root.path().join("other-storage");
            fs::create_dir(&outside_dir).unwrap();
            fs::remove_dir(root.path().join(".svode")).unwrap();
            symlink(&outside_dir, root.path().join(".svode")).unwrap();
            assert!(
                store
                    .prepare_verified_initial(&key, root.path())
                    .await
                    .is_err()
            );
            assert!(fs::read_dir(&outside_dir).unwrap().next().is_none());
        }
        assert!(store.pools.lock().await.is_empty());
    }

    #[test]
    fn exclusive_reservation_and_incarnation_check_refuse_path_reappearance_or_replacement() {
        let (root, _) = fixture();
        let path = storage::database_path(root.path());
        assert!(inspect_database_file(root.path()).unwrap().is_none());
        fs::write(&path, "reappeared").unwrap();
        assert!(matches!(
            reserve_initial_database(root.path()),
            Err(RoutineStoreError::Io(error)) if error.kind() == ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "reappeared");
        fs::remove_file(&path).unwrap();

        let identity = reserve_initial_database(root.path()).unwrap();
        assert!(require_same_incarnation(root.path(), identity).is_ok());
        let parked = path.with_extension("parked");
        fs::rename(&path, &parked).unwrap();
        fs::write(&path, "replacement").unwrap();
        assert!(require_same_incarnation(root.path(), identity).is_err());
        assert!(fs::read(&parked).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
    }

    #[test]
    fn initial_marker_recheck_preserves_newly_recorded_recovery_evidence() {
        let (root, _) = fixture();
        // The initial absence observation cannot authorize clearing a
        // recovery marker created before file initialization completes.
        authority::require_unused_storage(root.path()).unwrap();
        authority::record_recovery(
            root.path(),
            storage::RecoveryEvidence {
                reason: "missing",
                quarantine_files: vec!["retained".into()],
            },
        )
        .unwrap();
        let config = root.path().join(".svode/local.json");
        let before = fs::read(&config).unwrap();
        assert!(authority::mark_initial_storage_ready(root.path(), || Ok(())).is_err());
        assert_eq!(fs::read(&config).unwrap(), before);
        assert!(authority::recovery_required(root.path()).unwrap());
    }
}
