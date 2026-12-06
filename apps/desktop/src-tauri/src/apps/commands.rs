use std::path::Path;

use tauri::{AppHandle, Manager};
use tauri_plugin_opener::OpenerExt;

use super::{AppSourceState, SourceOwner};
use crate::AppError;
use crate::project_runtime::ProjectRuntimeState;
use crate::runtime::LocalRuntime;
use svode_core::apps::manifest::{AppManifestDiagnostic, AppRuntimeType, resolve_app_owner};
use svode_core::system_path;
use svode_runtime::app_process::{AppProcessTarget, ProcessControlHost, apply_host_control};
use svode_runtime::apps::control::{
    ProcessControlAction, ProcessControlOutcome, resolve_process_target,
};
use svode_runtime::apps::presentation::{
    LocalViewIntent, blocked_inspection, inspect_local_view, process_inspection,
};
use svode_runtime::apps::process::AppProcessAdmission;
use svode_runtime::apps::{AppManifestInspection, AppOperations};
use svode_runtime::content_source::{
    ContentSourceOperations,
    web::{Theme, WebSourceKind},
};
#[cfg(test)]
use svode_runtime::{apps::MissingAppVariable, error::VariablesProblem};

impl ProcessControlHost for LocalRuntime<'_> {
    fn app_project_runtime(&self) -> &svode_runtime::project_runtime::ProjectRuntime {
        self.app.state::<ProjectRuntimeState>().inner().runtime()
    }

    fn app_process_notifier(&self) -> svode_runtime::apps::process::AppProcessNotification {
        super::process_notifier(self.app)
    }

    fn allows_local_app_open(&self) -> bool {
        true
    }

    async fn admit_process_control(
        &self,
        target: &AppProcessTarget,
        _action: Option<ProcessControlAction>,
    ) -> Result<AppProcessAdmission, AppError> {
        crate::project_runtime::require_embedded_project(self.app, &target.project_path)?;
        self.app_project_runtime()
            .admit_app_process(
                &target.project_path,
                target.space_id.as_deref(),
                &target.owner_path,
                || crate::app_windows::is_project_window_open(self.app, &target.project_path),
                None,
                self.app_process_notifier(),
            )
            .await
    }
}

impl AppOperations for LocalRuntime<'_> {
    async fn app_manifest_inspect(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
    ) -> Result<AppManifestInspection, AppError> {
        let app = self.app;
        let source_state = app.state::<AppSourceState>();
        // Compatibility delivery uses the exact same declaration,
        // process and Variables presentation as the host-only adapter.
        let inspection = inspect_local_view(
            self,
            Path::new(&project_path),
            space_id.as_deref(),
            &owner_path,
            LocalViewIntent::Open,
        )
        .await?;
        let AppManifestInspection::Metadata {
            owner_directory,
            runtime_type: AppRuntimeType::Static,
        } = inspection
        else {
            return Ok(inspection);
        };
        // Only the compatibility static byte bridge lives here until cutover.
        let owner = resolve_app_owner(Path::new(&project_path), space_id.as_deref(), &owner_path)?;
        let source = match self
            .content_source_web_issue(
                project_path,
                space_id,
                owner_path,
                WebSourceKind::StaticApp,
                None,
            )
            .await
        {
            Ok(source) => source,
            Err(svode_runtime::RuntimeError::Operation { evidence, .. }) => {
                let reason = match evidence["kind"].as_str() {
                    Some("static_public_root_unavailable") => "static_public_root_unavailable",
                    Some("static_entry_unavailable") => "static_entry_unavailable",
                    Some("path_unresolved") => {
                        return Ok(AppManifestInspection::Invalid {
                            owner_directory,
                            diagnostics: vec![AppManifestDiagnostic {
                                code: "path_escape",
                                path: "runtime.publicRoot".into(),
                                message: "static source escapes its owner".into(),
                            }],
                        });
                    }
                    _ => "static_entry_unavailable",
                };
                return Ok(AppManifestInspection::Unavailable {
                    owner_directory,
                    runtime_type: AppRuntimeType::Static,
                    reason,
                    browser_url: None,
                    process: None,
                    missing_variables: Vec::new(),
                    variables_problem: None,
                });
            }
            Err(error) => return Err(AppError::General(format!("{error:?}"))),
        };
        let bridge = source_state
            .issue(
                source,
                SourceOwner::embedded(
                    app,
                    self.window_label,
                    self.webview_label,
                    self.source_epoch,
                    Some(owner.project_path),
                    Some(self.host.clone()),
                ),
                Theme::Light,
            )
            .await
            .map_err(|e| AppError::General(format!("{e:?}")))?;
        Ok(AppManifestInspection::Ready {
            owner_directory,
            runtime_type: AppRuntimeType::Static,
            viewport_url: bridge.viewport_url,
            capability_token: Some(bridge.capability_token),
            process: None,
        })
    }

    async fn app_process_control(
        &self,
        project_path: String,
        space_id: Option<String>,
        owner_path: String,
        action: ProcessControlAction,
    ) -> Result<AppManifestInspection, AppError> {
        crate::project_runtime::require_embedded_project(self.app, Path::new(&project_path))?;
        let target =
            resolve_process_target(Path::new(&project_path), space_id.as_deref(), &owner_path)?;
        let owner_directory = system_path::user_facing_path(&target.owner_path);
        let url = target.runtime.url.clone();
        let has_setup = target.runtime.setup.is_some();
        Ok(match apply_host_control(self, &target, action).await? {
            ProcessControlOutcome::Process(Some(snapshot)) => {
                process_inspection(owner_directory, url, snapshot)
            }
            ProcessControlOutcome::Process(None) => {
                return Err(AppError::General("App process is not running".into()));
            }
            ProcessControlOutcome::Blocked(blocked) => {
                blocked_inspection(owner_directory, url, has_setup, blocked)
            }
        })
    }
}

#[tauri::command]
pub(crate) fn app_open_owner_directory(
    app: AppHandle,
    project_path: String,
    space_id: Option<String>,
    owner_path: String,
) -> Result<(), AppError> {
    if app
        .state::<crate::runtime::remote::RemoteRoutes>()
        .is_client_only()
    {
        return Err(AppError::RuntimeCapabilityUnavailable);
    }
    let owner = resolve_app_owner(Path::new(&project_path), space_id.as_deref(), &owner_path)?;
    app.opener()
        .open_path(
            system_path::user_facing_path(&owner.owner_path),
            None::<&str>,
        )
        .map_err(|error| AppError::General(format!("{error:?}")))
}

#[tauri::command]
pub(crate) fn app_open_browser(app: AppHandle, url: String) -> Result<(), AppError> {
    if app
        .state::<crate::runtime::remote::RemoteRoutes>()
        .is_client_only()
    {
        return Err(AppError::RuntimeCapabilityUnavailable);
    }
    open_browser_url(&app, &url)
}

pub(crate) fn open_browser_url(app: &AppHandle, url: &str) -> Result<(), AppError> {
    let parsed = tauri::Url::parse(url)
        .map_err(|_| AppError::PathNotAccessible("invalid App URL".to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(AppError::PathNotAccessible("invalid App URL".to_string()));
    }
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|error| AppError::General(format!("{error:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use svode_core::apps::manifest::{AppCommandRecipe, AppProcessRuntime};
    use svode_core::variables::{Error, Failure, SourceOwner};
    use svode_runtime::apps::launch::apply_environment;
    use svode_runtime::variables::catalog::AppEnvironment;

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
