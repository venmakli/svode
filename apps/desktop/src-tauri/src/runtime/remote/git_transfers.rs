//! The project Git transfer source remains the host's one common stream.
//! Each reconnect resnapshots, releases missing transfers and preserves the
//! local subscription's monotonic position.
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use super::client::RECONNECT_INTERVAL;
use super::{RemoteProject, channel_error};
use serde_json::{Map, Value, json};
use svode_protocol::{Capability, RequestAddress, RuntimeError, stream::PositionedItem};
use svode_runtime::{channel::ChannelClient, stream::Stream};

static NEXT: AtomicU64 = AtomicU64::new(1 << 44);

impl RemoteProject {
    pub(super) async fn git_transfer_subscription(
        self: &Arc<Self>,
        operation: &str,
        target: RequestAddress,
        params: &Map<String, Value>,
        stream: Option<Stream>,
    ) -> Result<Value, RuntimeError> {
        if operation == "unsubscribe_git_transfer" {
            let id = params["subscriptionId"]
                .as_u64()
                .ok_or(RuntimeError::AddressDenied)?;
            if let Some(task) = self.state.lock().await.git_transfers.remove(&id) {
                task.abort();
            }
            return Ok(Value::Null);
        }
        if target != self.project_target() || operation != "subscribe_git_transfer" {
            return Err(RuntimeError::AddressDenied);
        }
        let stream = stream.ok_or(RuntimeError::InvalidParameters {
            message: "A Git transfer channel is required".into(),
        })?;
        let client = self.connect().await?;
        if !client.hello().capabilities.contains(&Capability::Git) {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (ready, started) = tokio::sync::oneshot::channel();
        let mut state = self.state.lock().await;
        self.require_client(&state, &client)?;
        let project = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut stop = project.stopped.subscribe();
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => {},
                _ = project.follow_git_transfers(client, target, stream, ready) => {},
            }
            project.state.lock().await.git_transfers.remove(&id);
        });
        state.git_transfers.insert(id, task);
        drop(state);
        started
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)??;
        Ok(json!(id))
    }

    async fn follow_git_transfers(
        &self,
        mut client: Arc<ChannelClient>,
        target: RequestAddress,
        stream: Stream,
        ready: tokio::sync::oneshot::Sender<Result<(), RuntimeError>>,
    ) {
        let mut ready = Some(ready);
        let mut position = 0u64;
        let mut active = BTreeSet::<String>::new();
        loop {
            if !client.hello().capabilities.contains(&Capability::Git) {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(RuntimeError::CapabilityUnavailable));
                }
                return;
            }
            match client
                .follow(
                    target.clone(),
                    Capability::Git,
                    "git-transfers".into(),
                    None,
                )
                .await
            {
                Ok(mut transfer) => loop {
                    let (snapshot, mut frame) = match transfer.next().await {
                        Ok(Some(PositionedItem::Snapshot { value, .. })) => (true, value),
                        Ok(Some(PositionedItem::Delta { value, .. })) => (false, value),
                        other => {
                            if let Some(ready) = ready.take() {
                                let error = match other {
                                    Err(error) => channel_error(error),
                                    _ => RuntimeError::RuntimeUnavailable,
                                };
                                let _ = ready.send(Err(error));
                                return;
                            }
                            break;
                        }
                    };
                    {
                        let state = self.state.lock().await;
                        if self.require_client(&state, &client).is_err() {
                            break;
                        }
                        if self.scope_git_evidence(&mut frame).is_err() {
                            if let Some(ready) = ready.take() {
                                let _ = ready.send(Err(RuntimeError::AddressDenied));
                            }
                            return;
                        }
                    }
                    if snapshot {
                        let Some(items) = frame["items"].as_array_mut() else {
                            return;
                        };
                        let current: BTreeSet<_> = items
                            .iter()
                            .filter_map(|item| item["repository"].as_str().map(str::to_owned))
                            .collect();
                        for missing in active.difference(&current) {
                            items.push(json!({"repository":missing,"progress":null}));
                        }
                        active = current;
                    } else {
                        let Some(repository) = frame["update"]["repository"].as_str() else {
                            return;
                        };
                        if frame["update"]["progress"].is_null() {
                            active.remove(repository);
                        } else {
                            active.insert(repository.into());
                        }
                    }
                    frame["position"] = json!(position);
                    position += 1;
                    if !stream.send(frame) {
                        return;
                    }
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(Ok(()));
                    }
                },
                Err(error) => {
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(Err(channel_error(error)));
                        return;
                    }
                }
            }
            // Reconnect or resubscribe a position gap; reads never repeat a
            // Git action. Clear stale progress even if a transfer ended offline.
            tokio::time::sleep(RECONNECT_INTERVAL).await;
            loop {
                match self.connect().await {
                    Ok(current) => {
                        client = current;
                        break;
                    }
                    Err(_) if self.live().is_ok() => tokio::time::sleep(RECONNECT_INTERVAL).await,
                    Err(_) => return,
                }
            }
        }
    }
}
