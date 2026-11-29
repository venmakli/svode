use std::path::Path;

use svode_connect::{Client, ConnectError, DoctorReport, Machine};
use svode_runtime::mcp::{ConnectionsStatus, McpOperations};
use svode_runtime::signals::Signal;
use tauri::{AppHandle, Manager, State, Window};
use tokio::sync::Mutex;

use super::active::{self, ActiveProjectContext, ActiveProjectState};
use crate::AppError;
use crate::runtime::{LocalRuntime, RuntimeSignals};
use svode_agents::environment::ProcessPath;
use svode_mcp::bridge;

#[derive(Default)]
pub struct McpConfigState {
    operation_lock: Mutex<()>,
    /// Version of the active runtime that this start of the app replaced
    /// with its own.
    runtime_updated_from: std::sync::Mutex<Option<String>>,
}

impl McpConfigState {
    pub fn new() -> Self {
        Self::default()
    }
}

#[tauri::command]
pub fn mcp_get_active_context(
    state: State<'_, ActiveProjectState>,
) -> Option<ActiveProjectContext> {
    state.get()
}

#[tauri::command]
pub fn mcp_clear_active_context(state: State<'_, ActiveProjectState>, window: Window) {
    state.clear_window(window.label());
}

#[tauri::command]
pub fn mcp_set_active_context(
    state: State<'_, ActiveProjectState>,
    window: Window,
    project_path: String,
    active_space_id: Option<String>,
    active_space_path: Option<String>,
) -> Result<ActiveProjectContext, AppError> {
    if let Err(error) = crate::project_runtime::require_embedded_project(
        window.app_handle(),
        Path::new(&project_path),
    ) {
        state.clear_window(window.label());
        return Err(error);
    }
    let context = active::build_context(project_path, active_space_id, active_space_path)?;
    state.set_for_window(window.label(), context.clone());
    Ok(context)
}

impl McpOperations for LocalRuntime<'_> {
    /// Status after a reconcile; a connected client that lost part of its
    /// set is completed first.
    async fn mcp_get_status(&self) -> Result<ConnectionsStatus, AppError> {
        let app = self.app;
        let state = app.state::<McpConfigState>();
        let _guard = state.operation_lock.lock().await;
        let machine = machine(app).await?;
        let (changed, errors) = reconcile(&machine).await;
        emit_if_changed(app, changed);
        Ok(status(&state, &machine, &errors).await)
    }

    /// Connects the client completely: skill, `svode` and MCP.
    async fn mcp_install_client(&self, client: String) -> Result<ConnectionsStatus, AppError> {
        let state = self.app.state::<McpConfigState>();
        change_client(self.app, &state, &client, svode_connect::connect).await
    }

    async fn mcp_remove_client(&self, client: String) -> Result<ConnectionsStatus, AppError> {
        let state = self.app.state::<McpConfigState>();
        change_client(self.app, &state, &client, svode_connect::disconnect).await
    }

    /// Removes the shared skill if no connected agent needs it.
    async fn mcp_remove_shared_skill(&self) -> Result<ConnectionsStatus, AppError> {
        let app = self.app;
        let state = app.state::<McpConfigState>();
        let _guard = state.operation_lock.lock().await;
        let machine = machine(app).await?;
        let changed = svode_connect::remove_shared_skill(&machine).map_err(app_error)?;
        emit_if_changed(app, changed);
        Ok(status(&state, &machine, &[]).await)
    }

    async fn mcp_run_doctor(&self) -> Result<DoctorReport, AppError> {
        let machine = machine(self.app).await?;
        Ok(svode_connect::doctor(
            &machine,
            Some(&bridge::probe().await),
        ))
    }
}

async fn change_client(
    app: &AppHandle,
    state: &McpConfigState,
    client: &str,
    step: fn(&Machine, Client) -> Result<bool, ConnectError>,
) -> Result<ConnectionsStatus, AppError> {
    let client = Client::parse(client).map_err(app_error)?;
    let _guard = state.operation_lock.lock().await;
    let machine = machine(app).await?;
    // A step may run the agent's own command, which can take seconds.
    let changed = blocking(&machine, move |machine| step(machine, client)).await?;
    emit_if_changed(app, changed);
    Ok(status(state, &machine, &[]).await)
}

async fn status(
    state: &McpConfigState,
    machine: &Machine,
    failed: &[(Client, ConnectError)],
) -> ConnectionsStatus {
    ConnectionsStatus {
        status: svode_connect::status(machine, failed, Some(&bridge::probe().await)),
        runtime_updated_from: state
            .runtime_updated_from
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone(),
    }
}

/// The user of the app, checking the project and local entries of the
/// Project of the active window and finding agents on the login shell PATH.
async fn machine(app: &AppHandle) -> Result<Machine, AppError> {
    let project = app
        .state::<ActiveProjectState>()
        .get()
        .map(|context| Path::new(&context.project_path).to_path_buf());
    Ok(Machine::user()
        .map_err(app_error)?
        .with_project(project.as_deref())
        .with_search_path(ProcessPath::session().get().await))
}

/// Runs a step of the manager off the async runtime.
async fn blocking<T: Send + 'static>(
    machine: &Machine,
    step: impl FnOnce(&Machine) -> Result<T, ConnectError> + Send + 'static,
) -> Result<T, AppError> {
    let machine = machine.clone();
    tauri::async_runtime::spawn_blocking(move || step(&machine))
        .await
        .map_err(|error| AppError::General(error.to_string()))?
        .map_err(app_error)
}

/// Reconcile repairs with the agents' own commands, so it runs off the
/// async runtime too.
async fn reconcile(machine: &Machine) -> (bool, Vec<(Client, ConnectError)>) {
    blocking(machine, |machine| Ok(svode_connect::reconcile(machine)))
        .await
        .unwrap_or_else(|_| (false, Vec::new()))
}

fn app_error(error: ConnectError) -> AppError {
    AppError::General(error.message)
}

fn emit_if_changed(app: &AppHandle, changed: bool) {
    if changed {
        app.state::<RuntimeSignals>()
            .publish(&Signal::mcp_status_changed());
    }
}

/// Reconcile at every start, after the app took over the stable location:
/// connected clients follow the version of this app, and a managed MCP
/// entry of a previous desktop app becomes a full connection. `updated_from`
/// is the version of the runtime the app replaced with its own.
pub async fn reconcile_clients(app: &AppHandle, updated_from: Option<String>) {
    let state = app.state::<McpConfigState>();
    let _guard = state.operation_lock.lock().await;
    *state
        .runtime_updated_from
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = updated_from;
    let machine = match machine(app).await {
        Ok(machine) => machine,
        Err(error) => {
            tracing::warn!("agent client connections were not reconciled: {error}");
            return;
        }
    };
    let (changed, errors) = reconcile(&machine).await;
    for (client, error) in errors {
        tracing::warn!("{} connection was not completed: {error}", client.name());
    }
    emit_if_changed(app, changed);
}
