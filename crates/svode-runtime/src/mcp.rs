pub mod host;
use serde::Serialize;
use svode_connect::{DoctorReport, Status};

use crate::{Address, error::AppError, registry::operations};

operations! {
    capability Mcp;
    trait McpOperations {
        GetStatus => mcp_get_status(project_path: Option<String>) -> ConnectionsStatus, AppError; Project, Read; |p| p.project_path.as_deref().map(Address::Project).unwrap_or(Address::Host);
            @channel ["projectPath" => project_path];
        InstallClient => mcp_install_client(client: String, project_path: Option<String>)
            -> ConnectionsStatus, AppError; Project, Change; |p| p.project_path.as_deref().map(Address::Project).unwrap_or(Address::Host);
            @channel ["projectPath" => project_path];
        RemoveClient => mcp_remove_client(client: String, project_path: Option<String>)
            -> ConnectionsStatus, AppError; Project, Change; |p| p.project_path.as_deref().map(Address::Project).unwrap_or(Address::Host);
            @channel ["projectPath" => project_path];
        RemoveSharedSkill => mcp_remove_shared_skill(project_path: Option<String>)
            -> ConnectionsStatus, AppError; Project, Change; |p| p.project_path.as_deref().map(Address::Project).unwrap_or(Address::Host);
            @channel ["projectPath" => project_path];
        RunDoctor => mcp_run_doctor(project_path: Option<String>) -> DoctorReport, AppError; Project, Read; |p| p.project_path.as_deref().map(Address::Project).unwrap_or(Address::Host);
            @channel ["projectPath" => project_path];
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
