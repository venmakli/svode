//! Relay the host-owned positioned PTY attachment into one WebView channel.
//! Reconnection resumes only output; it never repeats a write or takeover.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use svode_protocol::{
    Capability, RequestAddress, RuntimeError,
    stream::{MAX_STREAMS_PER_DIRECTION, PositionedItem},
};
use svode_runtime::channel::{ChannelClient, ChannelError};
use svode_runtime::stream::Stream;

use super::client::RECONNECT_INTERVAL;
use super::{RemoteProject, channel_error};

impl RemoteProject {
    fn terminal_id_kind(client: &ChannelClient) -> String {
        format!("terminal:{}", client.hello().instance_id)
    }

    pub(super) fn scope_terminal_id(&self, client: &ChannelClient, id: &str) -> String {
        if !self.uses_connection_recovery() {
            return id.into();
        }
        crate::runtime::copy_address::related_key(
            &self.address,
            &Self::terminal_id_kind(client),
            id,
        )
    }

    pub(super) fn un_scope_terminal_id(
        &self,
        client: &ChannelClient,
        id: &str,
    ) -> Result<String, RuntimeError> {
        if !self.uses_connection_recovery() {
            return Ok(id.into());
        }
        crate::runtime::copy_address::un_related_key(
            &self.address,
            &Self::terminal_id_kind(client),
            id,
        )
    }

    pub(super) fn scope_terminal_result(
        &self,
        client: &ChannelClient,
        operation: &str,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        if !self.uses_connection_recovery() {
            return Ok(());
        }
        let scope = |row: &mut Value| -> Result<(), RuntimeError> {
            if row["projectAddress"] != json!(self.address)
                || row["instanceId"] != json!(client.hello().instance_id)
            {
                return Err(RuntimeError::AddressDenied);
            }
            let raw = row["ptyId"].as_str().ok_or(RuntimeError::AddressDenied)?;
            row["ptyId"] = json!(self.scope_terminal_id(client, raw));
            // A PTY id is an opaque handle even on this computer: its
            // project and runtime instance are part of its identity. Device
            // paths remain ordinary local paths, unlike external project keys.
            if self.is_prepared_local() {
                let cwd = row["cwd"].as_str().ok_or(RuntimeError::AddressDenied)?;
                let relative = self.relative_wire(cwd)?;
                row["cwd"] = json!(self.artifact_key(&relative)?);
            } else {
                // The shell's cwd is display evidence, never a client filesystem target.
                row["cwdLabel"] = row["cwd"].clone();
                let scope = row["spaceId"]
                    .as_str()
                    .map(|id| crate::runtime::copy_address::space_key(&self.address, id));
                row["spaceId"] = json!(scope);
                row["cwd"] = json!(scope.unwrap_or_else(|| self.root_key()));
            }
            Ok(())
        };
        match operation {
            "terminal_spawn" | "terminal_spawn_session" => scope(value),
            "terminal_list" => {
                for row in value.as_array_mut().ok_or(RuntimeError::AddressDenied)? {
                    scope(row)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub(super) async fn terminal_subscription(
        self: &Arc<Self>,
        operation: &str,
        target: RequestAddress,
        params: &Map<String, Value>,
        stream: Option<Stream>,
    ) -> Result<Value, RuntimeError> {
        if operation == "terminal_unsubscribe" {
            let id = params["subscription"]
                .as_str()
                .ok_or(RuntimeError::AddressDenied)?;
            let task = self.state.lock().await.terminal_streams.remove(id);
            if let Some(task) = task {
                task.abort();
                let _ = task.await;
            }
            return Ok(Value::Null);
        }
        let pty = params["ptyId"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        let after = params["after"]
            .as_u64()
            .ok_or(RuntimeError::AddressDenied)?;
        let stream = stream.ok_or(RuntimeError::InvalidParameters {
            message: "A runtime stream channel is required".into(),
        })?;
        let client = self.connect().await?;
        let pty = self.un_scope_terminal_id(&client, pty)?;
        let id = uuid::Uuid::new_v4().to_string();
        let (ready, started) = tokio::sync::oneshot::channel();
        let mut state = self.state.lock().await;
        self.require_client(&state, &client)?;
        // A shell is a long-lived stream, unlike a result body. Keep two
        // existing transport slots available for activity and a data transfer.
        // The panel may detach/retry a terminal without stopping its process.
        if state.terminal_streams.len() >= MAX_STREAMS_PER_DIRECTION - 2 {
            return Err(RuntimeError::TransportBusy);
        }
        let project = Arc::clone(self);
        let task_id = id.clone();
        let task = tokio::spawn(async move {
            let mut stop = project.stopped.subscribe();
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => {},
                _ = project.follow_terminal(client, target, pty, after, stream, ready) => {},
            }
            project.state.lock().await.terminal_streams.remove(&task_id);
        });
        state.terminal_streams.insert(id.clone(), task);
        drop(state);
        started
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)??;
        Ok(json!(id))
    }

    async fn follow_terminal(
        &self,
        mut client: Arc<ChannelClient>,
        target: RequestAddress,
        pty: String,
        after: u64,
        stream: Stream,
        ready: tokio::sync::oneshot::Sender<Result<(), RuntimeError>>,
    ) {
        let mut ready = Some(ready);
        let mut resume = (after > 0)
            .then(|| client.resume_at(target.clone(), Capability::Terminals, pty.clone(), after));
        let instance = client.hello().instance_id;
        loop {
            if client.hello().instance_id != instance {
                let _ = stream.send(json!({"kind":"restarted"}));
                return;
            }
            if !client.hello().capabilities.contains(&Capability::Terminals) {
                fail(&mut ready, &stream, RuntimeError::CapabilityUnavailable);
                return;
            }
            match client
                .follow(
                    target.clone(),
                    Capability::Terminals,
                    pty.clone(),
                    resume.take(),
                )
                .await
            {
                Ok(mut attachment) => loop {
                    let item = match attachment.next().await {
                        Ok(Some(item)) => item,
                        Ok(None) if !client.is_closed() => {
                            fail(&mut ready, &stream, RuntimeError::RuntimeUnavailable);
                            return;
                        }
                        Ok(None) | Err(ChannelError::Closed) => break,
                        Err(ChannelError::StreamClosed(_)) if client.is_closed() => break,
                        Err(error) => {
                            fail(&mut ready, &stream, channel_error(error));
                            return;
                        }
                    };
                    let finished = match &item {
                        PositionedItem::Snapshot { value, .. } => {
                            value["live"].as_bool() == Some(false)
                        }
                        PositionedItem::Delta { value, .. } => value["type"] == "exit",
                        PositionedItem::Gap => false,
                    };
                    if self
                        .require_client(&*self.state.lock().await, &client)
                        .is_err()
                    {
                        break;
                    }
                    let mut item = item;
                    if let PositionedItem::Snapshot { value, .. } = &mut item {
                        // This is Desktop delivery metadata, not a second
                        // server stream contract.
                        value["channelBacked"] = json!(true);
                    }
                    if !stream.send(item) {
                        return;
                    }
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(Ok(()));
                    }
                    resume = attachment.resume_position();
                    if finished {
                        return;
                    }
                },
                Err(error) => {
                    if ready.is_some() || !client.is_closed() {
                        fail(&mut ready, &stream, channel_error(error));
                        return;
                    }
                }
            }
            if ready.is_some() {
                fail(&mut ready, &stream, RuntimeError::RuntimeUnavailable);
                return;
            }
            if !stream.send(json!({"kind":"reconnecting"})) {
                return;
            }
            loop {
                tokio::time::sleep(RECONNECT_INTERVAL).await;
                if let Ok(next) = self.connect().await {
                    client = next;
                    break;
                }
            }
        }
    }
}

fn fail(
    ready: &mut Option<tokio::sync::oneshot::Sender<Result<(), RuntimeError>>>,
    stream: &Stream,
    error: RuntimeError,
) {
    if let Some(ready) = ready.take() {
        let _ = ready.send(Err(error));
    } else {
        let _ = stream.send(json!({"kind":"unavailable"}));
    }
}
