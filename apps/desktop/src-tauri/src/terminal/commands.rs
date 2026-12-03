use tauri::ipc::Invoke;
use tauri::{AppHandle, Manager, Runtime, State, Window};

use crate::commands::ordered;
use crate::error::AppError;
use svode_core::agent_adapters::AgentId;
use svode_runtime::terminal::{TerminalManager, TerminalResourcePath, TerminalSession};

#[tauri::command]
pub async fn managed_terminal_spawn(
    app: AppHandle,
    window: Window,
    manager: State<'_, TerminalManager>,
    cwd: String,
    mcp_project_path: Option<String>,
    cols: u16,
    rows: u16,
) -> Result<TerminalSession, AppError> {
    if app
        .state::<crate::runtime::remote::RemoteRoutes>()
        .window(window.label())
        .is_some_and(|route| route.is_external())
    {
        return Err(AppError::RuntimeCapabilityUnavailable);
    }
    let path = mcp_project_path
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&cwd)
        .trim();
    let claim = crate::project_runtime::claim_workdir(&app, std::path::Path::new(path)).await?;
    let manager = manager.inner().clone();
    crate::commands::blocking(move || {
        manager.spawn(
            super::delivery(&app),
            cwd,
            mcp_project_path,
            cols,
            rows,
            crate::project_runtime::turn_hold(claim),
        )
    })
    .await
}

/// The command that [`crate::commands::ordered`] dispatches itself.
pub(crate) const MANAGED_TERMINAL_WRITE: &str = "managed_terminal_write";

/// `managed_terminal_write`, dispatched by [`crate::commands::ordered`]: the window
/// sends terminal input without waiting for each call, so the input is queued
/// on the main thread in call order and the call is answered once the PTY
/// takes it (DF-365 R2). Its name, arguments, result and errors are those of
/// the former `#[tauri::command]`.
pub(crate) fn managed_terminal_write<R: Runtime>(invoke: Invoke<R>) {
    ordered::answer(invoke, MANAGED_TERMINAL_WRITE, |call| {
        let pty_id: String = call.arg("ptyId")?;
        let data: String = call.arg("data")?;
        let manager = call.webview().state::<TerminalManager>();
        require_managed(&manager, &pty_id)?;
        Ok(manager.write_queued(&pty_id, data)?)
    });
}

#[tauri::command]
pub fn managed_terminal_resize(
    manager: State<'_, TerminalManager>,
    pty_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), AppError> {
    require_managed(&manager, &pty_id)?;
    manager.resize(&pty_id, cols, rows)
}

/// Stops the terminal off the main thread: the stop waits for its process
/// and records its outcome (DF-365 R2).
#[tauri::command]
pub async fn managed_terminal_kill(
    manager: State<'_, TerminalManager>,
    pty_id: String,
) -> Result<(), AppError> {
    require_managed(&manager, &pty_id)?;
    let manager = manager.inner().clone();
    tokio::task::spawn_blocking(move || manager.kill(&pty_id))
        .await
        .map_err(|error| AppError::General(format!("Terminal task failed: {error}")))?
}

#[tauri::command]
pub fn managed_terminal_prepare_paths(
    manager: State<'_, TerminalManager>,
    pty_id: String,
    paths: Vec<String>,
) -> Result<String, AppError> {
    require_managed(&manager, &pty_id)?;
    manager.prepare_paths(&pty_id, paths)
}

#[tauri::command]
pub fn managed_terminal_prepare_resource_paths(
    manager: State<'_, TerminalManager>,
    pty_id: String,
    resources: Vec<TerminalResourcePath>,
) -> Result<String, AppError> {
    require_managed(&manager, &pty_id)?;
    manager.prepare_resource_paths(&pty_id, resources)
}

#[tauri::command]
pub fn terminal_register_agent_session(
    manager: State<'_, TerminalManager>,
    pty_id: String,
    agent_session_id: String,
    title: Option<String>,
    source: AgentId,
    source_session_id: String,
    shell_cwd: Option<String>,
    created_at: Option<String>,
) -> Result<(), AppError> {
    manager.register_existing_agent_session(
        pty_id,
        agent_session_id,
        title,
        source,
        source_session_id,
        shell_cwd,
        created_at,
    )
}

// Temporary compatibility for managed Agent Sessions/sign-in only.
fn require_managed(manager: &TerminalManager, id: &str) -> Result<(), AppError> {
    if manager.is_panel(id) {
        Err(AppError::RuntimeCapabilityUnavailable)
    } else {
        Ok(())
    }
}
