use std::fs;
use std::path::Path;

use serde::Deserialize;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_opener::OpenerExt;

use super::AppSourceState;
use super::launch::resolve_runtime_environment;
use crate::AppError;
use crate::project_runtime::ProjectRuntimeState;
use crate::runtime::LocalRuntime;
use crate::space::app_variables::publish_variables_changed;
use crate::space::settings::AppSettingsState;
use svode_core::apps::manifest::{
    APP_MANIFEST_NAME, AppManifestDiagnostic, AppProcessRuntime, AppRuntimeType, ValidatedRuntime,
    read_and_validate_manifest, resolve_app_owner,
};
use svode_core::system_path;
use svode_runtime::apps::launch::{
    LaunchAuthority, LaunchOutcome, LaunchRequest, VariablesBlock, launch,
};
use svode_runtime::apps::process::{
    AppProcessAction, AppProcessAdmission, AppProcessSnapshot, AppProcessState,
};
use svode_runtime::apps::{
    AppManifestInspection, AppOperations, AppProcessDetails, AppProcessLogs,
};
use svode_runtime::variables::catalog::{AppEnvironment, clear_owner_usage};
#[cfg(test)]
use svode_runtime::{apps::MissingAppVariable, error::VariablesProblem};

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AppProcessControlAction {
    Retry,
    Restart,
    Stop,
    RerunSetup,
}

impl AppOperations for LocalRuntime<'_> {
    async fn app_manifest_inspect(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
    ) -> Result<AppManifestInspection, AppError> {
        let app = self.app;
        let settings_state = app.state::<AppSettingsState>();
        let source_state = app.state::<AppSourceState>();
        let projects = app.state::<ProjectRuntimeState>();
        let process_state = projects.runtime().apps();
        let owner = resolve_app_owner(Path::new(&project_path), space_id.as_deref(), &owner_path)?;
        let owner_directory = system_path::user_facing_path(&owner.owner_path);
        let Some(manifest) = read_and_validate_manifest(&owner.owner_path)? else {
            process_state.invalidate_owner(&owner.project_path, &owner.owner_path);
            clear_variable_usage(app, &settings_state, &owner.owner_path).await;
            return Ok(AppManifestInspection::Missing { owner_directory });
        };
        let runtime = match manifest {
            Ok(runtime) => runtime,
            Err(diagnostics) => {
                process_state.invalidate_owner(&owner.project_path, &owner.owner_path);
                clear_variable_usage(app, &settings_state, &owner.owner_path).await;
                return Ok(AppManifestInspection::Invalid {
                    owner_directory,
                    diagnostics,
                });
            }
        };

        match runtime {
            ValidatedRuntime::Url { url } => {
                process_state.invalidate_owner(&owner.project_path, &owner.owner_path);
                clear_variable_usage(app, &settings_state, &owner.owner_path).await;
                Ok(AppManifestInspection::Ready {
                    owner_directory,
                    runtime_type: AppRuntimeType::Url,
                    viewport_url: url,
                    capability_token: None,
                    process: None,
                })
            }
            ValidatedRuntime::Process(runtime) => {
                let admission = projects
                    .runtime()
                    .admit_app_process(
                        &owner.project_path,
                        space_id.as_deref(),
                        &owner.owner_path,
                        || crate::app_windows::is_project_window_open(app, &owner.project_path),
                        None,
                        super::process_notifier(app),
                    )
                    .await?;
                if let Some(snapshot) =
                    process_state.inspect_existing(&owner.project_path, &owner.owner_path, &runtime)
                {
                    return Ok(process_inspection(owner_directory, runtime.url, snapshot));
                }
                let environment = resolve_runtime_environment(
                    app,
                    &owner.project_path,
                    space_id.as_deref(),
                    &owner.owner_path,
                    &runtime,
                )
                .await?;
                launch_inspection(
                    process_state,
                    admission,
                    owner_directory,
                    runtime,
                    environment,
                    LaunchRequest::InspectOrLaunch,
                )
            }
            ValidatedRuntime::Static { public_root, entry } => {
                process_state.invalidate_owner(&owner.project_path, &owner.owner_path);
                clear_variable_usage(app, &settings_state, &owner.owner_path).await;
                let declared_root = owner.owner_path.join(&public_root);
                let root_metadata = fs::symlink_metadata(&declared_root);
                if !matches!(root_metadata, Ok(ref metadata) if metadata.is_dir() && !metadata.file_type().is_symlink())
                {
                    return Ok(AppManifestInspection::Unavailable {
                        owner_directory,
                        runtime_type: AppRuntimeType::Static,
                        reason: "static_public_root_unavailable",
                        browser_url: None,
                        process: None,
                        missing_variables: Vec::new(),
                        variables_problem: None,
                    });
                }
                let canonical_root = fs::canonicalize(&declared_root)?;
                if !canonical_root.starts_with(&owner.owner_path) {
                    return Ok(AppManifestInspection::Invalid {
                        owner_directory,
                        diagnostics: vec![AppManifestDiagnostic {
                            code: "path_escape",
                            path: "runtime.publicRoot".to_string(),
                            message: "publicRoot escapes the App owner directory".to_string(),
                        }],
                    });
                }
                let declared_entry = canonical_root.join(&entry);
                let entry_metadata = fs::symlink_metadata(&declared_entry);
                if !matches!(entry_metadata, Ok(ref metadata) if metadata.is_file() && !metadata.file_type().is_symlink())
                {
                    return Ok(AppManifestInspection::Unavailable {
                        owner_directory,
                        runtime_type: AppRuntimeType::Static,
                        reason: "static_entry_unavailable",
                        browser_url: None,
                        process: None,
                        missing_variables: Vec::new(),
                        variables_problem: None,
                    });
                }
                let canonical_entry = fs::canonicalize(&declared_entry)?;
                if !canonical_entry.starts_with(&canonical_root) {
                    return Ok(AppManifestInspection::Invalid {
                        owner_directory,
                        diagnostics: vec![AppManifestDiagnostic {
                            code: "path_escape",
                            path: "runtime.entry".to_string(),
                            message: "entry escapes runtime.publicRoot".to_string(),
                        }],
                    });
                }
                let (token, viewport_url) = source_state
                    .issue(
                        canonical_root,
                        owner.owner_path.join(APP_MANIFEST_NAME),
                        &entry,
                        self.webview_label,
                    )
                    .await?;
                Ok(AppManifestInspection::Ready {
                    owner_directory,
                    runtime_type: AppRuntimeType::Static,
                    viewport_url,
                    capability_token: Some(token),
                    process: None,
                })
            }
        }
    }
}

#[tauri::command]
pub(crate) async fn app_process_control(
    app: AppHandle,
    project_path: String,
    space_id: Option<String>,
    owner_path: String,
    action: AppProcessControlAction,
) -> Result<AppManifestInspection, AppError> {
    crate::project_runtime::require_embedded_project(&app, Path::new(&project_path))?;
    let owner = resolve_app_owner(Path::new(&project_path), space_id.as_deref(), &owner_path)?;
    let owner_directory = system_path::user_facing_path(&owner.owner_path);

    let projects = app.state::<ProjectRuntimeState>();
    let process_state = projects.runtime().apps();
    let admission = projects
        .runtime()
        .admit_app_process(
            &owner.project_path,
            space_id.as_deref(),
            &owner.owner_path,
            || crate::app_windows::is_project_window_open(&app, &owner.project_path),
            None,
            super::process_notifier(&app),
        )
        .await?;
    let runtime = current_process_runtime(&owner.owner_path)?;

    if matches!(action, AppProcessControlAction::Stop) {
        let snapshot = process_state
            .stop_admitted(&admission, &runtime)?
            .ok_or_else(|| AppError::General("App process is not running".to_string()))?;
        let url = match &snapshot {
            AppProcessSnapshot::Launching { .. } => unreachable!("stopped snapshot is terminal"),
            AppProcessSnapshot::Ready { url, .. }
            | AppProcessSnapshot::Failed { url, .. }
            | AppProcessSnapshot::Stopped { url, .. } => url.clone(),
        };
        return Ok(process_inspection(owner_directory, url, snapshot));
    }

    let environment = resolve_runtime_environment(
        &app,
        &owner.project_path,
        space_id.as_deref(),
        &owner.owner_path,
        &runtime,
    )
    .await?;
    let action = match action {
        AppProcessControlAction::Retry => AppProcessAction::Retry,
        AppProcessControlAction::Restart => AppProcessAction::Restart,
        AppProcessControlAction::RerunSetup => AppProcessAction::RerunSetup,
        AppProcessControlAction::Stop => unreachable!(),
    };
    launch_inspection(
        process_state,
        admission,
        owner_directory,
        runtime,
        environment,
        LaunchRequest::Control(action),
    )
}

/// Surface inspection of a launch with the shared launch steps.
fn launch_inspection(
    process_state: &AppProcessState,
    admission: AppProcessAdmission,
    owner_directory: String,
    runtime: AppProcessRuntime,
    environment: AppEnvironment,
    request: LaunchRequest,
) -> Result<AppManifestInspection, AppError> {
    let url = runtime.url.clone();
    let has_setup = runtime.setup.is_some();
    Ok(
        match launch(
            process_state,
            LaunchAuthority::Admitted(admission),
            runtime,
            environment,
            request,
        )? {
            LaunchOutcome::Process(snapshot) => process_inspection(owner_directory, url, snapshot),
            LaunchOutcome::Blocked(blocked) => {
                blocked_inspection(owner_directory, url, has_setup, blocked)
            }
        },
    )
}

fn current_process_runtime(owner_path: &Path) -> Result<AppProcessRuntime, AppError> {
    match read_and_validate_manifest(owner_path)? {
        None => Err(AppError::FileNotFound("app.yaml".to_string())),
        Some(Err(diagnostics)) => Err(AppError::General(
            diagnostics
                .first()
                .map(|diagnostic| diagnostic.message.clone())
                .unwrap_or_else(|| "app.yaml is invalid".to_string()),
        )),
        Some(Ok(ValidatedRuntime::Process(runtime))) => Ok(runtime),
        Some(Ok(_)) => Err(AppError::General(
            "App process controls require a process runtime".to_string(),
        )),
    }
}

/// Inspection of a process App that Variables keep from launching.
fn blocked_inspection(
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

fn process_inspection(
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

/// Usage of an App without Variables never decides its inspection; a usage
/// left unsaved is recorded by the next successful check.
async fn clear_variable_usage(
    app: &AppHandle,
    settings_state: &AppSettingsState,
    owner_path: &Path,
) {
    let owner_key = system_path::user_facing_path(owner_path);
    let Ok(config_dir) = app.path().app_config_dir() else {
        return;
    };
    let changed = settings_state
        .variables()
        .run_locked(move || clear_owner_usage(&config_dir, &owner_key))
        .await;
    if matches!(changed, Ok(true)) {
        publish_variables_changed(app);
    }
}

#[tauri::command]
pub(crate) fn app_source_revoke(state: State<'_, AppSourceState>, capability_token: String) {
    state.revoke(&capability_token);
}

#[tauri::command]
pub(crate) fn app_open_owner_directory(
    app: AppHandle,
    project_path: String,
    space_id: Option<String>,
    owner_path: String,
) -> Result<(), AppError> {
    let owner = resolve_app_owner(Path::new(&project_path), space_id.as_deref(), &owner_path)?;
    app.opener()
        .open_path(
            system_path::user_facing_path(&owner.owner_path),
            None::<&str>,
        )
        .map_err(|error| AppError::General(error.to_string()))
}

#[tauri::command]
pub(crate) fn app_open_browser(app: AppHandle, url: String) -> Result<(), AppError> {
    let parsed = tauri::Url::parse(&url)
        .map_err(|_| AppError::PathNotAccessible("invalid App URL".to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(AppError::PathNotAccessible("invalid App URL".to_string()));
    }
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|error| AppError::General(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use svode_core::apps::manifest::AppCommandRecipe;
    use svode_core::variables::{Error, Failure, SourceOwner};
    use svode_runtime::apps::launch::apply_environment;

    fn runtime() -> AppProcessRuntime {
        AppProcessRuntime {
            setup: None,
            start: AppCommandRecipe {
                argv: vec!["serve".into()],
                cwd: None,
                inputs: Vec::new(),
            },
            url: "http://127.0.0.1:4173".into(),
            environment: BTreeMap::new(),
            environment_declaration: BTreeMap::new(),
        }
    }

    fn blocked(environment: AppEnvironment) -> serde_json::Value {
        let Err(blocked) = apply_environment(runtime(), environment) else {
            panic!("Variables must block the process");
        };
        serde_json::to_value(blocked_inspection(
            "/tmp/project/app".into(),
            runtime().url,
            false,
            blocked,
        ))
        .unwrap()
    }

    #[test]
    fn unreadable_variables_block_the_process_with_their_cause_and_no_names() {
        let problem = VariablesProblem::new(
            Failure::at(
                Error::LegacyFormat,
                Path::new("/tmp/library/settings.json"),
                Some("appVariableRegistry"),
            ),
            SourceOwner::Global,
        );
        let value = blocked(AppEnvironment::Unreadable(problem));
        assert_eq!(value["status"], "unavailable");
        assert_eq!(value["runtimeType"], "process");
        assert_eq!(value["reason"], "unreadable_app_variables");
        assert_eq!(value["variablesProblem"]["category"], "legacy_format");
        assert_eq!(value["variablesProblem"]["owner"]["scope"], "global");
        assert_eq!(value["browserUrl"], "http://127.0.0.1:4173");
        assert!(value.get("missingVariables").is_none());

        let unknown =
            serde_json::to_value(VariablesProblem::unknown(SourceOwner::Project)).unwrap();
        assert_eq!(unknown["category"], "unknown");
        assert!(unknown["code"].is_null());

        let missing = vec![MissingAppVariable {
            reference_name: "API_URL".into(),
            entry_name: "API_URL".into(),
        }];
        let value = blocked(AppEnvironment::Missing(missing));
        assert_eq!(value["reason"], "missing_app_variables");
        assert_eq!(value["missingVariables"][0]["referenceName"], "API_URL");
        assert!(value.get("variablesProblem").is_none());

        let environment = BTreeMap::from([("API_URL".to_string(), "http://x".to_string())]);
        let Ok(ready) = apply_environment(runtime(), AppEnvironment::Ready(environment)) else {
            panic!("ready Variables give the process its environment");
        };
        assert_eq!(ready.environment["API_URL"], "http://x");
    }
}
