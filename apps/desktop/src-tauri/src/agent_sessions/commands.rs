use std::ffi::OsStr;
use std::sync::Arc;

use svode_agents::environment::ProcessPath;
use svode_agents::host::AgentSetupHost;
use svode_agents::host::sessions::AgentSessionHost;
use svode_runtime::agent_sessions::catalog::{
    AgentSessionsHotStatusResult, AgentSessionsListResult,
};
use svode_runtime::agent_sessions::terminal_evidence::{
    AgentTerminalSurface, CurrentPtySession, LivePtyProcesses,
};
use svode_runtime::agent_sessions::{
    AgentSessionCatalog, AgentSessionsOperations, CatalogTerminals, normalize_project_path,
};
use tauri::{AppHandle, Manager, State};

use super::{reentry, types::AgentSessionReentryResult};
use crate::error::AppError;
use crate::runtime::{LocalRuntime, identity::EmbeddedHost};
use crate::terminal::TerminalManager;

impl CatalogTerminals for TerminalManager {
    fn list_agent_surfaces(&self) -> Result<Vec<AgentTerminalSurface>, AppError> {
        TerminalManager::list_agent_surfaces(self)
    }

    fn live_pty_processes(&self) -> Result<Vec<LivePtyProcesses>, AppError> {
        TerminalManager::live_pty_processes(self)
    }

    fn follow_current_sessions(&self, current: &[CurrentPtySession]) -> Result<(), AppError> {
        TerminalManager::follow_current_sessions(self, current)
    }
}

impl LocalRuntime<'_> {
    pub(crate) fn session_catalog(&self) -> AgentSessionCatalog {
        self.app.state::<AgentSessionCatalog>().for_host(self.host)
    }

    pub(crate) fn catalog_terminals(&self) -> Option<Arc<dyn CatalogTerminals>> {
        Some(Arc::new(
            self.app.state::<TerminalManager>().inner().clone(),
        ))
    }
}

impl AgentSessionsOperations for LocalRuntime<'_> {
    async fn agent_sessions_list(
        &self,
        project_path: String,
    ) -> Result<AgentSessionsListResult, AppError> {
        let app = self.app;
        let catalog = self.session_catalog();
        let agents = app.state::<Arc<AgentSessionHost>>();
        let setup = app.state::<AgentSetupHost>();
        let root = normalize_project_path(&project_path)?;
        crate::git::delivery::repair_scope_best_effort(app, &root, &root).await;
        let result = catalog
            .list(root, &agents, &setup, self.catalog_terminals())
            .await?;
        crate::git::turns::observe_sessions(app, &result.sessions);
        Ok(result)
    }

    /// A passive read of existing lists and the saved snapshot.
    async fn agent_sessions_list_saved(
        &self,
        project_path: String,
    ) -> Result<AgentSessionsListResult, AppError> {
        let catalog = self.session_catalog();
        let agents = self.app.state::<Arc<AgentSessionHost>>();
        let root = normalize_project_path(&project_path)?;
        catalog
            .list_saved(root, &agents, self.catalog_terminals())
            .await
    }

    async fn agent_sessions_refresh(
        &self,
        project_path: String,
    ) -> Result<AgentSessionsListResult, AppError> {
        let app = self.app;
        let catalog = self.session_catalog();
        let agents = app.state::<Arc<AgentSessionHost>>();
        let setup = app.state::<AgentSetupHost>();
        let root = normalize_project_path(&project_path)?;
        crate::git::delivery::repair_scope_best_effort(app, &root, &root).await;
        let result = catalog
            .refresh(root, &agents, &setup, self.catalog_terminals())
            .await?;
        crate::git::turns::observe_sessions(app, &result.sessions);
        Ok(result)
    }

    async fn agent_sessions_hold_catalog(&self) -> Result<u64, AppError> {
        let catalog = self.app.state::<AgentSessionCatalog>();
        let agents = self.app.state::<Arc<AgentSessionHost>>();
        catalog.hold(&agents, self.agent_client(&agents))
    }

    async fn agent_sessions_raise_catalog(&self) -> Result<(), AppError> {
        let catalog = self.app.state::<AgentSessionCatalog>();
        let agents = self.app.state::<Arc<AgentSessionHost>>();
        catalog.raise(&agents);
        Ok(())
    }

    async fn agent_sessions_release_catalog(&self, hold: u64) -> Result<(), AppError> {
        let agents = self.app.state::<Arc<AgentSessionHost>>();
        agents.release_catalog(self.agent_client(&agents), hold);
        Ok(())
    }

    async fn agent_sessions_hot_status(
        &self,
        project_path: String,
        session_ids: Vec<String>,
    ) -> Result<AgentSessionsHotStatusResult, AppError> {
        let app = self.app;
        let catalog = self.session_catalog();
        let agents = app.state::<Arc<AgentSessionHost>>();
        let root = normalize_project_path(&project_path)?;
        crate::git::delivery::repair_scope_best_effort(app, &root, &root).await;
        let result = catalog
            .hot_status(root, session_ids, &agents, self.catalog_terminals())
            .await?;
        crate::git::turns::observe_sessions(app, &result.sessions);
        Ok(result)
    }
}

#[tauri::command]
pub async fn agent_sessions_reenter(
    app: AppHandle,
    state: State<'_, AgentSessionCatalog>,
    terminal_manager: State<'_, TerminalManager>,
    project_path: String,
    session_id: String,
) -> Result<AgentSessionReentryResult, AppError> {
    let root = normalize_project_path(&project_path)?;
    let project_claim = crate::project_runtime::claim_project(&app, &root).await?;
    crate::git::delivery::repair_scope_best_effort(&app, &root, &root).await;
    let embedded = app.state::<EmbeddedHost>();
    let state = state.for_host(embedded.get().await?);
    let terminal_manager = terminal_manager.inner().clone();
    let search_path = ProcessPath::session().get().await.map(OsStr::to_os_string);
    run_blocking(move || {
        let terminal_surfaces = match terminal_manager.list_agent_surfaces() {
            Ok(surfaces) => surfaces,
            Err(error) => {
                return Ok(reentry::terminal_unavailable_result(
                    session_id,
                    format!("Failed to read managed terminal surfaces: {error}"),
                ));
            }
        };
        let home_dir = state.home_dir().to_path_buf();

        let writers = terminal_manager.writers().clone();
        reentry::reenter_session(
            &state,
            project_path,
            session_id,
            terminal_surfaces,
            &writers,
            move |session, scope_dir| {
                reentry::resolve_agent_cli_binary(
                    &session.source,
                    scope_dir,
                    &home_dir,
                    search_path.as_deref(),
                )
            },
            move |spawn, claim| {
                terminal_manager
                    .spawn_agent_shell_session(app.clone(), spawn, claim, project_claim.clone())
                    .map(|session| session.pty_id)
            },
        )
    })
    .await
}

async fn run_blocking<T>(
    task: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|error| AppError::General(format!("Agent sessions task failed: {error}")))?
}
