//! Thin commands over agent setup. Reading setup runs only the bounded
//! version, sign-in and Node.js checks: it starts no ACP process and
//! installs nothing. Install, update and removal are explicit actions.

use svode_agents::host::AgentSetupHost;
use svode_agents::registry::AdapterRuntimeRegistry;
use svode_core::agent_adapters::{AgentAdapterKind, resolve_space_executable};

use tauri::{AppHandle, Manager, State, Window};

use crate::error::AppError;
use svode_runtime::terminal::{TerminalManager, TerminalSession};

/// Opens a terminal in the home directory with the agent's own sign-in
/// command. The agent keeps its credentials; Svode never sees them (A5).
#[tauri::command]
pub async fn agent_setup_sign_in(
    app: AppHandle,
    window: Window,
    terminals: State<'_, TerminalManager>,
    agent: AgentAdapterKind,
) -> Result<TerminalSession, AppError> {
    if app
        .state::<crate::runtime::remote::RemoteRoutes>()
        .window(window.label())
        .is_some_and(|route| route.is_external())
    {
        return Err(AppError::RuntimeCapabilityUnavailable);
    }
    let target = app.state::<AgentSetupHost>().settings_target().await?;
    let executable = resolve_space_executable(
        agent,
        &target.cwd,
        &target.cwd,
        target.search_path.as_deref(),
    )
    .ok_or_else(|| AppError::AgentCliNotFound(agent.executable().to_string()))?;
    let args = AdapterRuntimeRegistry
        .sign_in_arguments(agent)
        .ok_or_else(|| {
            AppError::General(format!("{} has no sign-in command", agent.display_name()))
        })?;
    terminals.spawn_command_shell(
        crate::terminal::delivery(&app),
        target.cwd.to_string_lossy().into_owned(),
        &executable.to_string_lossy(),
        &args,
    )
}
