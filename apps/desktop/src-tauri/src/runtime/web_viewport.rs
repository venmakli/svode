//! Renderer requests for the client-only web presentation bridge. Raw host
//! resource preparation and stream opens are internal to this adapter.
use crate::apps::{AppSourceState, SourceOwner, WEB_SOURCE_CHANGED_EVENT};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use svode_runtime::{
    RuntimeError,
    content_source::{
        ContentSourceOperations, ContentSourceState,
        web::{Theme, WebSourceDescriptor, WebSourceKind},
    },
};
use tauri::{AppHandle, Emitter, Manager};

#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum WebViewportRequest {
    OpenLocalAppView {
        target: super::remote::app_view::LocalAppTarget,
        opening: bool,
    },
    RefreshLocalAppView {
        viewer_token: String,
        mode: super::remote::app_view::AppViewRefresh,
    },
    ControlLocalAppView {
        viewer_token: String,
        action: svode_runtime::apps::control::ProcessControlAction,
    },
    RevokeLocalAppView {
        viewer_token: String,
    },
    OpenLocalAppDirectory {
        viewer_token: String,
    },
    OpenLocalAppBrowser {
        viewer_token: String,
        expected_url: String,
    },
    OpenWebViewport {
        source: WebViewportSource,
        theme: Theme,
    },
    SetWebViewportTheme {
        capability_token: String,
        theme: Theme,
    },
    RevokeWebViewport {
        capability_token: String,
    },
    ValidateWebViewport {
        capability_token: String,
    },
    InspectSessionWebViewport {
        capability_token: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum WebViewportSource {
    Project {
        project_path: String,
        space_id: Option<String>,
        target_path: String,
        profile: WebSourceKind,
        item_id: Option<String>,
    },
    Local {
        path: String,
    },
    Session {
        project_path: String,
        session: svode_agents::identity::SessionKey,
        reference: svode_runtime::content_source::session::SessionSourceReference,
        lease: Option<uuid::Uuid>,
        expected_participant: Option<uuid::Uuid>,
    },
}

impl WebViewportRequest {
    pub(crate) async fn handle(
        self,
        app: &AppHandle,
        label: &str,
        window: &str,
        copy_session: Option<u64>,
        epoch: u64,
    ) -> Result<Value, RuntimeError> {
        let state = app.state::<AppSourceState>();
        let sources = app.state::<ContentSourceState>();
        let routes = app.state::<super::remote::RemoteRoutes>();
        match self {
            Self::OpenLocalAppView { target, opening } => {
                if copy_session.is_some() || !routes.is_client_only() {
                    return Err(RuntimeError::AddressDenied);
                }
                state
                    .local_views
                    .open(app, &state, window, label, epoch, target, opening)
                    .await
            }
            Self::RefreshLocalAppView { viewer_token, mode } => {
                state
                    .local_views
                    .refresh(app, &state, label, &viewer_token, mode)
                    .await
            }
            Self::ControlLocalAppView {
                viewer_token,
                action,
            } => {
                state
                    .local_views
                    .control(app, &state, label, &viewer_token, action)
                    .await
            }
            Self::RevokeLocalAppView { viewer_token } => {
                state.local_views.revoke(&state, label, &viewer_token);
                Ok(Value::Null)
            }
            Self::OpenLocalAppDirectory { viewer_token } => {
                state
                    .local_views
                    .open_native(app, label, &viewer_token, None)
                    .await?;
                Ok(Value::Null)
            }
            Self::OpenLocalAppBrowser {
                viewer_token,
                expected_url,
            } => {
                state
                    .local_views
                    .open_native(app, label, &viewer_token, Some(&expected_url))
                    .await?;
                Ok(Value::Null)
            }
            Self::InspectSessionWebViewport { capability_token } => {
                state.inspect_session_raw(label, &capability_token).await
            }
            Self::ValidateWebViewport { capability_token } => {
                state.validate(label, &capability_token).await?;
                Ok(Value::Null)
            }
            Self::RevokeWebViewport { capability_token } => {
                state.revoke(label, &capability_token);
                Ok(Value::Null)
            }
            Self::SetWebViewportTheme {
                capability_token,
                theme,
            } => {
                state.set_theme(label, &capability_token, theme)?;
                Ok(Value::Null)
            }
            Self::OpenWebViewport { source, theme } => {
                if sources.epoch(label) != epoch {
                    return Err(RuntimeError::AddressDenied);
                }
                if let Some(session) = copy_session {
                    routes.admit_copy_session(window, session)?;
                }
                let (descriptor, owner) = match source {
                    WebViewportSource::Project {
                        project_path,
                        space_id,
                        target_path,
                        profile,
                        item_id,
                    } => {
                        let params = json!({"projectPath":project_path,"spaceId":space_id,"targetPath":target_path,"kind":profile,"itemId":item_id});
                        if let Some(route) = super::remote_call_route(
                            app,
                            window,
                            "content_source_web_issue",
                            &params,
                        )? {
                            if copy_session.is_some() && copy_session != route.copy_session() {
                                return Err(RuntimeError::RuntimeRestarted);
                            }
                            let result = route.call("content_source_web_issue", params, None).await;
                            let result = match result {
                                Err(RuntimeError::InvalidParameters { .. }) => {
                                    Err(RuntimeError::CapabilityUnavailable)
                                }
                                result => result,
                            };
                            let value = route
                                .describe_action_error(result, app.package_info())
                                .await?;
                            let token = value["capabilityToken"]
                                .as_str()
                                .ok_or(RuntimeError::AddressDenied)?
                                .to_owned();
                            if !routes.current(window, &route) || sources.epoch(label) != epoch {
                                route.release_content_token(&token);
                                return Err(RuntimeError::AddressDenied);
                            }
                            let descriptor: WebSourceDescriptor = serde_json::from_value(value)
                                .map_err(|_| {
                                    route.release_content_token(&token);
                                    RuntimeError::AddressDenied
                                })?;
                            (
                                descriptor,
                                SourceOwner::remote(app, window, label, epoch, route),
                            )
                        } else {
                            if routes.is_client_only()
                                || copy_session.is_some()
                                || super::copy_address::is_remote_key(&project_path)
                                || routes.separate(Path::new(&project_path))
                            {
                                return Err(RuntimeError::AddressDenied);
                            }
                            let embedded = app.state::<super::identity::EmbeddedHost>();
                            let host = embedded.get().await?;
                            let runtime = super::LocalRuntime {
                                app,
                                host,
                                webview_label: label,
                                window_label: window,
                                source_epoch: epoch,
                                stream: None,
                                subscriber: None,
                            };
                            let descriptor = runtime
                                .content_source_web_issue(
                                    project_path.clone(),
                                    space_id,
                                    target_path,
                                    profile,
                                    item_id,
                                )
                                .await?;
                            let project = PathBuf::from(project_path)
                                .canonicalize()
                                .map_err(|_| RuntimeError::AddressDenied)?;
                            (
                                descriptor,
                                SourceOwner::embedded(
                                    app,
                                    window,
                                    label,
                                    epoch,
                                    Some(project),
                                    Some(host.clone()),
                                ),
                            )
                        }
                    }
                    WebViewportSource::Session {
                        project_path,
                        session,
                        reference,
                        lease,
                        expected_participant,
                    } => {
                        let source = super::remote::session_content::SessionSourceRoute::admit(
                            app,
                            label,
                            window,
                            epoch,
                            copy_session,
                            &project_path,
                            lease,
                            expected_participant,
                        )
                        .await?;
                        let descriptor = source.issue_web(app, session, reference).await?;
                        (
                            descriptor,
                            SourceOwner::session(app, window, label, epoch, source),
                        )
                    }
                    WebViewportSource::Local { path } => {
                        if copy_session.is_some()
                            || routes
                                .window(window)
                                .is_some_and(|route| route.is_external())
                            || super::copy_address::is_remote_key(&path)
                        {
                            return Err(RuntimeError::AddressDenied);
                        }
                        let descriptor = sources.issue_local_web(
                            label,
                            epoch,
                            Path::new(&path),
                            notifier(app, label),
                        )?;
                        (
                            descriptor,
                            SourceOwner::embedded(app, window, label, epoch, None, None),
                        )
                    }
                };
                serde_json::to_value(state.issue(descriptor, owner, theme).await?)
                    .map_err(|_| RuntimeError::RuntimeUnavailable)
            }
        }
    }
}

pub(crate) fn notifier(app: &AppHandle, label: &str) -> svode_runtime::content_source::web::Notify {
    let app = app.clone();
    let label = label.to_owned();
    std::sync::Arc::new(move |token, invalid| {
        let _ = app.emit_to(
            &label,
            WEB_SOURCE_CHANGED_EVENT,
            json!({"capabilityToken":token,"invalid":invalid}),
        );
    })
}
