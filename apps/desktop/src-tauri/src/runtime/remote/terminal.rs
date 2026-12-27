//! Relay the host-owned positioned PTY attachment into one WebView channel.
//! Reconnection resumes only output; it never repeats a write or takeover.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use svode_client::terminal::{self, Attachment, TerminalKeys, Terminals};
use svode_protocol::{Capability, RequestAddress, RuntimeError, stream::PositionedItem};
use svode_runtime::channel::{ChannelClient, ChannelError};
use svode_runtime::stream::Stream;

use super::client::RECONNECT_INTERVAL;
use super::{RemoteProject, channel_error};

impl TerminalKeys for RemoteProject {
    fn decode_terminal(&self, kind: &str, id: &str) -> Result<String, RuntimeError> {
        crate::runtime::copy_address::un_related_key(&self.address, kind, id)
    }
}

impl RemoteProject {
    pub(super) async fn terminal_subscription(
        self: &Arc<Self>,
        operation: &str,
        target: RequestAddress,
        params: &Map<String, Value>,
        stream: Option<Stream>,
    ) -> Result<Value, RuntimeError> {
        if let Some(id) = terminal::unsubscribe(operation, params)? {
            let task = self.state.lock().await.terminals.release(id);
            if let Some(task) = task {
                task.abort();
                let _ = task.await;
            }
            return Ok(Value::Null);
        }
        let stream = stream.ok_or(RuntimeError::InvalidParameters {
            message: "A runtime stream channel is required".into(),
        })?;
        let client = self.connect().await?;
        let view = Terminals(self.as_ref(), client.hello().instance_id).attach(target, params)?;
        let id = uuid::Uuid::new_v4().to_string();
        let (ready, started) = tokio::sync::oneshot::channel();
        let mut state = self.state.lock().await;
        self.require_client(&state, &client)?;
        let project = Arc::clone(self);
        let task_id = id.clone();
        state.terminals.start(id.clone(), || {
            tokio::spawn(async move {
                let mut stop = project.stopped.subscribe();
                tokio::select! {
                    _ = stop.wait_for(|stopped| *stopped) => {},
                    _ = project.follow_terminal(client, &task_id, view, stream, ready) => {},
                }
                project.state.lock().await.terminals.release(&task_id);
            })
        })?;
        drop(state);
        started
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)??;
        Ok(json!(id))
    }

    async fn follow_terminal(
        &self,
        mut client: Arc<ChannelClient>,
        id: &str,
        mut view: Attachment,
        stream: Stream,
        ready: tokio::sync::oneshot::Sender<Result<(), RuntimeError>>,
    ) {
        let mut ready = Some(ready);
        loop {
            let hello = client.hello();
            let open = match view.open(hello.instance_id, &hello.capabilities) {
                Ok(open) => open,
                Err(RuntimeError::RuntimeRestarted) => {
                    let _ = stream.send(json!({"kind":"restarted"}));
                    return;
                }
                Err(error) => {
                    fail(&mut ready, &stream, error);
                    return;
                }
            };
            match client
                .follow(open.target, Capability::Terminals, open.pty, open.resume)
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
                    let state = self.state.lock().await;
                    if !state.terminals.active(id) {
                        return;
                    }
                    if self.require_client(&state, &client).is_err() {
                        break;
                    }
                    let mut item = item;
                    if let PositionedItem::Snapshot { value, .. } = &mut item {
                        // This is Desktop delivery metadata, not a second
                        // server stream contract.
                        value["channelBacked"] = json!(true);
                    }
                    let delivered = match terminal::exact_positions(&item) {
                        Some(exact) => stream.send(exact),
                        None => stream.send(&item),
                    };
                    if !delivered {
                        return;
                    }
                    drop(state);
                    if let Some(ready) = ready.take()
                        && ready.send(Ok(())).is_err()
                    {
                        return;
                    }
                    if view.delivered(&item) {
                        return;
                    }
                },
                Err(error) => {
                    if !view.retry(client.is_closed()) {
                        fail(&mut ready, &stream, channel_error(error));
                        return;
                    }
                }
            }
            if !view.retry(true) {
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
