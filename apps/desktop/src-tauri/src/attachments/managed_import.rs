//! Device half of managed import. The serving runtime, not this IPC adapter,
//! owns destination admission, staging, publication and keyed effects.
use crate::AppError;
use serde::Deserialize;
use serde_json::Value;
use svode_protocol::RuntimeError;
use svode_runtime::attachment_import::DeviceImportSource;
use tauri::{AppHandle, Manager};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ManagedImportInput {
    pub project_path: String,
    pub space_id: Option<String>,
    pub content_path: String,
    pub source_path: String,
    pub file_name: Option<String>,
    pub operation_id: uuid::Uuid,
}
#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum ManagedImportRequest {
    #[serde(rename = "managed_attachment_import")]
    Start { params: ManagedImportInput },
    #[serde(rename = "cancel_attachment_import")]
    Cancel {
        project_path: String,
        operation_id: uuid::Uuid,
    },
    #[serde(rename = "check_attachment_import")]
    Check {
        project_path: String,
        key: Option<svode_protocol::OperationKey>,
        operation_id: Option<uuid::Uuid>,
    },
}
use svode_client::attachments::attempts::{Attempts, Kind, Stop};

pub(crate) struct DeviceImportAttempts {
    clock: std::time::Instant,
    attempts: std::sync::Mutex<Attempts>,
}
impl Default for DeviceImportAttempts {
    fn default() -> Self {
        Self {
            clock: std::time::Instant::now(),
            attempts: Default::default(),
        }
    }
}
impl DeviceImportAttempts {
    fn begin(
        &self,
        consumer: &str,
        project: &str,
        id: uuid::Uuid,
        kind: Kind,
    ) -> Result<Stop, RuntimeError> {
        self.attempts
            .lock()
            .unwrap()
            .begin(consumer, project, id, kind, self.clock.elapsed())?
            .ok_or_else(svode_runtime::attachment_import::cancelled_error)
    }
    pub(crate) fn cancel(&self, consumer: &str, project: &str, id: uuid::Uuid, kind: Kind) {
        self.attempts
            .lock()
            .unwrap()
            .cancel(consumer, project, id, kind, self.clock.elapsed());
    }
}
pub(crate) fn release_consumer(app: &AppHandle, consumer: &str) {
    app.state::<DeviceImportAttempts>()
        .attempts
        .lock()
        .unwrap()
        .release(consumer);
}
pub(crate) struct DeviceAttemptGuard {
    app: AppHandle,
    consumer: String,
    id: uuid::Uuid,
    kind: Kind,
    stop: Stop,
}
impl DeviceAttemptGuard {
    pub(crate) fn begin(
        app: &AppHandle,
        label: &str,
        project: &str,
        id: uuid::Uuid,
        kind: Kind,
    ) -> Result<Self, RuntimeError> {
        Ok(Self {
            app: app.clone(),
            consumer: label.into(),
            id,
            kind,
            stop: app
                .state::<DeviceImportAttempts>()
                .begin(label, project, id, kind)?,
        })
    }
    pub(crate) fn cancelled(&self) -> bool {
        self.stop.requested()
    }
}
impl Drop for DeviceAttemptGuard {
    fn drop(&mut self) {
        self.app
            .state::<DeviceImportAttempts>()
            .attempts
            .lock()
            .unwrap()
            .finish(&self.consumer, self.id, self.kind);
    }
}

/// Resolve the captured copy before reading device bytes.
pub(crate) fn admit_import_route(
    routes: &crate::runtime::remote::RemoteRoutes,
    window: &str,
    project: &str,
    copy_session: Option<u64>,
) -> Result<std::sync::Arc<crate::runtime::remote::RemoteProject>, RuntimeError> {
    svode_client::attachments::selected(routes.window(window), project, copy_session)
}

impl ManagedImportRequest {
    pub(crate) async fn handle(
        self,
        app: &AppHandle,
        label: &str,
        window: &str,
        copy_session: Option<u64>,
        epoch: u64,
    ) -> Result<Value, RuntimeError> {
        use crate::runtime::remote::RemoteRoutes;
        let routes = app.state::<RemoteRoutes>();
        let source_current = || {
            app.state::<svode_runtime::content_source::ContentSourceState>()
                .epoch(label)
                == epoch
        };
        match self {
            Self::Cancel {
                project_path,
                operation_id,
            } => {
                app.state::<DeviceImportAttempts>().cancel(
                    label,
                    &project_path,
                    operation_id,
                    Kind::Import,
                );
                Ok(Value::Null)
            }
            Self::Check {
                project_path,
                key,
                operation_id,
            } => {
                routes
                    .check_import_outcome(app, window, &project_path, key, operation_id)
                    .await
            }
            Self::Start { params } => {
                if !source_current() {
                    return Err(RuntimeError::AddressDenied);
                }
                let route =
                    admit_import_route(&routes, window, &params.project_path, copy_session)?;
                let attempt = DeviceAttemptGuard::begin(
                    app,
                    label,
                    &params.project_path,
                    params.operation_id,
                    Kind::Import,
                )?;
                let source = DeviceImportSource::open(&params.source_path)?;
                // Preserve the original accepted result/key even if the
                // renderer retired this route during publication.
                route
                    .import_attachment(
                        params.space_id,
                        params.content_path,
                        params.file_name,
                        source,
                        params.operation_id,
                        &|| {
                            !source_current()
                                || attempt.cancelled()
                                || !routes.current(window, &route)
                        },
                    )
                    .await
            }
        }
    }
}

/// A clipboard/drop File that has no native path is bounded by the same
/// virtual-file materialization limit as other device intake. Its private
/// staging lifetime is this request, not a retained chat attachment.
#[tauri::command]
pub(crate) async fn attachments_import_virtual_file(
    webview: tauri::Webview,
    request: tauri::ipc::Request<'_>,
) -> Result<Value, RuntimeError> {
    use tauri::ipc::InvokeBody;
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Metadata {
        project_path: String,
        space_id: Option<String>,
        content_path: String,
        file_name: String,
        copy_session: Option<u64>,
        operation_id: uuid::Uuid,
    }
    let encoded = request
        .headers()
        .get("x-svode-import-metadata")
        .and_then(|header| header.to_str().ok())
        .filter(|value| value.len() <= 16 * 1024)
        .ok_or(RuntimeError::AddressDenied)?;
    let encoded = format!("metadata={encoded}");
    let decoded = url::form_urlencoded::parse(encoded.as_bytes())
        .next()
        .ok_or(RuntimeError::AddressDenied)?
        .1;
    let metadata: Metadata =
        serde_json::from_str(&decoded).map_err(|_| RuntimeError::AddressDenied)?;
    let InvokeBody::Raw(bytes) = request.body() else {
        return Err(RuntimeError::AddressDenied);
    };
    let app = webview.app_handle();
    let label = webview.label();
    let window = webview.window();
    let epoch = app
        .state::<svode_runtime::content_source::ContentSourceState>()
        .epoch(label);
    let staged = tempfile::Builder::new()
        .prefix("svode-device-import-")
        .tempdir()
        .map_err(AppError::from)?;
    let file =
        crate::native_file_drop::materialize_drop_bytes(staged.path(), &metadata.file_name, bytes)?;
    let params = ManagedImportInput {
        project_path: metadata.project_path,
        space_id: metadata.space_id,
        content_path: metadata.content_path,
        source_path: file.to_string_lossy().into_owned(),
        file_name: Some(metadata.file_name),
        operation_id: metadata.operation_id,
    };
    Box::pin(ManagedImportRequest::Start { params }.handle(
        app,
        label,
        window.label(),
        metadata.copy_session,
        epoch,
    ))
    .await
}

#[cfg(test)]
mod attempt_tests {
    use super::*;
    #[test]
    fn managed_import_invalidation_reaches_only_matching_runtime_scope() {
        use crate::runtime::RuntimeSignals;
        use std::{path::PathBuf, sync::mpsc};
        use svode_core::attachments::import::ManagedImportDelivery;
        use svode_runtime::signals::SignalScope;
        use tauri::ipc::InvokeResponseBody;
        let signals = RuntimeSignals::default();
        let (send, receive) = mpsc::channel();
        for (label, project, space) in [
            ("matching", "/project", "/project/space"),
            ("other-project", "/other", "/project/space"),
            ("other-space", "/project", "/project/other"),
        ] {
            let send = send.clone();
            signals.subscribe_for_test(
                label,
                SignalScope::Space {
                    project: project.into(),
                    space: space.into(),
                },
                move |response| {
                    let InvokeResponseBody::Json(frame) = response else {
                        panic!("expected JSON runtime signal")
                    };
                    send.send((label, serde_json::from_str::<Value>(&frame).unwrap()))
                        .unwrap();
                    Ok(())
                },
            );
        }
        for signal in
            svode_runtime::attachment_import::managed_import_signals(&ManagedImportDelivery {
                project_path: PathBuf::from("/project"),
                space_path: PathBuf::from("/project/space"),
                owner_paths: vec!["Notes".into()],
                attachment_path: "Notes/photo.png".into(),
                canonical_content_path: "Notes/README.md".into(),
                converted_page: true,
            })
        {
            signals.publish(&signal);
        }
        let delivered = receive.try_iter().collect::<Vec<_>>();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].0, "matching");
        let actual = &delivered[0].1;
        assert_eq!(actual["name"], "attachments:invalidated");
        assert_eq!(actual["payload"]["projectPath"], "/project");
        assert_eq!(actual["payload"]["spacePath"], "/project/space");
        assert_eq!(actual["payload"]["ownerPath"], "Notes");
        assert_eq!(
            actual["payload"]["changes"],
            serde_json::json!([
                {"path":"Notes/photo.png","kind":"binary"},{"path":"Notes/README.md","kind":"page"}
            ])
        );
    }
}
