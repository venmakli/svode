//! Presentation facts for the machine that actually owns the App. This
//! never serves a remote endpoint or owns a process.
use std::path::Path;

use svode_core::apps::manifest::{
    AppRuntimeType, ResolvedAppOwner, ValidatedRuntime, read_and_validate_manifest,
    resolve_app_owner,
};
use svode_core::system_path;

use super::{
    AppManifestInspection, AppProcessDetails, AppProcessLogs,
    control::{ProcessControlAction, ProcessControlOutcome},
    launch::{LaunchOutcome, VariablesBlock},
    process::AppProcessSnapshot,
};
use crate::app_process::{
    AppProcessTarget, ProcessControlHost, apply_host_control, open_host_process,
};
use crate::error::AppError;
use crate::signals::VariablesChange;
use crate::variables::catalog::clear_owner_usage;

/// Reconcile a declaration that no longer owns a process. The one host
/// process and Variables owners perform the same cleanup as the old surface.
pub async fn retire_nonprocess_app(host: &impl ProcessControlHost, owner: &ResolvedAppOwner) {
    host.app_project_runtime()
        .apps()
        .invalidate_owner(&owner.project_path, &owner.owner_path);
    let key = system_path::user_facing_path(&owner.owner_path);
    let Ok(config) = host.variables_config_dir() else {
        return;
    };
    let changed = host
        .variables_state()
        .run_locked(move || clear_owner_usage(&config, &key))
        .await;
    if matches!(changed, Ok(true)) {
        host.publish_variable_signal(VariablesChange::Unspecified(()));
    }
}

pub enum LocalViewIntent {
    Open,
    Reconcile,
    Status,
    Control(ProcessControlAction),
}

impl LocalViewIntent {
    fn reconciles(&self) -> bool {
        matches!(self, Self::Open | Self::Reconcile)
    }
}

/// Resolve exact owner/manifest on the host before projecting its local
/// presentation. Status never starts, retries or resolves Variables for a
/// process. Static file delivery has its separate ContentSource admission.
pub async fn inspect_local_view(
    host: &impl ProcessControlHost,
    project_path: &Path,
    space_id: Option<&str>,
    owner_path: &str,
    intent: LocalViewIntent,
) -> Result<AppManifestInspection, AppError> {
    let owner = resolve_app_owner(project_path, space_id, owner_path)?;
    let owner_directory = system_path::user_facing_path(&owner.owner_path);
    let manifest = read_and_validate_manifest(&owner.owner_path)?;
    let runtime = match manifest {
        None => {
            if intent.reconciles() {
                retire_nonprocess_app(host, &owner).await;
            }
            return Ok(AppManifestInspection::Missing { owner_directory });
        }
        Some(Err(diagnostics)) => {
            if intent.reconciles() {
                retire_nonprocess_app(host, &owner).await;
            }
            return Ok(AppManifestInspection::Invalid {
                owner_directory,
                diagnostics,
            });
        }
        Some(Ok(runtime)) => runtime,
    };
    if !matches!(runtime, ValidatedRuntime::Process(_)) {
        if intent.reconciles() {
            retire_nonprocess_app(host, &owner).await;
        }
        return Ok(match runtime {
            ValidatedRuntime::Static { .. } => AppManifestInspection::Metadata {
                owner_directory,
                runtime_type: AppRuntimeType::Static,
            },
            ValidatedRuntime::Url { url } => AppManifestInspection::Ready {
                owner_directory,
                runtime_type: AppRuntimeType::Url,
                viewport_url: url,
                capability_token: None,
                process: None,
            },
            _ => unreachable!(),
        });
    }
    let ValidatedRuntime::Process(runtime) = runtime else {
        unreachable!()
    };
    let url = runtime.url.clone();
    let has_setup = runtime.setup.is_some();
    let target = AppProcessTarget {
        project_path: owner.project_path,
        space_id: space_id.map(str::to_owned),
        owner_path: owner.owner_path,
        runtime,
    };
    let outcome = match intent {
        LocalViewIntent::Open => match open_host_process(host, &target).await? {
            LaunchOutcome::Process(snapshot) => ProcessControlOutcome::Process(Some(snapshot)),
            LaunchOutcome::Blocked(blocked) => ProcessControlOutcome::Blocked(blocked),
        },
        LocalViewIntent::Control(action) => apply_host_control(host, &target, action).await?,
        LocalViewIntent::Reconcile | LocalViewIntent::Status => {
            // Same passive admission as AppProcess status, no work-hold or launch.
            let _admission = host.admit_process_control(&target, None).await?;
            ProcessControlOutcome::Process(host.app_project_runtime().apps().inspect_existing(
                &target.project_path,
                &target.owner_path,
                &target.runtime,
            ))
        }
    };
    Ok(match outcome {
        ProcessControlOutcome::Process(Some(snapshot)) => {
            process_inspection(owner_directory, url, snapshot)
        }
        ProcessControlOutcome::Blocked(blocked) => {
            blocked_inspection(owner_directory, url, has_setup, blocked)
        }
        ProcessControlOutcome::Process(None) => AppManifestInspection::Unavailable {
            owner_directory,
            runtime_type: AppRuntimeType::Process,
            reason: "process_not_running",
            browser_url: Some(url),
            process: Some(AppProcessDetails {
                managed: false,
                has_setup,
                logs: AppProcessLogs::default(),
            }),
            missing_variables: Vec::new(),
            variables_problem: None,
        },
    })
}

/// Inspection of a process that Variables keep from launching.
pub fn blocked_inspection(
    owner_directory: String,
    declared_url: String,
    has_setup: bool,
    blocked: VariablesBlock,
) -> AppManifestInspection {
    let (reason, missing_variables, variables_problem) = match blocked {
        VariablesBlock::Missing(missing) => ("missing_app_variables", missing, None),
        VariablesBlock::Unreadable(problem) => {
            ("unreadable_app_variables", Vec::new(), Some(problem))
        }
    };
    AppManifestInspection::Unavailable {
        owner_directory,
        runtime_type: AppRuntimeType::Process,
        reason,
        browser_url: Some(declared_url),
        process: Some(AppProcessDetails {
            managed: false,
            has_setup,
            logs: AppProcessLogs::default(),
        }),
        missing_variables,
        variables_problem,
    }
}

pub fn process_inspection(
    owner_directory: String,
    declared_url: String,
    snapshot: AppProcessSnapshot,
) -> AppManifestInspection {
    match snapshot {
        AppProcessSnapshot::Launching {
            phase,
            has_setup,
            logs,
        } => AppManifestInspection::Launching {
            owner_directory,
            runtime_type: AppRuntimeType::Process,
            phase,
            browser_url: declared_url,
            process: AppProcessDetails {
                managed: true,
                has_setup,
                logs,
            },
        },
        AppProcessSnapshot::Ready {
            url,
            managed,
            has_setup,
            logs,
        } => AppManifestInspection::Ready {
            owner_directory,
            runtime_type: AppRuntimeType::Process,
            viewport_url: url,
            capability_token: None,
            process: Some(AppProcessDetails {
                managed,
                has_setup,
                logs,
            }),
        },
        AppProcessSnapshot::Failed {
            reason,
            url,
            has_setup,
            logs,
        } => AppManifestInspection::Unavailable {
            owner_directory,
            runtime_type: AppRuntimeType::Process,
            reason,
            browser_url: Some(url),
            process: Some(AppProcessDetails {
                managed: false,
                has_setup,
                logs,
            }),
            missing_variables: Vec::new(),
            variables_problem: None,
        },
        AppProcessSnapshot::Stopped {
            url,
            has_setup,
            logs,
        } => AppManifestInspection::Unavailable {
            owner_directory,
            runtime_type: AppRuntimeType::Process,
            reason: "process_stopped",
            browser_url: Some(url),
            process: Some(AppProcessDetails {
                managed: false,
                has_setup,
                logs,
            }),
            missing_variables: Vec::new(),
            variables_problem: None,
        },
    }
}
