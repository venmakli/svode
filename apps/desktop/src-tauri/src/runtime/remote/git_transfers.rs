//! The project Git transfer source remains the host's one common stream.
//! Each reconnect resnapshots, releases missing transfers and preserves the
//! local subscription's monotonic position.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use super::client::RECONNECT_INTERVAL;
use super::{RemoteProject, channel_error};
use serde_json::{Map, Value, json};
use svode_client::{
    git::progress::{Observation, Transfers},
    project::Project,
};
use svode_protocol::{RequestAddress, RuntimeError};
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
        let observer = match Observation::request(operation, target, params)? {
            Observation::Release(id) => {
                if let Some(task) = self.state.lock().await.git_transfers.remove(&id) {
                    task.abort();
                }
                return Ok(Value::Null);
            }
            Observation::Start(observer) => observer,
        };
        let stream = stream.ok_or(RuntimeError::InvalidParameters {
            message: "A Git transfer channel is required".into(),
        })?;
        let client = self.connect().await?;
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (ready, started) = tokio::sync::oneshot::channel();
        let mut state = self.state.lock().await;
        self.require_client(&state, &client)?;
        let project = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut stop = project.stopped.subscribe();
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => {},
                _ = project.follow_git_transfers(id,client, observer, stream, ready) => {},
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
        id: u64,
        mut client: Arc<ChannelClient>,
        mut observer: Transfers,
        stream: Stream,
        ready: tokio::sync::oneshot::Sender<Result<(), RuntimeError>>,
    ) {
        let mut ready = Some(ready);
        loop {
            let open = {
                let state = self.state.lock().await;
                if !state.git_transfers.contains_key(&id) {
                    return;
                }
                match observer.open(&state.session, client.hello()) {
                    Ok(open) => open,
                    Err(error) => {
                        if let Some(ready) = ready.take() {
                            let _ = ready.send(Err(error));
                        }
                        return;
                    }
                }
            };
            let interrupted = match client
                .follow(
                    open.address.clone(),
                    open.capability,
                    open.object.into(),
                    None,
                )
                .await
            {
                Ok(mut transfer) => loop {
                    let item = match transfer.next().await {
                        Ok(Some(item)) => item,
                        Ok(None) => break RuntimeError::RuntimeUnavailable,
                        Err(error) => break channel_error(error),
                    };
                    let state = self.state.lock().await;
                    if !state.git_transfers.contains_key(&id) {
                        return;
                    }
                    if self.require_client(&state, &client).is_err() {
                        break RuntimeError::RuntimeRestarted;
                    }
                    let frame = match observer.event(&Project(self), &state.session, &open, item) {
                        Ok(Some(frame)) => frame,
                        Ok(None) => break RuntimeError::RuntimeUnavailable,
                        Err(error) => {
                            if let Some(ready) = ready.take() {
                                let _ = ready.send(Err(error));
                            }
                            return;
                        }
                    };
                    if !stream.send(frame) {
                        return;
                    }
                    if let Some(ready) = ready.take()
                        && ready.send(Ok(())).is_err()
                    {
                        // The caller disappeared before it could own this handle.
                        return;
                    }
                },
                Err(error) => channel_error(error),
            };
            if !observer.retry(&interrupted) {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(interrupted));
                }
                return;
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
