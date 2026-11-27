use serde::Serialize;
use svode_connect::{DoctorReport, Status};

use crate::{Address, error::AppError, registry::operations};

operations! {
    capability Mcp;
    trait McpOperations {
        GetStatus => mcp_get_status() -> ConnectionsStatus, AppError; Host, Read; |_p| Address::Host;
        InstallClient => mcp_install_client(client: String)
            -> ConnectionsStatus, AppError; Host, Change; |_p| Address::Host;
        RemoveClient => mcp_remove_client(client: String)
            -> ConnectionsStatus, AppError; Host, Change; |_p| Address::Host;
        RemoveSharedSkill => mcp_remove_shared_skill()
            -> ConnectionsStatus, AppError; Host, Change; |_p| Address::Host;
        RunDoctor => mcp_run_doctor() -> DoctorReport, AppError; Host, Read; |_p| Address::Host;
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
