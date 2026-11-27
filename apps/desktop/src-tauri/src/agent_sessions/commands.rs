use std::ffi::OsStr;
use std::sync::Arc;

use svode_runtime::agent_sessions::AgentSessionsOperations;
use tauri::{AppHandle, Manager, State};

use super::AgentSessionsState;
use super::read_model;
use super::reentry;
use super::refresh::AgentSessionsReadKind;
use super::terminal_agents;
use super::terminal_sessions;
use super::types::AgentSessionReentryResult;
use crate::agent_runtime::AgentRuntimeState;
use crate::agent_runtime::connections::AgentConnections;
use crate::agent_setup::AgentSetupState;
use crate::error::AppError;
use crate::process::path_env::ProcessPath;
use crate::runtime::LocalRuntime;
use crate::terminal::TerminalManager;
use svode_runtime::agent_sessions::catalog::{
    AgentSessionsHotStatusResult, AgentSessionsListResult,
};

impl AgentSessionsOperations for LocalRuntime<'_> {
    async fn agent_sessions_list(
        &self,
        project_path: String,
    ) -> Result<AgentSessionsListResult, AppError> {
        let app = self.app;
        let state = self.app.state::<AgentSessionsState>();
        let terminal_manager = self.app.state::<TerminalManager>();
        let agent_runtime = self.app.state::<AgentRuntimeState>();
        let agent_setup = self.app.state::<AgentSetupState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        let root = super::scope::normalize_project_path(&project_path)?;
        crate::git::delivery::repair_scope_best_effort(app, &root, &root).await;
        state
            .acp_lists
            .add_folders(super::scope::project_folders(&root));
        // Off the response path: this read shows the last good lists.
        state.acp_lists.refresh(agent_runtime.runtime());
        state
            .native_catalogs
            .refresh(&agent_setup.native_catalog_agents().await);
        let state = state.inner().clone();
        let terminal_manager = terminal_manager.inner().clone();
        let runtime = agent_runtime.runtime().clone();
        let connections = connections.inner().clone();
        let project_key = root.to_string_lossy().into_owned();
        let reads = state.reads.clone();
        let result = reads
            .run(
                project_key,
                AgentSessionsReadKind::Discovery,
                "agent_sessions_list",
                move || {
                    let terminals =
                        follow_terminals(&state, &terminal_manager, &connections, &runtime);
                    let mut result = read_model::list_sessions(
                        &state,
                        project_path,
                        terminal_manager.list_agent_surfaces()?,
                        runtime.sessions(),
                    )?;
                    result.agent_terminals_without_session =
                        terminal_agents::without_session(&root, &terminals, &result.sessions);
                    Ok(result)
                },
            )
            .await;
        if let Ok(result) = &result {
            crate::git::turns::observe_sessions(app, &result.sessions);
        }
        result
    }

    /// The sessions of a project no window works with (Stage 10 `09`, invariant
    /// 6): the lists this process holds and the ones saved in the project. It
    /// starts no agent connection, reads no list again, repairs no Git and writes
    /// nothing into the project.
    async fn agent_sessions_list_saved(
        &self,
        project_path: String,
    ) -> Result<AgentSessionsListResult, AppError> {
        let state = self.app.state::<AgentSessionsState>();
        let terminal_manager = self.app.state::<TerminalManager>();
        let agent_runtime = self.app.state::<AgentRuntimeState>();
        let root = super::scope::normalize_project_path(&project_path)?;
        let state = state.inner().clone();
        let terminal_manager = terminal_manager.inner().clone();
        let runtime = agent_runtime.runtime().clone();
        let reads = state.reads.clone();
        reads
            .run(
                root.to_string_lossy().into_owned(),
                AgentSessionsReadKind::Saved,
                "agent_sessions_list_saved",
                move || {
                    read_model::list_saved_sessions(
                        &state,
                        project_path,
                        terminal_manager.list_agent_surfaces()?,
                        runtime.sessions(),
                    )
                },
            )
            .await
    }

    async fn agent_sessions_refresh(
        &self,
        project_path: String,
    ) -> Result<AgentSessionsListResult, AppError> {
        let app = self.app;
        let state = self.app.state::<AgentSessionsState>();
        let terminal_manager = self.app.state::<TerminalManager>();
        let agent_runtime = self.app.state::<AgentRuntimeState>();
        let agent_setup = self.app.state::<AgentSetupState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        let root = super::scope::normalize_project_path(&project_path)?;
        crate::git::delivery::repair_scope_best_effort(app, &root, &root).await;
        state
            .acp_lists
            .add_folders(super::scope::project_folders(&root));
        // Off the response path: this read shows the last good lists.
        state.acp_lists.refresh(agent_runtime.runtime());
        state
            .native_catalogs
            .refresh(&agent_setup.native_catalog_agents().await);
        let state = state.inner().clone();
        let terminal_manager = terminal_manager.inner().clone();
        let runtime = agent_runtime.runtime().clone();
        let connections = connections.inner().clone();
        let project_key = root.to_string_lossy().into_owned();
        let reads = state.reads.clone();
        let result = reads
            .run(
                project_key,
                AgentSessionsReadKind::FullRefresh,
                "agent_sessions_refresh",
                move || {
                    let terminals =
                        follow_terminals(&state, &terminal_manager, &connections, &runtime);
                    let mut result = read_model::list_sessions(
                        &state,
                        project_path,
                        terminal_manager.list_agent_surfaces()?,
                        runtime.sessions(),
                    )?;
                    result.agent_terminals_without_session =
                        terminal_agents::without_session(&root, &terminals, &result.sessions);
                    Ok(result)
                },
            )
            .await;
        if let Ok(result) = &result {
            crate::git::turns::observe_sessions(app, &result.sessions);
        }
        result
    }

    /// A Sessions collection opened in this webview: the catalogue connections
    /// of agents that list their sessions over ACP start and stay until the
    /// hold is released or the webview reloads.
    async fn agent_sessions_hold_catalog(&self) -> Result<u64, AppError> {
        let state = self.app.state::<AgentSessionsState>();
        let agent_runtime = self.app.state::<AgentRuntimeState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        let hold = connections.hold_catalog(self.webview_label);
        state.acp_lists.raise(&connections, agent_runtime.runtime());
        Ok(hold)
    }

    /// An explicit refresh or the window's return to the foreground: starts the
    /// catalogue connections an open collection needs and is not running;
    /// without an open collection it starts nothing. Polls never call it.
    async fn agent_sessions_raise_catalog(&self) -> Result<(), AppError> {
        let state = self.app.state::<AgentSessionsState>();
        let agent_runtime = self.app.state::<AgentRuntimeState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        state.acp_lists.raise(&connections, agent_runtime.runtime());
        Ok(())
    }

    async fn agent_sessions_release_catalog(&self, hold: u64) -> Result<(), AppError> {
        let connections = self.app.state::<Arc<AgentConnections>>();
        connections.release_catalog(hold);
        Ok(())
    }

    async fn agent_sessions_hot_status(
        &self,
        project_path: String,
        session_ids: Vec<String>,
    ) -> Result<AgentSessionsHotStatusResult, AppError> {
        let app = self.app;
        let state = self.app.state::<AgentSessionsState>();
        let terminal_manager = self.app.state::<TerminalManager>();
        let agent_runtime = self.app.state::<AgentRuntimeState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        let root = super::scope::normalize_project_path(&project_path)?;
        crate::git::delivery::repair_scope_best_effort(app, &root, &root).await;
        let state = state.inner().clone();
        let terminal_manager = terminal_manager.inner().clone();
        let runtime = agent_runtime.runtime().clone();
        let connections = connections.inner().clone();
        let result = run_blocking(move || {
            follow_terminals(&state, &terminal_manager, &connections, &runtime);
            let result = read_model::hot_status(
                &state,
                project_path,
                session_ids,
                terminal_manager.list_agent_surfaces()?,
                runtime.sessions(),
            )?;
            Ok(result)
        })
        .await;
        if let Ok(result) = &result {
            crate::git::turns::observe_sessions(app, &result.sessions);
        }
        result
    }
}

#[tauri::command]
pub async fn agent_sessions_reenter(
    app: AppHandle,
    state: State<'_, AgentSessionsState>,
    terminal_manager: State<'_, TerminalManager>,
    project_path: String,
    session_id: String,
) -> Result<AgentSessionReentryResult, AppError> {
    let root = super::scope::normalize_project_path(&project_path)?;
    crate::git::delivery::repair_scope_best_effort(&app, &root, &root).await;
    let state = state.inner().clone();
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
        let home_dir = state.home_dir.clone();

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
                    .spawn_agent_shell_session(app.clone(), spawn, claim)
                    .map(|session| session.pty_id)
            },
        )
    })
    .await
}

/// The read boundary of the terminals of Svode: each live PTY follows the
/// session its agent process runs (DF-163 R2), and the agents running in
/// them hold their catalogue connections (DF-225 R1). Returns the terminals
/// with such an agent.
fn follow_terminals(
    state: &super::AgentSessionsState,
    terminals: &TerminalManager,
    connections: &Arc<AgentConnections>,
    runtime: &svode_agents::AgentRuntime,
) -> Vec<terminal_agents::AgentTerminal> {
    let ptys = terminal_sessions::follow_terminal_sessions(state, terminals);
    let agent_terminals = terminal_agents::agent_terminals(&ptys);
    terminal_agents::hold_catalogs(&state.acp_lists, connections, runtime, &agent_terminals);
    agent_terminals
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
