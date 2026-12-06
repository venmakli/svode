pub mod bridge;
pub mod control;
pub mod launch;
pub mod presentation;
pub mod process;

use serde::Serialize;
use svode_core::apps::manifest::{AppManifestDiagnostic, AppRuntimeType};

use crate::Address;
use crate::error::{AppError, VariablesProblem};
use crate::registry::operations;
use control::ProcessControlAction;

operations! {
    capability Apps;
    trait AppOperations {
        // Opening a process App may launch it on the embedded host.
        Inspect => app_manifest_inspect(project_path: String, space_id: Option<String>,
          owner_path: String)
          -> AppManifestInspection, AppError; Project, Create; |p| Address::Project(&p.project_path);
        // Embedded presentation returns its local viewport; a process-only
        // host capability never returns an endpoint or browser URL.
        Control => app_process_control(project_path: String, space_id: Option<String>,
          owner_path: String, action: ProcessControlAction)
          -> AppManifestInspection, AppError; Project, Create; |p| Address::Project(&p.project_path);
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AppManifestInspection {
    Missing {
        #[serde(rename = "ownerDirectory")]
        owner_directory: String,
    },
    Invalid {
        #[serde(rename = "ownerDirectory")]
        owner_directory: String,
        diagnostics: Vec<AppManifestDiagnostic>,
    },
    Metadata {
        #[serde(rename = "ownerDirectory")]
        owner_directory: String,
        #[serde(rename = "runtimeType")]
        runtime_type: AppRuntimeType,
    },
    Ready {
        #[serde(rename = "ownerDirectory")]
        owner_directory: String,
        #[serde(rename = "runtimeType")]
        runtime_type: AppRuntimeType,
        #[serde(rename = "viewportUrl")]
        viewport_url: String,
        #[serde(rename = "capabilityToken", skip_serializing_if = "Option::is_none")]
        capability_token: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        process: Option<AppProcessDetails>,
    },
    Launching {
        #[serde(rename = "ownerDirectory")]
        owner_directory: String,
        #[serde(rename = "runtimeType")]
        runtime_type: AppRuntimeType,
        phase: AppProcessPhase,
        #[serde(rename = "browserUrl")]
        browser_url: String,
        process: AppProcessDetails,
    },
    Unavailable {
        #[serde(rename = "ownerDirectory")]
        owner_directory: String,
        #[serde(rename = "runtimeType")]
        runtime_type: AppRuntimeType,
        reason: &'static str,
        #[serde(rename = "browserUrl", skip_serializing_if = "Option::is_none")]
        browser_url: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        process: Option<AppProcessDetails>,
        #[serde(rename = "missingVariables", skip_serializing_if = "Vec::is_empty")]
        missing_variables: Vec<MissingAppVariable>,
        #[serde(rename = "variablesProblem", skip_serializing_if = "Option::is_none")]
        variables_problem: Option<VariablesProblem>,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppProcessDetails {
    pub managed: bool,
    pub has_setup: bool,
    pub logs: AppProcessLogs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppProcessPhase {
    Setup,
    Starting,
    WaitingForUrl,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppProcessLogs {
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingAppVariable {
    pub reference_name: String,
    pub entry_name: String,
}
