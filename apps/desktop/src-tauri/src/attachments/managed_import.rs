//! Device half of managed import. The serving runtime, not this IPC adapter,
//! owns destination admission, staging, publication and keyed effects.
use crate::AppError;
use serde::Deserialize;
use serde_json::Value;
use svode_runtime::{
    RuntimeError,
    attachment_import::{AttachmentImportHost, AttachmentImportOperations, DeviceImportSource},
};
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
        key: Option<svode_runtime::channel::OperationKey>,
        operation_id: Option<uuid::Uuid>,
    },
}
// Device attempt cancellation only. Publication/staging remains owned by the
// host registry; this state records no results, destination paths or host tokens.
#[derive(Default)]
pub(crate) struct DeviceImportAttempts(
    std::sync::Mutex<std::collections::HashMap<(String, bool, uuid::Uuid), DeviceAttempt>>,
);
struct DeviceAttempt {
    project: String,
    flag: tokio::sync::watch::Sender<bool>,
    started: bool,
    created: std::time::Instant,
}
impl DeviceImportAttempts {
    fn begin(
        &self,
        consumer: &str,
        project: &str,
        id: uuid::Uuid,
    ) -> Result<tokio::sync::watch::Receiver<bool>, RuntimeError> {
        self.begin_transfer(consumer, project, id, false)
    }
    fn begin_transfer(
        &self,
        consumer: &str,
        project: &str,
        id: uuid::Uuid,
        chat: bool,
    ) -> Result<tokio::sync::watch::Receiver<bool>, RuntimeError> {
        let mut attempts = self.0.lock().unwrap();
        attempts.retain(|_, entry| {
            entry.started || entry.created.elapsed() < std::time::Duration::from_secs(60)
        });
        let key = (consumer.to_owned(), chat, id);
        if let Some(entry) = attempts.remove(&key) {
            if entry.started || entry.project != project {
                attempts.insert(key, entry);
                return Err(RuntimeError::AddressDenied);
            }
            return Err(svode_runtime::attachment_import::cancelled_error());
        }
        if attempts
            .keys()
            .filter(|(label, _, _)| label == consumer)
            .count()
            >= 32
        {
            return Err(RuntimeError::TransportBusy);
        }
        let (flag, receiver) = tokio::sync::watch::channel(false);
        attempts.insert(
            key,
            DeviceAttempt {
                project: project.into(),
                flag,
                started: true,
                created: std::time::Instant::now(),
            },
        );
        Ok(receiver)
    }
    fn cancel(&self, consumer: &str, project: &str, id: uuid::Uuid) {
        self.cancel_transfer(consumer, project, id, false);
    }
    pub(crate) fn cancel_chat(&self, consumer: &str, project: &str, id: uuid::Uuid) {
        self.cancel_transfer(consumer, project, id, true);
    }
    fn cancel_transfer(&self, consumer: &str, project: &str, id: uuid::Uuid, chat: bool) {
        let mut attempts = self.0.lock().unwrap();
        attempts.retain(|_, entry| {
            entry.started || entry.created.elapsed() < std::time::Duration::from_secs(60)
        });
        let key = (consumer.to_owned(), chat, id);
        if let Some(entry) = attempts.get(&key) {
            if entry.project == project {
                entry.flag.send_replace(true);
            }
        } else if attempts
            .keys()
            .filter(|(label, _, _)| label == consumer)
            .count()
            < 32
        {
            // A cancel dispatched immediately after the raw IPC can reach the
            // executor first. Bound these short-lived pre-start cancellations.
            attempts.insert(
                key,
                DeviceAttempt {
                    project: project.into(),
                    flag: tokio::sync::watch::channel(true).0,
                    started: false,
                    created: std::time::Instant::now(),
                },
            );
        }
    }
    fn release_consumer(&self, consumer: &str) {
        self.0.lock().unwrap().retain(|(label, _, _), entry| {
            if label != consumer {
                return true;
            }
            entry.flag.send_replace(true);
            entry.started
        });
    }
    #[cfg(test)]
    fn finish(&self, consumer: &str, id: uuid::Uuid) {
        self.finish_transfer(consumer, id, false);
    }
    fn finish_transfer(&self, consumer: &str, id: uuid::Uuid, chat: bool) {
        self.0.lock().unwrap().remove(&(consumer.into(), chat, id));
    }
}
pub(crate) fn release_consumer(app: &AppHandle, consumer: &str) {
    if !app
        .state::<crate::runtime::remote::RemoteRoutes>()
        .is_client_only()
    {
        app.state::<svode_runtime::attachment_import::AttachmentImports>()
            .release_consumer(consumer);
    }
    app.state::<DeviceImportAttempts>()
        .release_consumer(consumer);
}
pub(crate) struct DeviceAttemptGuard {
    app: AppHandle,
    consumer: String,
    id: uuid::Uuid,
    chat: bool,
    flag: tokio::sync::watch::Receiver<bool>,
}
impl DeviceAttemptGuard {
    pub(crate) fn begin_chat(
        app: &AppHandle,
        label: &str,
        project: &str,
        id: uuid::Uuid,
    ) -> Result<Self, RuntimeError> {
        Ok(Self {
            app: app.clone(),
            consumer: label.into(),
            id,
            chat: true,
            flag: app
                .state::<DeviceImportAttempts>()
                .begin_transfer(label, project, id, true)?,
        })
    }
    pub(crate) fn cancelled(&self) -> bool {
        *self.flag.borrow()
    }
    async fn wait(&self) {
        let mut receiver = self.flag.clone();
        let _ = receiver.wait_for(|cancelled| *cancelled).await;
    }
}
impl Drop for DeviceAttemptGuard {
    fn drop(&mut self) {
        self.app.state::<DeviceImportAttempts>().finish_transfer(
            &self.consumer,
            self.id,
            self.chat,
        );
    }
}
struct NativeStageGuard {
    app: AppHandle,
    label: String,
    project: std::path::PathBuf,
    token: String,
}
impl NativeStageGuard {
    fn cancel(&self) {
        self.app
            .state::<svode_runtime::attachment_import::AttachmentImports>()
            .cancel(&self.label, &self.project, &self.token);
    }
}
impl Drop for NativeStageGuard {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Resolve the captured copy before reading device bytes. None is only the
/// existing compatibility writer, never a missing prepared client route.
pub(crate) fn admit_import_route(
    routes: &crate::runtime::remote::RemoteRoutes,
    window: &str,
    project: &str,
    copy_session: Option<u64>,
) -> Result<Option<std::sync::Arc<crate::runtime::remote::RemoteProject>>, RuntimeError> {
    if let Some(route) = routes.window(window) {
        if route.root_key() != project || route.copy_session() != copy_session {
            return Err(RuntimeError::AddressDenied);
        }
        return Ok(Some(route));
    }
    if routes.is_client_only() {
        return Err(RuntimeError::RuntimeUnavailable);
    }
    if copy_session.is_some() || crate::runtime::copy_address::is_remote_key(project) {
        return Err(RuntimeError::AddressDenied);
    }
    Ok(None)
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
        use crate::runtime::{LocalRuntime, identity::EmbeddedHost, remote::RemoteRoutes};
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
                app.state::<DeviceImportAttempts>()
                    .cancel(label, &project_path, operation_id);
                Ok(Value::Null)
            }
            Self::Check {
                project_path,
                key,
                operation_id,
            } => {
                routes
                    .check_import_outcome(app, label, window, &project_path, key, operation_id)
                    .await
            }
            Self::Start { params } => {
                if !source_current() {
                    return Err(RuntimeError::AddressDenied);
                }
                let route =
                    admit_import_route(&routes, window, &params.project_path, copy_session)?;
                let attempt = DeviceAttemptGuard {
                    app: app.clone(),
                    consumer: label.into(),
                    id: params.operation_id,
                    chat: false,
                    flag: app.state::<DeviceImportAttempts>().begin(
                        label,
                        &params.project_path,
                        params.operation_id,
                    )?,
                };
                if let Some(route) = route {
                    let source = DeviceImportSource::open(&params.source_path)?;
                    // Preserve the original accepted result/key even if the
                    // renderer retired this route during publication.
                    return route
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
                        .await;
                }
                let host = app.state::<EmbeddedHost>().get().await?.clone();
                let local = LocalRuntime::for_import(app, &host, label, window, epoch);
                let project = std::fs::canonicalize(&params.project_path)
                    .map_err(|_| RuntimeError::AddressDenied)?;
                if !local.admits_import_project(&project) {
                    return Err(RuntimeError::AddressDenied);
                }
                let source = DeviceImportSource::open(&params.source_path)?;
                let name = params.file_name.unwrap_or_else(|| source.info.name.clone());
                let prepared = local
                    .attachments_import_prepare(
                        params.project_path.clone(),
                        params.space_id.clone(),
                        params.content_path.clone(),
                        name,
                        source.info.size_bytes,
                    )
                    .await?;
                let token = prepared.upload_token;
                let staged = NativeStageGuard {
                    app: app.clone(),
                    label: label.into(),
                    project: project.clone(),
                    token: token.clone(),
                };
                let received = tokio::select! {
                    received=local.attachment_imports().receive_native(label,&project,&token,source)=>received,
                    _=attempt.wait()=>Err(svode_runtime::attachment_import::cancelled_error()),
                };
                received?;
                if attempt.cancelled() {
                    return Err(svode_runtime::attachment_import::cancelled_error());
                }
                if !local.admits_import_project(&project) {
                    local.attachment_imports().cancel(label, &project, &token);
                    return Err(RuntimeError::AddressDenied);
                }
                // The accepted local job and its result belong to the same
                // instance outcome owner as the byte channel. The original
                // window can disappear without abandoning the transaction.
                let project_id = app
                    .state::<crate::app_windows::AppWindowState>()
                    .bound_project_id(window)
                    .ok_or(RuntimeError::AddressDenied)?;
                let address = host.local_project_address(project_id);
                let entry = host
                    .resolve_project(&address)
                    .map_err(|_| RuntimeError::AddressDenied)?;
                if !std::fs::canonicalize(&entry.path).is_ok_and(|path| path == project) {
                    return Err(RuntimeError::AddressDenied);
                }
                let work = host.request_version_work(
                    local.import_git(),
                    &host.embedded_connection(),
                    svode_runtime::Kind::Create,
                )?;
                let key = host.embedded_import_key(params.operation_id);
                let fingerprint=serde_json::json!({
                    "spaceId":params.space_id,"contentPath":params.content_path,"uploadToken":token,"consumer":label,
                }).as_object().unwrap().clone();
                let job_app = app.clone();
                let job_host = host.clone();
                let job_label = label.to_owned();
                let job_window = window.to_owned();
                let job_token = token.clone();
                let job_project = project.clone();
                let outcome =
                    host.retain_embedded_import(address, label, key, fingerprint, async move {
                        let local = LocalRuntime::for_import(
                            &job_app,
                            &job_host,
                            &job_label,
                            &job_window,
                            epoch,
                        );
                        let result = async {
                            let placement =
                                job_app.state::<crate::project_runtime::ProjectRuntimeState>();
                            let _project = placement
                                .runtime()
                                .guard_open_project_mutation(&job_project)
                                .await
                                .ok_or(RuntimeError::AddressDenied)?;
                            if !local.admits_import_project(&job_project) {
                                return Err(RuntimeError::AddressDenied);
                            }
                            let result = svode_runtime::identity::scope_version_work(
                                work,
                                local.attachments_import_file(
                                    params.project_path,
                                    params.space_id,
                                    params.content_path,
                                    job_token.clone(),
                                ),
                            )
                            .await?;
                            serde_json::to_value(result).map_err(|error| {
                                RuntimeError::ResponseEncoding {
                                    message: error.to_string(),
                                }
                            })
                        }
                        .await;
                        local
                            .attachment_imports()
                            .cancel(&job_label, &job_project, &job_token);
                        result
                    });
                tokio::pin!(outcome);
                tokio::select! {
                    result=&mut outcome=>result,
                    _=attempt.wait()=>{
                        staged.cancel();
                        outcome.await
                    }
                }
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

    #[test]
    fn cancel_is_exact_and_can_precede_start() {
        let state = DeviceImportAttempts::default();
        let id = uuid::Uuid::new_v4();
        let active = state.begin("window-a", "a", id).unwrap();
        state.cancel("window-b", "a", id);
        state.cancel("window-a", "b", id);
        assert!(!*active.borrow());
        state.cancel("window-a", "a", id);
        assert!(*active.borrow());
        state.finish("window-a", id);
        let early = uuid::Uuid::new_v4();
        state.cancel("window-a", "a", early);
        assert!(state.begin("window-a", "a", early).is_err());
        assert!(state.begin("window-b", "a", early).is_ok());
    }
}
