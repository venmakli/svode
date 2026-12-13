//! The host user's Svode connection manager, shared by Desktop and server.
use super::{ConnectionsStatus, McpOperations};
use crate::error::AppError;
use std::path::{Path, PathBuf};
use svode_agents::environment::ProcessPath;
use svode_connect::{BridgeProbe, Client, ConnectError, DoctorReport, Machine};
use tokio::sync::Mutex;

pub trait McpHost: Sync {
    fn mcp_config(&self) -> &McpConfigState;
    fn mcp_project(&self, selected: Option<&str>) -> Result<Option<PathBuf>, AppError>;
    /// The prepared server probes the same authenticated Agent endpoint
    /// as the CLI. A host without an Agent listener reports no observation.
    fn mcp_bridge_probe(&self) -> impl std::future::Future<Output = Option<BridgeProbe>> + Send {
        async {
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            if self.mcp_config().has_agent_listener {
                return Some(super::agent::probe(svode_install::VERSION).await);
            }
            None
        }
    }
    fn emit_mcp_changed(&self);
}

#[derive(Default)]
pub struct McpConfigState {
    has_agent_listener: bool,
    operation_lock: Mutex<()>,
    /// Version of the active runtime that this start of the app replaced
    /// with its own.
    runtime_updated_from: std::sync::Mutex<Option<String>>,
}

impl McpConfigState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_server_agent_config(has_agent_listener: bool) -> Self {
        Self {
            has_agent_listener,
            ..Self::default()
        }
    }
}

impl<T: McpHost + Sync> McpOperations for T {
    /// Status after a reconcile; a connected client that lost part of its
    /// set is completed first.
    async fn mcp_get_status(
        &self,
        project_path: Option<String>,
    ) -> Result<ConnectionsStatus, AppError> {
        let state = self.mcp_config();
        let _guard = state.operation_lock.lock().await;
        let machine = machine(self.mcp_project(project_path.as_deref())?.as_deref()).await?;
        let (changed, errors) = reconcile(&machine).await?;
        if changed {
            self.emit_mcp_changed();
        }
        status(self, state, &machine, errors).await
    }

    /// Connects the client completely: skill, `svode` and MCP.
    async fn mcp_install_client(
        &self,
        client: String,
        project_path: Option<String>,
    ) -> Result<ConnectionsStatus, AppError> {
        let state = self.mcp_config();
        change_client(self, project_path, state, &client, svode_connect::connect).await
    }

    async fn mcp_remove_client(
        &self,
        client: String,
        project_path: Option<String>,
    ) -> Result<ConnectionsStatus, AppError> {
        let state = self.mcp_config();
        change_client(
            self,
            project_path,
            state,
            &client,
            svode_connect::disconnect,
        )
        .await
    }

    /// Removes the shared skill if no connected agent needs it.
    async fn mcp_remove_shared_skill(
        &self,
        project_path: Option<String>,
    ) -> Result<ConnectionsStatus, AppError> {
        let state = self.mcp_config();
        let _guard = state.operation_lock.lock().await;
        let machine = machine(self.mcp_project(project_path.as_deref())?.as_deref()).await?;
        let changed = svode_connect::remove_shared_skill(&machine).map_err(app_error)?;
        if changed {
            self.emit_mcp_changed();
        }
        status(self, state, &machine, Vec::new()).await
    }

    async fn mcp_run_doctor(&self, project_path: Option<String>) -> Result<DoctorReport, AppError> {
        let machine = machine(self.mcp_project(project_path.as_deref())?.as_deref()).await?;
        let bridge = self.mcp_bridge_probe().await;
        blocking(&machine, move |machine| {
            Ok(svode_connect::doctor(machine, bridge.as_ref()))
        })
        .await
    }
}

async fn change_client(
    host: &impl McpHost,
    project_path: Option<String>,
    state: &McpConfigState,
    client: &str,
    step: fn(&Machine, Client) -> Result<bool, ConnectError>,
) -> Result<ConnectionsStatus, AppError> {
    let client = Client::parse(client).map_err(app_error)?;
    let _guard = state.operation_lock.lock().await;
    let machine = machine(host.mcp_project(project_path.as_deref())?.as_deref()).await?;
    // A step may run the agent's own command, which can take seconds.
    let changed = blocking(&machine, move |machine| step(machine, client)).await?;
    if changed {
        host.emit_mcp_changed();
    }
    status(host, state, &machine, Vec::new()).await
}

async fn status(
    host: &impl McpHost,
    state: &McpConfigState,
    machine: &Machine,
    failed: Vec<(Client, ConnectError)>,
) -> Result<ConnectionsStatus, AppError> {
    let bridge = host.mcp_bridge_probe().await;
    // Both status and Doctor ask the active MCP binary for its protocol.
    let status = blocking(machine, move |machine| {
        Ok(svode_connect::status(machine, &failed, bridge.as_ref()))
    })
    .await?;
    Ok(ConnectionsStatus {
        status,
        runtime_updated_from: state
            .runtime_updated_from
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone(),
    })
}

/// The user of the app, checking the project and local entries of the
/// Project of the active window and finding agents on the login shell PATH.
pub async fn machine(project: Option<&Path>) -> Result<Machine, AppError> {
    Ok(Machine::user()
        .map_err(app_error)?
        .with_project(project)
        .with_search_path(ProcessPath::session().get().await))
}

/// Runs a step of the manager off the async runtime.
async fn blocking<T: Send + 'static>(
    machine: &Machine,
    step: impl FnOnce(&Machine) -> Result<T, ConnectError> + Send + 'static,
) -> Result<T, AppError> {
    let machine = machine.clone();
    tokio::task::spawn_blocking(move || step(&machine))
        .await
        .map_err(|error| AppError::General(error.to_string()))?
        .map_err(app_error)
}

/// Reconcile repairs with the agents' own commands, so it runs off the
/// async runtime too.
async fn reconcile(machine: &Machine) -> Result<(bool, Vec<(Client, ConnectError)>), AppError> {
    let result = blocking(machine, |machine| Ok(svode_connect::reconcile(machine))).await?;
    for (client, error) in &result.1 {
        tracing::warn!("{} connection was not completed: {error}", client.name());
    }
    Ok(result)
}

fn app_error(error: ConnectError) -> AppError {
    AppError::General(error.message)
}

/// Reconcile at every start, after the app took over the stable location:
/// connected clients follow the version of this app, and a managed MCP
/// entry of a previous desktop app becomes a full connection. `updated_from`
/// is the version of the runtime the app replaced with its own.
pub async fn reconcile_clients(
    state: &McpConfigState,
    project: Option<&Path>,
    updated_from: Option<String>,
    emit: impl Fn(),
) {
    let _guard = state.operation_lock.lock().await;
    *state
        .runtime_updated_from
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = updated_from;
    let machine = match machine(project).await {
        Ok(machine) => machine,
        Err(error) => {
            tracing::warn!("agent client connections were not reconciled: {error}");
            return;
        }
    };
    match reconcile(&machine).await {
        Ok((true, _)) => emit(),
        Ok((false, _)) => {}
        Err(error) => tracing::warn!("agent client connections were not reconciled: {error}"),
    }
}
