use std::path::Path;
use std::sync::Arc;
use svode_runtime::routines::host::{RoutineDefinitionHost, RoutineOwnerInput};
use svode_runtime::{
    ChannelCallContext, RuntimeError, routine_execution::RoutineExecutionOperations,
};
use tauri::Manager;

use super::{RoutineAcpLaunches, RoutineStoreState, dispatch};
use crate::AppError;
use crate::git::GitState;
use crate::git::access::{RepositoryAccessState, access_store_path};
use crate::index::IndexState;
use crate::runtime::LocalRuntime;
use svode_core::routines::authority;
use svode_core::routines::model::{
    ResolvedRoutineOwner, RoutineAutomaticConsent, RoutineHistoryCursor, RoutineHistoryPage,
    RoutineHistorySource, RoutineLaunchLink, RoutineManualDispatchResult, RoutineOwnerInputKind,
};
use svode_core::routines::service;
use svode_runtime::terminal::TerminalManager;

impl RoutineExecutionOperations for LocalRuntime<'_> {
    async fn routines_resolve_launches(
        &self,
        project_path: String,
        launch_ids: Vec<String>,
        session_ids: Vec<String>,
    ) -> Result<Vec<RoutineLaunchLink>, AppError> {
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        Ok(service::resolve_launches(
            routine_stores.core(),
            &index_state.core,
            Path::new(&project_path),
            &launch_ids,
            &session_ids,
        )
        .await?)
    }

    async fn routines_read_history(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        routine_id: String,
        cursor: Option<RoutineHistoryCursor>,
        limit: u32,
        _context: Option<&ChannelCallContext>,
    ) -> Result<RoutineHistoryPage, RuntimeError> {
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        if owner.project_path == owner.space_path && owner.descriptor.space_id != "root" {
            return Err(RuntimeError::AddressDenied);
        }
        let index = self.routine_index();
        if index
            .dir_for_key(&owner.index_key)
            .await
            .map_err(AppError::from)?
            != owner.space_path
        {
            return Err(RuntimeError::AddressDenied);
        }
        let project = svode_core::project::registry::find_by_path(
            self.host.config_dir(),
            &owner.project_path,
        )
        .map_err(AppError::from)?;
        let source = RoutineHistorySource {
            machine_id: self.host.identity().machine.id,
            project_id: project.id,
            owner: owner.descriptor.clone(),
            routine_id,
        };
        let live = self.routine_live_evidence();
        self.routine_stores()
            .read_cached_history(&owner, source, cursor.as_ref(), limit, &live)
            .await
            .map_err(|error| RuntimeError::from(AppError::from(error)))
    }

    async fn routines_stop_run(
        &self,
        _project_path: String,
        _routine_run_id: String,
        _context: Option<&ChannelCallContext>,
    ) -> Result<(), RuntimeError> {
        // Existing embedded UI cancels through its session command. The
        // server-only Run operation is used by Client Only routes.
        Err(RuntimeError::CapabilityUnavailable)
    }

    async fn routines_get_automatic_consent(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
    ) -> Result<RoutineAutomaticConsent, AppError> {
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        Ok(RoutineAutomaticConsent {
            enabled: service::read_automatic_authority(
                routine_stores.core(),
                &index_state.core,
                &owner,
            )
            .await?,
            storage_reset_pending: authority::recovery_required(&owner.space_path)?,
        })
    }

    async fn routines_set_automatic_consent(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        enabled: bool,
    ) -> Result<RoutineAutomaticConsent, AppError> {
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        routine_stores
            .get_or_create_for_index(&index_state, &owner.index_key)
            .await?;
        Ok(RoutineAutomaticConsent {
            enabled: authority::set_key(&owner.space_path, &owner.identity(), enabled)?,
            storage_reset_pending: authority::recovery_required(&owner.space_path)?,
        })
    }

    async fn routines_acknowledge_storage_recovery(
        &self,
        space_path: String,
    ) -> Result<(), AppError> {
        Ok(authority::acknowledge_recovery(Path::new(&space_path))?)
    }

    async fn routines_dispatch_manual(
        &self,
        project_path: String,
        space_path: String,
        space_id: String,
        owner_path: String,
        owner_kind: RoutineOwnerInputKind,
        routine_id: String,
        expected_fingerprint: Option<String>,
        _context: Option<&ChannelCallContext>,
    ) -> Result<RoutineManualDispatchResult, RuntimeError> {
        let app = self.app;
        let git_state = self.app.state::<GitState>();
        let access_state = self.app.state::<RepositoryAccessState>();
        let routine_stores = self.app.state::<Arc<RoutineStoreState>>();
        let index_state = self.app.state::<IndexState>();
        let terminal_manager = self.app.state::<TerminalManager>();
        let owner = RoutineOwnerInput {
            project_path,
            space_path,
            space_id,
            owner_path,
            owner_kind,
        }
        .resolve()?;
        dispatch::dispatch_explicit(
            app,
            owner,
            routine_id,
            expected_fingerprint,
            &git_state,
            &access_state,
            &routine_stores,
            &index_state,
            &terminal_manager,
        )
        .await
        .map(RoutineManualDispatchResult::from_dispatch)
        .map_err(RuntimeError::from)
    }

    async fn routines_manual_outcome_by_key(
        &self,
        _context: ChannelCallContext,
    ) -> Result<svode_runtime::channel::OperationOutcome, RuntimeError> {
        Err(RuntimeError::CapabilityUnavailable)
    }
}

impl RoutineDefinitionHost for LocalRuntime<'_> {
    fn routine_git(&self) -> &svode_core::git::state::GitRuntime {
        self.app.state::<GitState>().inner().runtime().as_ref()
    }
    fn routine_access(&self) -> &svode_core::git::access::RepositoryAccessState {
        self.app.state::<RepositoryAccessState>().inner().core()
    }
    fn routine_access_store(&self) -> Result<std::path::PathBuf, AppError> {
        access_store_path(self.app)
    }
    fn routine_index(&self) -> &svode_core::index::state::IndexRuntimeState {
        &self.app.state::<IndexState>().inner().core
    }
    fn routine_stores(&self) -> &svode_core::routines::store_state::RoutineStoreState {
        self.app.state::<Arc<RoutineStoreState>>().inner().core()
    }
    fn routine_live_evidence(&self) -> svode_core::routines::model::RoutineLiveEvidence {
        self.app.state::<RoutineAcpLaunches>().live_evidence()
    }
    fn defines_only(&self) -> bool {
        false
    }
    fn emit_routine_invalidation(&self, owner: &ResolvedRoutineOwner) {
        super::emit_owner_invalidation(self.app, owner);
    }
}
