//! Device-to-host managed import. Only the selected native file's bytes and
//! portable metadata cross the authenticated channel; the host chooses the
//! destination and publication policy.
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_runtime::{
    Capability, RuntimeError,
    attachment_import::DeviceImportSource,
    channel::{ChannelClient, ChannelError, RequestAddress},
};

use super::{RemoteProject, RemoteRoutes, channel_error};

// Cleanup follows the exact issuing channel and token even if the native
// waiter is dropped between successful staging and publication admission.
struct RemoteStagedImport {
    client: Arc<ChannelClient>,
    target: RequestAddress,
    token: String,
    armed: bool,
}
impl RemoteStagedImport {
    async fn cancel(&mut self) {
        if self.armed {
            cancel_staged(&self.client, self.target.clone(), &self.token).await;
            self.armed = false;
        }
    }
}
impl Drop for RemoteStagedImport {
    fn drop(&mut self) {
        if self.armed {
            let (client, target, token) =
                (self.client.clone(), self.target.clone(), self.token.clone());
            tauri::async_runtime::spawn(async move {
                cancel_staged(&client, target, &token).await;
            });
        }
    }
}
async fn cancel_staged(client: &ChannelClient, target: RequestAddress, token: &str) {
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        client.call(
            target,
            "attachments_import_cancel",
            object(json!({"uploadToken":token})),
        ),
    )
    .await;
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
        let client = self.connect(None).await?;
        if !client
            .hello()
            .capabilities
            .contains(&Capability::AttachmentImport)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        self.require_client(&*self.state.lock().await, &client)?;
        if cancelled() {
            return Err(svode_runtime::attachment_import::cancelled_error());
        }
        let mut space = json!(space_id);
        if self.is_external() {
            self.un_scope_space_id(&mut space)?;
        }
        let content_path = svode_core::git::path::normalize_repo_relative(
            &content_path,
            svode_core::git::path::RootMode::Reject,
        )
        .map_err(|_| RuntimeError::AddressDenied)?;
        let file_name = file_name.unwrap_or_else(|| source.info.name.clone());
        let length = source.info.size_bytes;
        let target = self.project_target();
        let prepared=client.call(target.clone(),"attachments_import_prepare",object(json!({
            "spaceId":space,"contentPath":content_path,"fileName":file_name,"sizeBytes":length,
        }))).await.map_err(channel_error)?;
        let token = prepared["uploadToken"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?
            .to_owned();
        let mut staged = RemoteStagedImport {
            client: client.clone(),
            target: target.clone(),
            token: token.clone(),
            armed: true,
        };
        if cancelled() {
            staged.cancel().await;
            return Err(svode_runtime::attachment_import::cancelled_error());
        }
        let mut reader = source.reader();
        let transfer = client
            .upload_bytes(
                target.clone(),
                Capability::AttachmentImport,
                token.clone(),
                &mut reader,
                length,
                wait_cancel(cancelled),
            )
            .await;
        if let Err(error) = transfer {
            staged.cancel().await;
            if cancelled() {
                return Err(svode_runtime::attachment_import::cancelled_error());
            }
            return Err(channel_error(error));
        }
        if cancelled() {
            staged.cancel().await;
            return Err(svode_runtime::attachment_import::cancelled_error());
        }
        if !reader.source_valid()
            || self
                .require_client(&*self.state.lock().await, &client)
                .is_err()
        {
            staged.cancel().await;
            return Err(RuntimeError::AddressDenied);
        }
        // The operation key belongs to the publication of this exact staged
        // object. A lost reply only queries this key, never resends bytes.
        let key = svode_runtime::channel::OperationKey {
            instance_id: client.hello().instance_id,
            key: operation_id,
        };
        let publish = client.call_keyed(
            target.clone(),
            "attachments_import_file",
            object(json!({
                "spaceId":space,"contentPath":content_path,"uploadToken":token,
            })),
            key,
        );
        tokio::pin!(publish);
        let result = tokio::select! {
            result=&mut publish=>result,
            _=wait_cancel(cancelled)=>{
                staged.cancel().await;
                publish.await
            }
        };
        match result {
            Ok(value) => {
                staged.armed = false;
                Ok(value)
            }
            Err(ChannelError::Operation(error)) => {
                staged.cancel().await;
                Err(error)
            }
            Err(_) => {
                staged.cancel().await;
                match self
                    .recover_key(target, "attachments_import_file", key)
                    .await
                {
                    Ok(value) => Ok(value),
                    Err(RuntimeError::OperationOutcomeUnknown) => {
                        Err(RuntimeError::CreationOutcomeUnknown { key })
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    pub(crate) async fn check_attachment_import(
        &self,
        key: Option<svode_runtime::channel::OperationKey>,
        operation_id: Option<uuid::Uuid>,
    ) -> Result<Value, RuntimeError> {
        let key = match (key, operation_id) {
            (Some(key), None) => key,
            (None, Some(id)) => {
                let client = self.connect(None).await?;
                svode_runtime::channel::OperationKey {
                    instance_id: client.hello().instance_id,
                    key: id,
                }
            }
            _ => return Err(RuntimeError::AddressDenied),
        };
        self.recover_key(self.project_target(), "attachments_import_file", key)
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
        consumer: &str,
        window: &str,
        project_path: &str,
        key: Option<svode_runtime::channel::OperationKey>,
        operation_id: Option<uuid::Uuid>,
    ) -> Result<Value, RuntimeError> {
        use tauri::Manager;
        if !crate::runtime::copy_address::is_remote_key(project_path) && self.is_client_only() {
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            {
                if let Some(route) = self
                    .window(window)
                    .filter(|route| route.is_prepared_local() && route.root_key() == project_path)
                {
                    return route.check_attachment_import(key, operation_id).await;
                }
                return self
                    .check_detached_local_import(project_path, key, operation_id)
                    .await;
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        if !crate::runtime::copy_address::is_remote_key(project_path) {
            let embedded = app.state::<crate::runtime::identity::EmbeddedHost>();
            let host = embedded.get().await?;
            if key.is_none_or(|key| key.instance_id == host.identity().instance_id) {
                let project =
                    std::fs::canonicalize(project_path).map_err(|_| RuntimeError::AddressDenied)?;
                let registry = host.projects().map_err(|_| RuntimeError::AddressDenied)?;
                let mut entries = registry.spaces.iter().filter(|entry| {
                    std::fs::canonicalize(&entry.path).is_ok_and(|path| path == project)
                });
                let entry = entries
                    .next()
                    .filter(|_| entries.next().is_none())
                    .ok_or(RuntimeError::AddressDenied)?;
                let embedded_key = match (key, operation_id) {
                    (Some(key), None) => key,
                    (None, Some(id)) => host.embedded_import_key(id),
                    _ => return Err(RuntimeError::AddressDenied),
                };
                let result = host
                    .check_embedded_import(
                        host.local_project_address(entry.id.clone()),
                        consumer,
                        embedded_key,
                    )
                    .await;
                // A complete key names exactly its original instance. An
                // IPC-loss UUID without a returned instance can only read
                // outcomes of the same registered local project.
                if key.is_some() || !matches!(result, Err(RuntimeError::OperationOutcomeUnknown)) {
                    return result;
                }
            }
            if let Some(route) = self
                .window(window)
                .filter(|route| route.root_key() == project_path)
            {
                return route.check_attachment_import(key, operation_id).await;
            }
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        if let Some(route) = self
            .window(window)
            .filter(|route| route.root_key() == project_path)
        {
            return route.check_attachment_import(key, operation_id).await;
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

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

async fn wait_cancel(cancelled: &(dyn Fn() -> bool + Sync)) {
    loop {
        if cancelled() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}
