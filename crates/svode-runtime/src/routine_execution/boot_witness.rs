//! Trusted boot-session observation on the local host, not a bridge operation.

use chrono::{DateTime, Utc};
use svode_agents::{
    AcpLaunch, AgentRuntimeError, ConnectionLease, LaunchRefused, LaunchValues,
    host::sessions::AgentSessionHost, identity::SessionKey,
};
use svode_core::process::execution_scope::{ExecutionScopePlan, ExecutionScopeWitness};
use svode_core::routines::{
    RoutineStoreError,
    boot_witness::{
        LocalBootObservation, RoutineBootScope, RoutineBootWitness, RoutinePhysicalBootBinding,
    },
    model::{ResolvedRoutineOwner, RoutineExecutionAgent, RoutineRunAdmission},
    operational::{RoutineRunChangeResult, recover_admitted_run_after_boot},
    operational::{bind_admitted_execution_scope, read_run_by_id},
    service::RoutineServiceError,
};
pub use svode_core::runtime::identity::native_observation::BootSessionReadError;
use svode_core::runtime::identity::native_observation::{
    NativeBootPlatform, read_native_boot_session,
};

use crate::{
    identity::{ProjectAddressError, RuntimeHost},
    local::{LocalError, LocalOwner, ProjectLease},
    project_runtime::ProjectRuntime,
};

/// This takes the accepting host's identity, never a client-provided machine
/// or boot ID. The physical project and old-owner guard belongs to recovery.
pub fn observe_local_boot_session(
    host: &RuntimeHost,
) -> Result<LocalBootObservation, BootSessionReadError> {
    let boot = read_native_boot_session()?;
    let machine = host.identity().machine.id;
    match boot.platform() {
        NativeBootPlatform::Macos => {
            LocalBootObservation::from_macos_read(machine, boot.kernel_uuid())
        }
        NativeBootPlatform::Linux => {
            LocalBootObservation::from_linux_read(machine, boot.kernel_uuid())
        }
    }
    .ok_or(BootSessionReadError::InvalidIdentity)
}

#[derive(Debug, thiserror::Error)]
pub enum RoutineBootRecoveryError {
    #[error(transparent)]
    Observation(#[from] BootSessionReadError),
    #[error(transparent)]
    Ownership(#[from] LocalError),
    #[error(transparent)]
    Address(#[from] ProjectAddressError),
    #[error(transparent)]
    Routine(#[from] RoutineServiceError),
    #[error(transparent)]
    Store(#[from] RoutineStoreError),
    #[error("The registered Routine source or runtime owner does not match")]
    WrongScope,
    #[error("The prior local runtime instance is still alive")]
    OldOwnerLive,
    #[error("The admitted Routine execution has no verified fresh process scope")]
    UnboundExecution,
}

/// Capture the immutable observation before accepting a spawn. The caller
/// persists it in the existing run admission, never in an already admitted
/// record. The current owner and registered source, not the request or an
/// environment variable, provide the physical binding.
pub fn prepare_bound_boot_witness(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    scope: &RoutineBootScope,
) -> Result<RoutineBootWitness, RoutineBootRecoveryError> {
    prepare_with_observation(host, owner, lease, scope, observe_local_boot_session(host)?)
}

fn prepare_with_observation(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    scope: &RoutineBootScope,
    observation: LocalBootObservation,
) -> Result<RoutineBootWitness, RoutineBootRecoveryError> {
    if scope.runtime.instance_id != host.identity().instance_id {
        return Err(RoutineBootRecoveryError::WrongScope);
    }
    let (source, binding) = resolve_physical_source(host, owner, lease, scope)?;
    // A new admission needs a real current owner. Recovery below never
    // requires the definition (or its collection) to still exist.
    use svode_core::routines::{
        model::{RoutineOwnerInputKind, RoutineOwnerKind},
        service::resolve_owner,
    };
    let input_kind = match scope.owner.kind {
        RoutineOwnerKind::Project | RoutineOwnerKind::Space => {
            RoutineOwnerInputKind::RegisteredSpace
        }
        RoutineOwnerKind::Collection => RoutineOwnerInputKind::CollectionDirectory,
    };
    let current = resolve_owner(
        &source.project_path,
        &source.space_path,
        &scope.owner.space_id,
        &scope.owner.owner_path,
        input_kind,
    )?;
    if current.descriptor != scope.owner {
        return Err(RoutineBootRecoveryError::WrongScope);
    }
    RoutineBootWitness::new_bound(scope.clone(), observation, binding)
        .ok_or(RoutineBootRecoveryError::WrongScope)
}

/// The sole host-side process preparation for one local ACP Routine run.
/// Its random scope intent must be part of the *initial* committed
/// admission. It is consumed once and cannot be rebuilt from a stored ID.
pub struct PreparedLocalRoutineExecution {
    scope: RoutineBootScope,
    boot: RoutineBootWitness,
    plan: ExecutionScopePlan,
}

impl PreparedLocalRoutineExecution {
    pub fn prepare(
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        scope: RoutineBootScope,
    ) -> Result<Self, RoutineBootRecoveryError> {
        Self::prepare_with_boot(host, owner, lease, scope, observe_local_boot_session(host)?)
    }

    fn prepare_with_boot(
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        scope: RoutineBootScope,
        observation: LocalBootObservation,
    ) -> Result<Self, RoutineBootRecoveryError> {
        let boot = prepare_with_observation(host, owner, lease, &scope, observation)?;
        Ok(Self {
            scope,
            boot,
            plan: ExecutionScopePlan::new(),
        })
    }

    /// Put both fields into the existing admission before committing it;
    /// never retrofit the intent to a previous run.
    pub fn bind_initial_admission(
        &self,
        admission: &mut RoutineRunAdmission,
    ) -> Result<(), RoutineBootRecoveryError> {
        if admission.runtime != self.scope.runtime
            || admission.project_id != self.scope.project_id
            || admission.owner != self.scope.owner
            || !matches!(admission.executor, RoutineExecutionAgent::Agent { .. })
            || admission.boot_witness.is_some()
            || admission.execution_scope_id.is_some()
        {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        admission.boot_witness = Some(self.boot.clone());
        admission.execution_scope_id = Some(self.plan.id());
        Ok(())
    }

    /// The caller owns admission, lifecycle/holds and launch resolution
    /// (subsequent slices). This method prepares the actual single
    /// AgentSessionHost connection of the verified local run; it is not a
    /// dispatcher, does not send a prompt and is not routed over R2.
    pub async fn start(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        agents: &AgentSessionHost,
        launch: AcpLaunch,
        values: &LaunchValues,
    ) -> Result<(SessionKey, ConnectionLease), LaunchRefused> {
        self.start_with_reader(
            host,
            owner,
            lease,
            project_runtime,
            agents,
            launch,
            values,
            || observe_local_boot_session(host),
        )
        .await
    }

    async fn start_with_reader(
        self,
        host: &RuntimeHost,
        owner: &LocalOwner,
        lease: &ProjectLease,
        project_runtime: &ProjectRuntime,
        agents: &AgentSessionHost,
        launch: AcpLaunch,
        values: &LaunchValues,
        read_boot: impl Fn() -> Result<LocalBootObservation, BootSessionReadError>,
    ) -> Result<(SessionKey, ConnectionLease), LaunchRefused> {
        let refuse = |error: RoutineBootRecoveryError| LaunchRefused {
            error: AgentRuntimeError::Spawn {
                message: error.to_string(),
            },
            left: None,
        };
        let PreparedLocalRoutineExecution { scope, boot, plan } = self;
        let observe = || -> Result<_, RoutineBootRecoveryError> {
            let current = prepare_with_observation(host, owner, lease, &scope, read_boot()?)?;
            if current != boot {
                return Err(RoutineBootRecoveryError::WrongScope);
            }
            let (source, _) = resolve_physical_source(host, owner, lease, &scope)?;
            Ok(source)
        };
        let source = observe().map_err(refuse)?;
        let cwd = std::fs::canonicalize(&launch.cwd)
            .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope))?;
        let project = std::fs::canonicalize(&source.project_path)
            .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope))?;
        if !cwd.starts_with(&project) {
            return Err(refuse(RoutineBootRecoveryError::WrongScope));
        }
        let mut launch = launch;
        launch.cwd.clone_from(&cwd);
        let launch_folder = same_file::Handle::from_path(&cwd)
            .map_err(|_| refuse(RoutineBootRecoveryError::WrongScope))?;
        let agent = launch.agent.clone();
        let pool = project_runtime
            .routines()
            .reopen_current_verified(&source.index_key, &source.space_path)
            .await
            .map_err(|error| refuse(error.into()))?;
        let record = read_run_by_id(&pool, &scope.routine_run_id)
            .await
            .map_err(|error| refuse(error.into()))?
            .ok_or_else(|| refuse(RoutineBootRecoveryError::UnboundExecution))?;
        if !record.matches_unbound_execution_scope(&scope, &boot, plan.id())
            || record.admission.as_ref().is_none_or(|admission| {
                !matches!(&admission.executor, RoutineExecutionAgent::Agent { agent: Some(expected), .. } if expected == &agent)
            })
        {
            return Err(refuse(RoutineBootRecoveryError::UnboundExecution));
        }
        // Recheck physical ownership under the same lease after preparing
        // the OS scope; then make the scope binding crash-durable before
        // the common process owner can release its gate.
        let bind_scope = &scope;
        let bind_boot = &boot;
        let bind_cwd = &cwd;
        let bind_source = &source;
        let bind = |witness: ExecutionScopeWitness| async move {
            let current = observe().map_err(|error| refuse(error).error)?;
            if bind_source.index_key != current.index_key
                || std::fs::canonicalize(bind_cwd).ok().as_ref() != Some(bind_cwd)
                || same_file::Handle::from_path(bind_cwd).ok().as_ref() != Some(&launch_folder)
            {
                return Err(refuse(RoutineBootRecoveryError::WrongScope).error);
            }
            let current_pool = project_runtime
                .routines()
                .reopen_current_verified(&current.index_key, &current.space_path)
                .await
                .map_err(|error| refuse(error.into()).error)?;
            let result =
                bind_admitted_execution_scope(&current_pool, bind_scope, bind_boot, &witness)
                    .await
                    .map_err(|error| refuse(error.into()).error)?;
            if result != RoutineRunChangeResult::Applied {
                return Err(refuse(RoutineBootRecoveryError::UnboundExecution).error);
            }
            Ok(())
        };
        agents
            .launch_prepared_session(&scope.launch_id, launch, &cwd, values, plan, bind)
            .await
    }
}

/// Recover only a previously bound local run under a new physical owner.
/// This is a preparation API, not a scheduler, dispatch or admission entry.
pub async fn recover_run_after_local_boot(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    project_runtime: &ProjectRuntime,
    scope: &RoutineBootScope,
) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
    recover_with_observation(
        host,
        owner,
        lease,
        project_runtime,
        scope,
        observe_local_boot_session(host)?,
        Utc::now(),
    )
    .await
}

async fn recover_with_observation(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    project_runtime: &ProjectRuntime,
    scope: &RoutineBootScope,
    observation: LocalBootObservation,
    observed_at: DateTime<Utc>,
) -> Result<RoutineRunChangeResult, RoutineBootRecoveryError> {
    let (source, binding) = resolve_physical_source(host, owner, lease, scope)?;
    require_old_owner_ended(owner, scope)?;
    // Use the same per-owner pool and initializer lock. No creating,
    // rebuilding or quarantining an absent or damaged store for recovery.
    project_runtime
        .routines()
        .reopen_current_verified(&source.index_key, &source.space_path)
        .await?;
    // Re-resolve after the asynchronous reopen, while the exact physical
    // lease is still held. Core re-reads the row and compares this binding
    // in the same write transaction that applies the terminal outcome.
    let (current, current_binding) = resolve_physical_source(host, owner, lease, scope)?;
    if source.index_key != current.index_key || binding != current_binding {
        return Err(RoutineBootRecoveryError::WrongScope);
    }
    require_old_owner_ended(owner, scope)?;
    let pool = project_runtime
        .routines()
        .reopen_current_verified(&current.index_key, &current.space_path)
        .await?;
    Ok(recover_admitted_run_after_boot(
        &pool,
        scope,
        &current_binding,
        Some(observation),
        observed_at,
    )
    .await?)
}

fn require_old_owner_ended(
    owner: &LocalOwner,
    scope: &RoutineBootScope,
) -> Result<(), RoutineBootRecoveryError> {
    if owner.instance_alive(scope.runtime.instance_id)? {
        return Err(RoutineBootRecoveryError::OldOwnerLive);
    }
    Ok(())
}

fn resolve_physical_source(
    host: &RuntimeHost,
    owner: &LocalOwner,
    lease: &ProjectLease,
    scope: &RoutineBootScope,
) -> Result<(ResolvedRoutineOwner, RoutinePhysicalBootBinding), RoutineBootRecoveryError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use crate::identity::ProjectAddress;
        use svode_core::routines::{
            model::{RoutineOwnerInputKind, RoutineOwnerKind},
            service::resolve_owner,
        };
        let address = ProjectAddress {
            machine_id: scope.runtime.machine_id,
            project_id: scope.project_id.clone(),
        };
        let space_id = &scope.owner.space_id;
        let space =
            host.resolve_space(&address, (space_id != "root").then_some(space_id.as_str()))?;
        // Resolve the registered Space itself to get the existing
        // operational store key. The immutable historic collection owner
        // belongs to the run record, not today's collection/definition.
        let source = resolve_owner(
            &space.project_path,
            &space.space_path,
            space_id,
            ".",
            RoutineOwnerInputKind::RegisteredSpace,
        )?;
        if scope.owner.kind != RoutineOwnerKind::Collection && source.descriptor != scope.owner {
            return Err(RoutineBootRecoveryError::WrongScope);
        }
        let [installation, ownership, project, space] =
            owner.physical_project_keys(host, lease, &source.project_path, &source.space_path)?;
        let binding = RoutinePhysicalBootBinding::new(installation, ownership, project, space)
            .ok_or(RoutineBootRecoveryError::WrongScope)?;
        Ok((source, binding))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (host, owner, lease, scope);
        Err(BootSessionReadError::UnsupportedPlatform.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn unverified_platform_has_no_observation() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        assert!(matches!(
            observe_local_boot_session(&host),
            Err(BootSessionReadError::UnsupportedPlatform)
        ));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "requires native access to the read-only host kernel boot identity"]
    fn native_boot_session_is_readable_and_stable_across_reads() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        let before = observe_local_boot_session(&host).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(250));
        let after = observe_local_boot_session(&host).unwrap();
        assert_eq!(before, after);
        let direct_boot = read_native_boot_session().unwrap();
        #[cfg(target_os = "macos")]
        let direct = {
            assert_eq!(direct_boot.platform(), NativeBootPlatform::Macos);
            LocalBootObservation::from_macos_read(
                host.identity().machine.id,
                direct_boot.kernel_uuid(),
            )
        };
        #[cfg(target_os = "linux")]
        let direct = {
            assert_eq!(direct_boot.platform(), NativeBootPlatform::Linux);
            LocalBootObservation::from_linux_read(
                host.identity().machine.id,
                direct_boot.kernel_uuid(),
            )
        };
        assert_eq!(Some(after), direct);
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "boot_recovery_tests.rs"]
mod boot_recovery_tests;
