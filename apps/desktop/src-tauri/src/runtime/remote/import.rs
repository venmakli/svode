//! Device file evidence, channel I/O and resumption of an in-flight call
//! after an explicit cancellation request.
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use super::{RemoteProject, RemoteRoutes, channel_error};
use serde_json::{Value, json};
use svode_client::attachments::{
    self, Call, Cancel, Failure, Import, ImportCheck, Readback, Source, Transfer, Upload,
    attempts::Kind, chat,
};
use svode_protocol::{OperationKey, RequestAddress, RuntimeError};
use svode_runtime::{
    attachment_import::{DeviceImportReader, DeviceImportSource},
    channel::{ChannelClient, ChannelError},
    stream::Stream,
};
use tokio::io::{AsyncRead, ReadBuf};

pub(super) struct Reader(DeviceImportReader);
impl chat::File for Reader {
    fn current(&self) -> bool {
        self.0.source_current()
    }
    fn complete(&self) -> bool {
        self.0.source_valid()
    }
}

pub(super) fn source(file: DeviceImportSource) -> Source<Reader> {
    Source {
        name: file.info.name.clone(),
        length: file.info.size_bytes,
        reader: Reader(file.reader()),
    }
}

pub(super) struct DeviceTransfer<'a> {
    pub admission: svode_client::session::Delivery,
    pub project: &'a RemoteProject,
    pub client: &'a Arc<ChannelClient>,
    pub stop: &'a (dyn Fn() -> bool + Sync),
    pub stream: Option<&'a Stream>,
}

struct ProgressReader<'a> {
    reader: &'a mut DeviceImportReader,
    stream: Option<&'a Stream>,
    sent: u64,
    total: u64,
}
impl AsyncRead for ProgressReader<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut *self.reader).poll_read(cx, buffer);
        if matches!(result, Poll::Ready(Ok(()))) {
            self.sent += (buffer.filled().len() - before) as u64;
            if let Some(stream) = self.stream {
                stream.send(
                    json!({"phase":"uploading","sentBytes":self.sent,"totalBytes":self.total}),
                );
            }
        }
        result
    }
}

async fn cancel_staged(client: &ChannelClient, target: RequestAddress, cancel: Cancel) -> bool {
    let call = cancel.call();
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            client.call(target, call.operation, call.params)
        )
        .await,
        Ok(Ok(_))
    )
}

impl Transfer for DeviceTransfer<'_> {
    type Reader = Reader;
    fn stopped(&self) -> bool {
        (self.stop)()
    }
    async fn current(&self) -> bool {
        let state = self.project.state.lock().await;
        self.project.require_client(&state, self.client).is_ok()
            && state
                .session
                .deliver(self.admission.clone(), Ok(()))
                .is_ok()
    }
    async fn call(
        &self,
        call: Call,
        key: Option<OperationKey>,
        on_stop: Option<&mut attachments::Stage<'_, Self>>,
    ) -> Result<Value, Failure> {
        let target = attachments::address(self.project);
        let result = if let Some(key) = key {
            let send = self
                .client
                .call_keyed(target, call.operation, call.params, key);
            tokio::pin!(send);
            if let Some(cancel) = on_stop {
                tokio::select! {
                    result = &mut send => result,
                    _ = wait_cancel(self.stop,self.stream.is_some()) => {
                        cancel.cancel().await;
                        send.await
                    }
                }
            } else {
                send.await
            }
        } else {
            self.client.call(target, call.operation, call.params).await
        };
        result.map_err(|error| match error {
            ChannelError::Operation(error) => Failure::Rejected(error),
            ChannelError::Closed | ChannelError::UnexpectedReply => Failure::Interrupted,
            error => Failure::Transport(channel_error(error)),
        })
    }
    async fn upload(
        &self,
        source: &mut Source<Reader>,
        upload: Upload,
    ) -> Result<(), RuntimeError> {
        self.client
            .upload_bytes(
                attachments::address(self.project),
                upload.capability,
                upload.token,
                ProgressReader {
                    reader: &mut source.reader.0,
                    stream: self.stream,
                    sent: upload.offset,
                    total: upload.total,
                },
                source.length,
                wait_cancel(self.stop, self.stream.is_some()),
            )
            .await
            .map_err(channel_error)
    }
    async fn cancel(&self, cancel: Cancel) -> bool {
        cancel_staged(self.client, attachments::address(self.project), cancel).await
    }
    fn release(&self, cancel: Cancel) {
        let client = self.client.clone();
        let target = attachments::address(self.project);
        tauri::async_runtime::spawn(async move {
            cancel_staged(&client, target, cancel).await;
        });
    }
    async fn recover(
        &self,
        operation: &'static str,
        key: OperationKey,
    ) -> Result<Value, RuntimeError> {
        self.project
            .recover_key(attachments::address(self.project), operation, key)
            .await
    }
}

impl RemoteProject {
    pub(crate) async fn import_attachment(
        &self,
        space_id: Option<String>,
        content_path: String,
        file_name: Option<String>,
        source: DeviceImportSource,
        operation_id: uuid::Uuid,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Value, RuntimeError> {
        let client = self.connect().await?;

        let admission = {
            let state = self.state.lock().await;
            self.require_client(&state, &client)?;
            attachments::admit(&state.session, self, client.hello(), Kind::Import)?
        };
        let transfer = DeviceTransfer {
            admission,
            project: self,
            client: &client,
            stop: cancelled,
            stream: None,
        };
        let import = Import {
            space_id,
            content_path,
            file_name,
            attempt: operation_id,
        };
        Box::pin(import.run(
            svode_client::project::Project(self),
            client.hello(),
            &transfer,
            self::source(source),
            |reader| reader.0.source_valid(),
            |path| {
                svode_core::git::path::normalize_repo_relative(
                    path,
                    svode_core::git::path::RootMode::Reject,
                )
                .map_err(|_| RuntimeError::AddressDenied)
            },
            svode_runtime::attachment_import::cancelled_error,
        ))
        .await
    }

    pub(crate) async fn check_attachment_import(
        &self,
        key: Option<svode_protocol::OperationKey>,
        operation_id: Option<uuid::Uuid>,
    ) -> Result<Value, RuntimeError> {
        let key = match ImportCheck::capture(key, operation_id)? {
            ImportCheck::Issued(key) => key,
            attempt => attempt.admit(self.connect().await?.hello())?,
        };
        self.recover_key(attachments::address(self), attachments::IMPORT, key)
            .await
    }
}
impl RemoteRoutes {
    /// A known publication is recoverable by its key even after the window
    /// retired the original opening. This is an exact saved-copy read, never a
    /// retry on the currently visible project.
    pub(crate) async fn check_import_outcome(
        &self,
        app: &tauri::AppHandle,
        window: &str,
        project_path: &str,
        key: Option<svode_protocol::OperationKey>,
        operation_id: Option<uuid::Uuid>,
    ) -> Result<Value, RuntimeError> {
        use tauri::Manager;

        match attachments::readback(
            self.window(window),
            project_path,
            crate::runtime::copy_address::is_remote_key(project_path),
            Kind::Import,
        )? {
            Readback::Open(route) => return route.check_attachment_import(key, operation_id).await,
            Readback::Registered => {
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                return self
                    .check_detached_local_import(project_path, key, operation_id)
                    .await;
                #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
                return Err(RuntimeError::OperationOutcomeUnknown);
            }
            Readback::Saved => {}
        }
        app.state::<crate::ssh::catalog::MachineCatalog>()
            .saved_project(project_path)
            .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
        let route = self.passive_project_copy(project_path)?;
        let result = route.check_attachment_import(key, operation_id).await;
        route.close();
        result
    }
}

async fn wait_cancel(stop: &(dyn Fn() -> bool + Sync), with_progress: bool) {
    while !stop() {
        tokio::time::sleep(Duration::from_millis(if with_progress { 20 } else { 40 })).await;
    }
}
