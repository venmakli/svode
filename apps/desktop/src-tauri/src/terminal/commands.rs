use crate::runtime::remote::RemoteRoutes;
use tauri::ipc::Invoke;
use tauri::{AppHandle, Manager, Runtime};

use crate::commands::ordered;
use crate::error::AppError;
use svode_runtime::terminal::{TerminalManager, TerminalResourcePath};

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
        reject_prepared(&call.webview().state::<RemoteRoutes>())?;
        let manager = call.webview().state::<TerminalManager>();
        require_private_sign_in(&manager, &pty_id)?;
        Ok(manager.write_queued(&pty_id, data)?)
    });
}

#[tauri::command]
pub fn managed_terminal_resize(
    app: AppHandle,
    pty_id: String,
    cols: u16,
    rows: u16,
) -> Result<(), AppError> {
    reject_prepared(&app.state::<RemoteRoutes>())?;
    let manager = app.state::<TerminalManager>();
    require_private_sign_in(&manager, &pty_id)?;
    manager.resize(&pty_id, cols, rows)
}

/// Stops the terminal off the main thread: the stop waits for its process
/// and records its outcome (DF-365 R2).
#[tauri::command]
pub async fn managed_terminal_kill(app: AppHandle, pty_id: String) -> Result<(), AppError> {
    reject_prepared(&app.state::<RemoteRoutes>())?;
    let manager = app.state::<TerminalManager>();
    require_private_sign_in(&manager, &pty_id)?;
    let manager = manager.inner().clone();
    tokio::task::spawn_blocking(move || manager.kill(&pty_id))
        .await
        .map_err(|error| AppError::General(format!("Terminal task failed: {error}")))?
}

#[tauri::command]
pub fn managed_terminal_prepare_paths(
    app: AppHandle,
    pty_id: String,
    paths: Vec<String>,
) -> Result<String, AppError> {
    reject_prepared(&app.state::<RemoteRoutes>())?;
    let manager = app.state::<TerminalManager>();
    require_private_sign_in(&manager, &pty_id)?;
    manager.prepare_paths(&pty_id, paths)
}

#[tauri::command]
pub fn managed_terminal_prepare_resource_paths(
    app: AppHandle,
    pty_id: String,
    resources: Vec<TerminalResourcePath>,
) -> Result<String, AppError> {
    reject_prepared(&app.state::<RemoteRoutes>())?;
    let manager = app.state::<TerminalManager>();
    require_private_sign_in(&manager, &pty_id)?;
    manager.prepare_resource_paths(&pty_id, resources)
}

fn reject_prepared(routes: &RemoteRoutes) -> Result<(), AppError> {
    if routes.is_client_only() {
        Err(AppError::RuntimeCapabilityUnavailable)
    } else {
        Ok(())
    }
}

// Only private sign-in compatibility until the client-only cutover. Addressed terminals must use common attachment grants.
fn require_private_sign_in(manager: &TerminalManager, id: &str) -> Result<(), AppError> {
    if manager.is_addressed(id) {
        Err(AppError::RuntimeCapabilityUnavailable)
    } else {
        Ok(())
    }
}
