//! Send-time device delivery. Paths are opened only on this device; the
//! authenticated host receives portable prompt parts and bounded R2 uploads.
use std::{
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use serde::Deserialize;
use serde_json::{Value, json};
use svode_protocol::{Capability, OperationKey, RequestAddress, RuntimeError};
use svode_runtime::{
    attachment_import::{DeviceImportReader, DeviceImportSource},
    channel::{ChannelClient, ChannelError},
    stream::Stream,
};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncRead, ReadBuf};
use uuid::Uuid;

use super::{RemoteProject, RemoteRoutes, channel_error};
use crate::attachments::managed_import::{DeviceAttemptGuard, DeviceImportAttempts};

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
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DeviceIntent {
    target: DeviceTarget,
    parts: Vec<DevicePart>,
    settings: Vec<Value>,
    hold: Option<u64>,
    mark: Option<Value>,
    queue: Option<DeviceQueue>,
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum DeviceQueue {
    Enqueue {
        expected_turn: String,
    },
    Save {
        expected_turn: Option<String>,
        row: Uuid,
        version: u64,
    },
    Send {
        expected_turn: String,
        mode: svode_runtime::agent_sessions::queue::Mode,
    },
}

impl DeviceQueue {
    fn request(self, attempt: Uuid, parts: Vec<Value>, mark: Option<Value>) -> Value {
        let message = json!({"attempt":attempt,"parts":parts,"mark":mark});
        let (expected, action) = match self {
            Self::Enqueue { expected_turn } => (
                Some(expected_turn),
                json!({"kind":"enqueue","message":message}),
            ),
            Self::Save {
                expected_turn,
                row,
                version,
            } => (
                expected_turn,
                json!({"kind":"save","message":message,"row":row,"version":version}),
            ),
            Self::Send {
                expected_turn,
                mode,
            } => (
                Some(expected_turn),
                json!({"kind":"send","mode":mode,"source":{"kind":"draft","message":message}}),
            ),
        };
        json!({"operation":attempt,"expectedTurn":expected,"action":action})
    }
}
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum DeviceTarget {
    New { agent: String, cwd: String },
    Existing { session: Value },
}
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum DevicePart {
    Text { text: String },
    Host { path: String, name: String },
    Device { path: String, name: String },
}
fn object(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().unwrap().clone()
}
fn not_sent(reason: &str) -> Value {
    json!({"status":"not_sent", "reason":reason})
}
fn unknown() -> Value {
    json!({"status":"unknown"})
}
async fn cancelled(flag: &(dyn Fn() -> bool + Sync)) {
    while !flag() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
struct Staged {
    client: Arc<ChannelClient>,
    target: RequestAddress,
    attempt: Uuid,
    armed: bool,
}
impl Staged {
    async fn cancel(&mut self) {
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            self.client.call(
                self.target.clone(),
                "session_attachments_cancel",
                object(json!({"attempt": self.attempt})),
            ),
        )
        .await;
        if matches!(result, Ok(Ok(_))) {
            self.armed = false;
        }
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        if self.armed {
            let mut stage = Self {
                client: self.client.clone(),
                target: self.target.clone(),
                attempt: self.attempt,
                armed: false,
            };
            tauri::async_runtime::spawn(async move {
                stage.cancel().await;
            });
        }
    }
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
                app.state::<DeviceImportAttempts>()
                    .cancel_chat(label, &project_path, attempt);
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
                if let Some(route) = route.filter(|route| route.root_key() == project_path) {
                    return route.check_chat_send(attempt).await;
                }
                // A detached local path isn't stable original project
                // evidence: Check may establish a negative attempt fence.
                // Keep that outcome unknown instead of binding another copy.
                if !crate::runtime::copy_address::is_remote_key(&project_path) {
                    return Err(RuntimeError::OperationOutcomeUnknown);
                }
                // The exact saved remote copy is read-only recovery, never
                // a new send or startup. No embedded host is needed for the
                // prepared client's already-known passive copy connector.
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
                    route
                        .filter(|route| {
                            route.uses_connection_recovery()
                                && route.root_key() == project_path
                                && route.copy_session() == copy_session
                                && current()
                        })
                        .ok_or(RuntimeError::AddressDenied)?
                };
                if !route.uses_connection_recovery() || !current() {
                    return Err(RuntimeError::AddressDenied);
                }
                let guard = DeviceAttemptGuard::begin_chat(app, label, &project_path, attempt)?;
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
            return Ok(not_sent("attachment_cancelled"));
        }
        let client = self.connect().await?;
        if !client
            .hello()
            .capabilities
            .contains(&Capability::SessionAttachments)
        {
            return Err(if self.is_external() {
                RuntimeError::RemoteCapabilityUnavailable { update_host: true }
            } else {
                RuntimeError::CapabilityUnavailable
            });
        }
        self.require_client(&*self.state.lock().await, &client)?;
        let target = match intent.target {
            DeviceTarget::New { agent, cwd } => {
                let RequestAddress::Space { space_id, .. } = self.space_target(Path::new(&cwd))?
                else {
                    return Err(RuntimeError::AddressDenied);
                };
                json!({"kind":"new", "agent":agent, "spaceId":space_id})
            }
            DeviceTarget::Existing { mut session } => {
                self.agent_addresses(&client)
                    .projection()
                    .session_key(&mut session)?;
                json!({"kind":"existing","session":session})
            }
        };
        let hold = if let Some(id) = intent.hold {
            let state = self.state.lock().await;
            self.require_client(&state, &client)?;
            Some(state.session.agents.draft(id)?)
        } else {
            None
        };
        let mut sources = Vec::new();
        let mut files = Vec::new();
        let mut parts = Vec::new();
        let mut total = 0u64;
        for part in intent.parts {
            match part {
                DevicePart::Text { text } => parts.push(json!({"type":"text","text":text})),
                DevicePart::Host { path, name } => match self.relative_prompt_file(&path) {
                    Ok(path) => parts.push(json!({"type":"file","path":path,"name":name})),
                    Err(_) => return Ok(not_sent("attachment_source_unavailable")),
                },
                DevicePart::Device { path, name } => {
                    if svode_core::system_path::is_network_path(&path) {
                        return Ok(not_sent("attachment_source_unavailable"));
                    }
                    let source = match DeviceImportSource::open(&path) {
                        Ok(source) => source,
                        Err(_) => return Ok(not_sent("attachment_source_unavailable")),
                    };
                    let length = source.info.size_bytes;
                    total = total
                        .checked_add(length)
                        .ok_or(RuntimeError::AddressDenied)?;
                    parts.push(json!({"type":"device","slot":sources.len(),"name":name}));
                    files.push(json!({"name":source.info.name,"sizeBytes":length}));
                    sources.push((source.reader(), length));
                }
            }
        }
        if stop() {
            return Ok(not_sent("attachment_cancelled"));
        }
        let request = self.project_target();
        let mut stage = Staged {
            client: client.clone(),
            target: request.clone(),
            attempt,
            armed: true,
        };
        let prepared = client.call(request.clone(), "session_attachments_prepare", object(json!({
            "attempt":attempt, "intent": {"target":target,"parts":parts,"files":files,"settings":intent.settings,"hold":hold,"mark":intent.mark}
        }))).await;
        let tokens = match prepared {
            Ok(value) => value["uploadTokens"]
                .as_array()
                .cloned()
                .ok_or(RuntimeError::AddressDenied)?,
            Err(ChannelError::Operation(RuntimeError::OperationKeyMismatch)) => {
                // This key may already identify a prior accepted prompt.
                stage.armed = false;
                if intent.queue.is_some() {
                    return Err(RuntimeError::OperationOutcomeUnknown);
                }
                return self.check_chat_send(attempt).await;
            }
            Err(_) => {
                stage.cancel().await;
                return Ok(not_sent("attachment_transfer_failed"));
            }
        };
        if tokens.len() != sources.len() {
            return Ok(not_sent("attachment_transfer_failed"));
        }
        let mut sent = 0u64;
        for ((reader, length), token) in sources.iter_mut().zip(tokens) {
            if !reader.source_current() {
                stage.cancel().await;
                return Ok(not_sent("attachment_source_unavailable"));
            }
            if stop() {
                stage.cancel().await;
                return Ok(not_sent("attachment_cancelled"));
            }
            let token = token
                .as_str()
                .ok_or(RuntimeError::AddressDenied)?
                .to_owned();
            let result = client
                .upload_bytes(
                    request.clone(),
                    Capability::SessionAttachments,
                    token,
                    ProgressReader {
                        reader,
                        stream,
                        sent,
                        total,
                    },
                    *length,
                    cancelled(stop),
                )
                .await;
            if result.is_err() || !reader.source_valid() {
                stage.cancel().await;
                return Ok(not_sent(if stop() {
                    "attachment_cancelled"
                } else {
                    "attachment_transfer_failed"
                }));
            }
            sent += *length;
        }
        if stop()
            || sources.iter().any(|(reader, _)| !reader.source_valid())
            || self
                .require_client(&*self.state.lock().await, &client)
                .is_err()
        {
            stage.cancel().await;
            return Ok(not_sent(if stop() {
                "attachment_cancelled"
            } else {
                "attachment_transfer_failed"
            }));
        }
        if let Some(stream) = stream {
            stream.send(json!({"phase":"sending","sentBytes":sent,"totalBytes":total}));
        }
        if let Some(queue) = intent.queue {
            if target["kind"] != "existing" {
                return Err(RuntimeError::AddressDenied);
            }
            let key = OperationKey {
                instance_id: client.hello().instance_id,
                key: attempt,
            };
            let operation = "agent_runtime_queue";
            let params = object(
                json!({"session":target["session"],"request":queue.request(attempt,parts,intent.mark)}),
            );
            let mut value = match client
                .call_keyed(request.clone(), operation, params, key)
                .await
            {
                Ok(value) => value,
                Err(ChannelError::Closed | ChannelError::UnexpectedReply) => {
                    self.recover_key(request, operation, key).await?
                }
                Err(error) => return Err(channel_error(error)),
            };
            // Only a rejected operation may leave an unclaimed staging attempt.
            // Retained files have already changed consumer on the server.
            stage.armed = value["applied"] != true;
            svode_client::project::Project(self).queue(&mut value["snapshot"])?;
            return Ok(value);
        }
        // From this boundary the host owns the accepted attempt. A lost
        // reply is never permission to release bytes or send a second prompt.
        stage.armed = false;
        let send = client.call_keyed(
            request,
            "session_attachments_send",
            object(json!({"attempt":attempt})),
            OperationKey {
                instance_id: client.hello().instance_id,
                key: attempt,
            },
        );
        tokio::pin!(send);
        let reply = tokio::select! {
            result = &mut send => result,
            _ = cancelled(stop) => { stage.cancel().await; send.await }
        };
        match reply {
            Ok(mut value) => {
                self.remember_attachment_session(&client, &value).await;
                self.agent_addresses(&client)
                    .projection()
                    .scope_attachment_outcome(&mut value)?;
                Ok(value)
            }
            Err(_) => Ok(unknown()),
        }
    }
    async fn remember_attachment_session(&self, client: &Arc<ChannelClient>, value: &Value) {
        let mut state = self.state.lock().await;
        if self.require_client(&state, client).is_ok()
            && value["status"] == "accepted"
            && let Ok(session) = serde_json::from_value::<svode_agents::identity::SessionKey>(
                value["session"].clone(),
            )
            && let Some(id) = value["sessionId"].as_str()
        {
            state
                .session
                .agents
                .remember(session.origin_storage_key(), id);
        }
    }
    pub(super) async fn check_chat_send(&self, attempt: Uuid) -> Result<Value, RuntimeError> {
        let client = self.connect().await?;
        if !client
            .hello()
            .capabilities
            .contains(&Capability::SessionAttachments)
        {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        let mut value = client
            .call(
                self.project_target(),
                "session_attachments_check",
                object(json!({"attempt":attempt})),
            )
            .await
            .map_err(channel_error)?;
        self.remember_attachment_session(&client, &value).await;
        self.agent_addresses(&client)
            .projection()
            .scope_attachment_outcome(&mut value)?;
        Ok(value)
    }
}
