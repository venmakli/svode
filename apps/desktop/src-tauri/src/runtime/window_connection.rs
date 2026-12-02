//! Client-side requests for the project's bound channel.

use serde::Deserialize;
use serde_json::Value;
use svode_runtime::channel::OperationKey;
use svode_runtime::{Request, RuntimeError};
use tauri::AppHandle;

use tauri::Manager;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum DesktopRequest {
    Runtime(Request),
    Window(WindowConnectionRequest),
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum WindowConnectionRequest {
    ProjectConnectionStatus {
        project_path: String,
    },
    RetryProjectConnection {
        project_path: String,
    },
    CheckPageCreation {
        params: Value,
        key: OperationKey,
    },
    CheckCollectionCreation {
        operation: String,
        params: Value,
        key: OperationKey,
    },
}

impl WindowConnectionRequest {
    pub(super) async fn handle(
        self,
        app: &AppHandle,
        window: &str,
        copy_session: Option<u64>,
    ) -> Result<Value, RuntimeError> {
        {
            let routes = app.state::<super::remote::RemoteRoutes>();
            let route = routes
                .window(window)
                .filter(|route| copy_session.is_none() || copy_session == route.copy_session());
            match self {
                Self::ProjectConnectionStatus { project_path } => Ok(route
                    .and_then(|route| route.connection_status(&project_path))
                    .unwrap_or(Value::Null)),
                Self::RetryProjectConnection { project_path } => {
                    let route = route
                        .filter(|route| route.connection_status(&project_path).is_some())
                        .ok_or(RuntimeError::AddressDenied)?;
                    route.retry_connection().await?;
                    Ok(Value::Null)
                }
                Self::CheckCollectionCreation {
                    operation,
                    params,
                    key,
                } => {
                    let route = super::remote_call_route(app, window, &operation, &params)?
                        .filter(|route| route.is_external() && copy_session == route.copy_session())
                        .ok_or(RuntimeError::AddressDenied)?;
                    let outcome = route
                        .check_collection_creation(&operation, params, key)
                        .await;
                    if !routes.current(window, &route) {
                        return Err(RuntimeError::AddressDenied);
                    }
                    outcome
                }
                Self::CheckPageCreation { params, key } => {
                    let route = super::remote_call_route(app, window, "create_page", &params)?
                        .filter(|route| route.is_external() && copy_session == route.copy_session())
                        .ok_or(RuntimeError::AddressDenied)?;
                    let outcome = route.check_page_creation(params, key).await;
                    if !routes.current(window, &route) {
                        return Err(RuntimeError::AddressDenied);
                    }
                    outcome
                }
            }
        }
    }
}
