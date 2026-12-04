//! Shared launch policy and process environment application.

use super::{
    MissingAppVariable,
    process::{AppProcessAction, AppProcessAdmission, AppProcessSnapshot, AppProcessState},
};
use crate::error::{AppError, VariablesProblem};
use crate::variables::catalog::{
    AppEnvironment, AppVariableOwnerContext, ResolvedAppEnvironment, resolve_environment,
};
use crate::variables::{VariableScope, VariableState};
use std::path::{Path, PathBuf};
use svode_core::apps::manifest::AppProcessRuntime;

/// Resolve on the execution machine through its existing Variable owner
/// and Secret store. Only the launch path receives the resolved values.
pub async fn resolve_runtime_environment(
    variables: &VariableState,
    config_dir: PathBuf,
    project_path: &Path,
    space_id: Option<&str>,
    owner_path: &Path,
    runtime: &AppProcessRuntime,
) -> Result<ResolvedAppEnvironment, AppError> {
    let owner_directory = svode_core::system_path::user_facing_path(owner_path);
    let context = AppVariableOwnerContext {
        scope: VariableScope {
            project_path: project_path.to_string_lossy().into(),
            space_id: space_id.map(str::to_string),
        },
        owner_key: owner_directory.clone(),
        owner_directory,
        references: runtime.settings_references(),
    };
    let declaration = runtime.environment_declaration.clone();
    variables
        .run_locked(move || {
            Ok(resolve_environment(
                &config_dir,
                &context,
                &declaration,
                &svode_core::variables::DeviceSecretStore::new(&config_dir),
            ))
        })
        .await
}

/// Why Variables keep a process App from launching.
#[derive(Debug)]
pub enum VariablesBlock {
    Missing(Vec<MissingAppVariable>),
    Unreadable(VariablesProblem),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchRequest {
    /// Opening the App: the current process if its declaration is
    /// unchanged, else a launch.
    InspectOrLaunch,
    Control(AppProcessAction),
}

#[derive(Debug)]
pub enum LaunchOutcome {
    Process(AppProcessSnapshot),
    Blocked(VariablesBlock),
}

/// Gives the process its environment, or reports what Variables block.
pub fn apply_environment(
    mut runtime: AppProcessRuntime,
    environment: AppEnvironment,
) -> Result<AppProcessRuntime, VariablesBlock> {
    match environment {
        AppEnvironment::Ready(environment) => {
            runtime.environment = environment;
            Ok(runtime)
        }
        AppEnvironment::Missing(missing) => Err(VariablesBlock::Missing(missing)),
        AppEnvironment::Unreadable(problem) => Err(VariablesBlock::Unreadable(problem)),
    }
}

/// There is no production launch without a runtime admission.
pub enum LaunchAuthority {
    Admitted(AppProcessAdmission),
    #[cfg(test)]
    Fixture {
        project: PathBuf,
        owner: PathBuf,
    },
}

impl LaunchAuthority {
    pub fn stop(
        self,
        state: &AppProcessState,
        runtime: &AppProcessRuntime,
    ) -> Result<Option<AppProcessSnapshot>, AppError> {
        match self {
            Self::Admitted(admission) => state.stop_admitted(&admission, runtime),
            #[cfg(test)]
            Self::Fixture { project, owner } => Ok(state.stop(&project, &owner)),
        }
    }
}

/// Launches `runtime` with its resolved `environment`. A blocked App keeps
/// no process or stale snapshot, so the next check resolves Variables anew.
pub fn launch(
    process_state: &AppProcessState,
    authority: LaunchAuthority,
    runtime: AppProcessRuntime,
    environment: AppEnvironment,
    request: LaunchRequest,
) -> Result<LaunchOutcome, AppError> {
    let runtime = match apply_environment(runtime.clone(), environment) {
        Ok(runtime) => runtime,
        Err(blocked) => {
            match authority {
                LaunchAuthority::Admitted(admission) => {
                    process_state.remove_admitted(&admission, &runtime)?
                }
                #[cfg(test)]
                LaunchAuthority::Fixture { project, owner } => {
                    process_state.remove_owner(&project, &owner)
                }
            }
            return Ok(LaunchOutcome::Blocked(blocked));
        }
    };
    Ok(LaunchOutcome::Process(match authority {
        LaunchAuthority::Admitted(admission) => {
            process_state.launch_admitted(admission, runtime, request)?
        }
        #[cfg(test)]
        LaunchAuthority::Fixture { project, owner } => match request {
            LaunchRequest::InspectOrLaunch => {
                process_state.inspect_or_launch(&project, &owner, runtime)
            }
            LaunchRequest::Control(action) => {
                process_state.control(&project, &owner, runtime, action)
            }
        },
    }))
}
