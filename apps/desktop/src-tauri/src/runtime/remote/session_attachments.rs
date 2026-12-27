//! Send-time device delivery. The client owns prompt preparation and custody.
//! Only the adapter opens paths or binds the source to a window or lease.
use super::{
    RemoteProject, RemoteRoutes, channel_error,
    import::{DeviceTransfer, source},
};
use crate::attachments::managed_import::{DeviceAttemptGuard, DeviceImportAttempts};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use svode_client::attachments::{
    self, Readback,
    attempts::Kind,
    chat::{self, Reply},
};
use svode_protocol::RuntimeError;
use svode_runtime::{
    attachment_import::DeviceImportSource, channel::ChannelClient, stream::Stream,
};
use tauri::{AppHandle, Manager};
use uuid::Uuid;

pub(super) type DeviceIntent = chat::DeviceIntent<svode_runtime::agent_sessions::queue::Mode>;

#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum DeviceChatRequest {
    #[serde(rename = "send_chat_attachments")]
    Send {
        project_path: String,
        attempt: Uuid,
        intent: DeviceIntent,
        #[serde(default)]
        lease: Option<Uuid>,
        #[serde(default)]
        expected_participant: Option<Uuid>,
    },
    #[serde(rename = "cancel_chat_attachments")]
    Cancel { project_path: String, attempt: Uuid },
    #[serde(rename = "check_chat_attachments")]
    Check {
        project_path: String,
        attempt: Uuid,
        #[serde(default)]
        lease: Option<Uuid>,
        #[serde(default)]
        expected_participant: Option<Uuid>,
    },
}
impl DeviceChatRequest {
    pub(in crate::runtime) async fn handle(
        self,
        app: &AppHandle,
        label: &str,
        window: &str,
        copy_session: Option<u64>,
        epoch: u64,
        stream: Option<Stream>,
    ) -> Result<Value, RuntimeError> {
        let routes = app.state::<RemoteRoutes>();
        let route = routes.window(window);
        match self {
            Self::Cancel {
                project_path,
                attempt,
            } => {
                app.state::<DeviceImportAttempts>().cancel(
                    label,
                    &project_path,
                    attempt,
                    Kind::Chat,
                );
                Ok(Value::Null)
            }
            Self::Check {
                project_path,
                attempt,
                lease,
                expected_participant,
            } => {
                if let Some(id) = lease {
                    let route = routes
                        .linked
                        .admitted_remote(app, window, id, &project_path, expected_participant)
                        .await
                        .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                    return route.check_chat_send(attempt).await;
                }

                match attachments::readback(
                    route,
                    &project_path,
                    crate::runtime::copy_address::is_remote_key(&project_path),
                    Kind::Chat,
                )? {
                    Readback::Open(route) => return route.check_chat_send(attempt).await,
                    Readback::Registered => return Err(RuntimeError::OperationOutcomeUnknown),
                    Readback::Saved => {}
                }
                app.state::<crate::ssh::catalog::MachineCatalog>()
                    .saved_project(&project_path)
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                let route = super::linked_sessions::saved_remote_route(app, &project_path)
                    .await
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                let result = route.check_chat_send(attempt).await;
                route.close();
                result
            }
            Self::Send {
                project_path,
                attempt,
                intent,
                lease,
                expected_participant,
            } => {
                let current = || {
                    app.state::<svode_runtime::content_source::ContentSourceState>()
                        .epoch(label)
                        == epoch
                };
                let route = if let Some(id) = lease {
                    routes
                        .linked
                        .admitted_remote(app, window, id, &project_path, expected_participant)
                        .await?
                } else {
                    attachments::selected(route, &project_path, copy_session)
                        .map_err(|_| RuntimeError::AddressDenied)?
                };
                if !route.uses_connection_recovery() || !current() {
                    return Err(RuntimeError::AddressDenied);
                }
                let guard =
                    DeviceAttemptGuard::begin(app, label, &project_path, attempt, Kind::Chat)?;
                route
                    .send_chat_attachments(attempt, intent, stream.as_ref(), &|| {
                        guard.cancelled()
                            || !current()
                            || match lease {
                                Some(id) => !routes.linked.remote_current(app, window, id, &route),
                                None => !routes.current(window, &route),
                            }
                    })
                    .await
            }
        }
    }
}
impl RemoteProject {
    pub(super) async fn send_chat_attachments(
        &self,
        attempt: Uuid,
        intent: DeviceIntent,
        stream: Option<&Stream>,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Value, RuntimeError> {
        if stop() {
            return Ok(chat::cancelled());
        }
        let client = self.connect().await?;
        let (admission, hold) = {
            let state = self.state.lock().await;
            self.require_client(&state, &client)?;
            (
                attachments::admit(&state.session, self, client.hello(), Kind::Chat)?,
                intent.hold(&state.session.agents)?,
            )
        };
        let transfer = DeviceTransfer {
            admission,
            project: self,
            client: &client,
            stop,
            stream,
        };
        let reply = Box::pin(intent.run(
            attempt,
            hold,
            self.agent_addresses(&client).projection(),
            &transfer,
            |path| {
                if svode_core::system_path::is_network_path(path) {
                    return Err(RuntimeError::AddressDenied);
                }
                DeviceImportSource::open(path).map(source)
            },
            |path| self.relative_prompt_file(path),
            |total| {
                if let Some(stream) = stream {
                    stream.send(json!({"phase":"sending","sentBytes":total,"totalBytes":total}));
                }
            },
        ))
        .await?;
        match reply {
            Reply::Check => self.check_chat_send(attempt).await,
            Reply::Complete(value) => self.attachment_reply(&client, value).await,
        }
    }

    async fn attachment_reply(
        &self,
        client: &Arc<ChannelClient>,
        value: Value,
    ) -> Result<Value, RuntimeError> {
        let mut state = self.state.lock().await;
        let agents = self
            .require_client(&state, client)
            .is_ok()
            .then_some(&mut state.session.agents);
        chat::outcome(&self.agent_addresses(client).projection(), agents, value)
    }

    pub(super) async fn check_chat_send(&self, attempt: Uuid) -> Result<Value, RuntimeError> {
        let client = self.connect().await?;
        let call = chat::check(client.hello(), attempt)?;
        let value = client
            .call(attachments::address(self), call.operation, call.params)
            .await
            .map_err(channel_error)?;
        self.attachment_reply(&client, value).await
    }
}
