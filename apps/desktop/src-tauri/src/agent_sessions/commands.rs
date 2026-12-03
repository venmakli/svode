use std::ffi::OsStr;

use svode_agents::environment::ProcessPath;
use svode_runtime::agent_sessions::{AgentSessionCatalog, normalize_project_path};
use tauri::{AppHandle, Manager, State};

use super::{reentry, types::AgentSessionReentryResult};
use crate::error::AppError;
use crate::runtime::identity::EmbeddedHost;
use svode_runtime::terminal::TerminalManager;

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
                    .spawn_agent_shell_session(
                        crate::terminal::delivery(&app),
                        spawn,
                        claim,
                        crate::project_runtime::turn_hold(Some(project_claim.clone())),
                    )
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
