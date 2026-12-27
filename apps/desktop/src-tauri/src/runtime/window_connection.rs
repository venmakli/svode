//! Client-side requests for the project's bound channel.

use serde::Deserialize;
use serde_json::Value;
use svode_client::outcomes::{Check, Recipient};
use svode_client::targets::ProjectCopy;
use svode_protocol::{OperationKey, RuntimeError};
use svode_runtime::Request;
use tauri::AppHandle;

use tauri::Manager;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum DesktopRequest {
    Runtime(Request),
    LinkedSession(super::remote::linked_sessions::LinkedSessionRequest),
    SessionContent(super::remote::session_content::SessionContentRequest),
    GitCredentials(svode_client::git::credentials::GitCredentialRequest),
    Import(crate::attachments::managed_import::ManagedImportRequest),
    ChatAttachments(super::remote::session_attachments::DeviceChatRequest),
    Viewport(super::web_viewport::WebViewportRequest),
    Window(WindowConnectionRequest),
}

impl DesktopRequest {
    pub(super) fn admit_recipient(&self, recipient: Recipient) -> Result<(), RuntimeError> {
        use super::remote::{
            session_attachments::DeviceChatRequest, session_content::SessionContentRequest,
        };
        use super::web_viewport::{WebViewportRequest, WebViewportSource};
        use crate::attachments::managed_import::ManagedImportRequest;
        use svode_protocol::routing::operations;

        let operation = match (self, recipient) {
            (Self::Runtime(Request::Call { operation, .. }), Recipient::Handle) => {
                operation.as_str()
            }
            (Self::Import(ManagedImportRequest::Start { .. }), _) => {
                operations::attachments_import_file.name
            }
            (Self::ChatAttachments(DeviceChatRequest::Send { .. }), _) => {
                operations::session_attachments_send.name
            }
            (Self::SessionContent(SessionContentRequest::Issue { .. }), _) => {
                operations::content_source_session_issue.name
            }
            (
                Self::Viewport(WebViewportRequest::OpenWebViewport {
                    source: WebViewportSource::Session { .. },
                    ..
                }),
                _,
            ) => operations::content_source_session_web_issue.name,
            _ => return Err(RuntimeError::AddressDenied),
        };
        recipient.admit(operation)
    }
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum WindowConnectionRequest {
    RetryLocalHome,
    RecheckProjectConfiguration {
        id: String,
        explicit: bool,
    },
    ProjectConnectionStatus {
        project_path: String,
    },
    RetryProjectConnection {
        project_path: String,
    },
    DisconnectProjectConnection {
        project_path: String,
    },
    RemoveRemoteProject {
        project_key: String,
        delete_files: bool,
        check_only: bool,
    },
    CheckOutcome {
        operation: String,
        #[serde(default)]
        params: Value,
        key: Option<OperationKey>,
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
            let _topology = if matches!(
                &self,
                Self::RemoveRemoteProject { .. }
                    | Self::DisconnectProjectConnection { .. }
                    | Self::RecheckProjectConfiguration { .. }
            ) {
                Some(crate::native_quit::topology_change(app)?)
            } else {
                None
            };
            let routes = app.state::<super::remote::RemoteRoutes>();
            let route = routes
                .window(window)
                .filter(|route| copy_session.is_none() || copy_session == route.copy_session());
            match self {
                Self::RetryLocalHome => {
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    if copy_session.is_none() {
                        super::remote::local::windows::ensure_home(app)
                            .await
                            .map_err(super::remote::local::windows::home_failure)?;
                        routes
                            .retained_local_home()
                            .await
                            .ok_or(RuntimeError::RuntimeUnavailable)?
                            .recheck_projects()
                            .await
                            .map_err(super::remote::local::windows::home_failure)?;
                        return Ok(Value::Null);
                    }
                    Err(RuntimeError::AddressDenied)
                }
                Self::RecheckProjectConfiguration { id, explicit } => {
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    if copy_session.is_none() {
                        return super::remote::local::windows::recheck(app, window, id, explicit)
                            .await;
                    }
                    let _ = (id, explicit);
                    Err(RuntimeError::AddressDenied)
                }
                Self::ProjectConnectionStatus { project_path } => Ok(routes
                    .window_status(window, copy_session, &project_path)
                    .unwrap_or(Value::Null)),
                Self::RetryProjectConnection { project_path } => {
                    let route = route
                        .filter(|route| route.connection_status(&project_path).is_some())
                        .ok_or(RuntimeError::AddressDenied)?;
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    if route.is_prepared_local() {
                        super::remote::local::windows::retry_project(app, window, &route).await?;
                    } else {
                        route.retry_connection().await?;
                    }
                    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
                    route.retry_connection().await?;
                    if !routes.current(window, &route) {
                        return Err(RuntimeError::AddressDenied);
                    }
                    Ok(Value::Null)
                }
                Self::DisconnectProjectConnection { project_path } => {
                    let route = route
                        .filter(|route| {
                            route.is_external() && route.connection_status(&project_path).is_some()
                        })
                        .ok_or(RuntimeError::AddressDenied)?;
                    routes.suspend_machine(
                        route.machine_id(),
                        svode_client::recovery::ConnectionPhase::Disconnected,
                    );
                    Ok(Value::Null)
                }
                Self::RemoveRemoteProject {
                    project_key,
                    delete_files,
                    check_only,
                } => {
                    let catalog = app.state::<crate::ssh::catalog::MachineCatalog>();
                    let (_, address) = catalog
                        .saved_project(&project_key)
                        .map_err(|_| RuntimeError::AddressDenied)?;
                    let route = routes.project_copy(&project_key)?;
                    route.require_address(&address)?;
                    route
                        .remove_saved_project(delete_files, check_only, app.package_info())
                        .await?;
                    // Only confirmed host absence removes this exact snapshot.
                    catalog.remove_project(&address).map_err(|error| {
                        tracing::warn!(reason = %error.message, "Host deletion confirmed; could not remove saved project");
                        RuntimeError::OperationOutcomeUnknown
                    })?;
                    crate::app_windows::release_project_window(app, &project_key);
                    routes.forget_copy(&project_key);
                    app.state::<super::RuntimeSignals>().publish(
                        &svode_runtime::signals::Signal::Project(
                            svode_runtime::signals::ProjectSignal::SavedCopyRemoved {
                                project_id: project_key,
                            },
                        ),
                    );
                    Ok(Value::Null)
                }
                Self::CheckOutcome {
                    operation,
                    params,
                    key,
                } => {
                    let check = Check::explicit(&operation)?;
                    if check == Check::Home {
                        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                        if copy_session.is_none() {
                            return routes.check_home_creation(&operation, key).await;
                        }
                        return Err(RuntimeError::AddressDenied);
                    }
                    let route = routes
                        .window(window)
                        .filter(|route| {
                            route.uses_connection_recovery() && copy_session == route.copy_session()
                        })
                        .ok_or(RuntimeError::AddressDenied)?;
                    let outcome = match (check, key) {
                        (Check::Body, None) => Box::pin(route.check_body(params)).await,
                        (Check::Body, Some(_)) | (_, None) => {
                            return Err(RuntimeError::AddressDenied);
                        }
                        (_, Some(key)) => route.check_creation(&operation, params, key).await,
                    };
                    if !routes.current(window, &route) {
                        return Err(RuntimeError::AddressDenied);
                    }
                    outcome
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DesktopRequest;
    use serde_json::json;

    #[test]
    fn credential_wire_is_typed_and_logs_neither_username_nor_token() {
        let request: DesktopRequest = serde_json::from_value(json!({
            "type":"save_git_credentials",
            "target":{"kind":"repository","spacePath":"svode-remote:fixture","remoteUrl":"https://fixture.invalid/repo.git"},
            "planId":"fixture-plan",
            "username":"synthetic-user",
            "password":"synthetic-token"
        })).unwrap();
        let DesktopRequest::GitCredentials(request) = request else {
            panic!("not the typed credential route")
        };
        let debug = format!("{request:?}");
        assert!(!debug.contains("synthetic-user") && !debug.contains("synthetic-token"));
        let (operation, params) = request.into_call();
        assert_eq!(operation, "git_credential_save_repository");
        assert_eq!(params["spacePath"], "svode-remote:fixture");
        assert_eq!(params["planId"], "fixture-plan");
    }
}
