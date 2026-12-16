use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;

use crate::AppError;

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
    use std::collections::BTreeMap;
    use std::path::Path;
    use svode_core::apps::manifest::{AppCommandRecipe, AppProcessRuntime};
    use svode_core::variables::{Error, Failure, SourceOwner};
    use svode_runtime::apps::launch::apply_environment;
    use svode_runtime::apps::presentation::blocked_inspection;
    use svode_runtime::variables::catalog::AppEnvironment;
    use svode_runtime::{apps::MissingAppVariable, error::VariablesProblem};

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
