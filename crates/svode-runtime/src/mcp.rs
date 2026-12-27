#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod agent;
pub mod context;
pub mod host;
use serde::Serialize;
use svode_connect::{DoctorReport, Status};

use crate::{error::AppError, registry::operations};

operations! {
    routes svode_protocol::routing::operations;
    trait McpOperations {
        // Status also repairs persisted integration artifacts. An accepted
        // reconcile must finish under the host work lease on disconnect.
        GetStatus => mcp_get_status(project_path: Option<String>) -> ConnectionsStatus, AppError;
        InstallClient => mcp_install_client(client: String, project_path: Option<String>)
            -> ConnectionsStatus, AppError;
        RemoveClient => mcp_remove_client(client: String, project_path: Option<String>)
            -> ConnectionsStatus, AppError;
        RemoveSharedSkill => mcp_remove_shared_skill(project_path: Option<String>)
            -> ConnectionsStatus, AppError;
        RunDoctor => mcp_run_doctor(project_path: Option<String>) -> DoctorReport, AppError;
    }
}

/// Status of the connections as Settings show them.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionsStatus {
    #[serde(flatten)]
    pub status: Status,
    /// Set when this start of the app switched the connected clients to its
    /// version: open agent sessions get it after a restart.
    pub runtime_updated_from: Option<String>,
}
