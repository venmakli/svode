//! Connection-local agent holds and positioned activity delivery.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};
use svode_agents::identity::SessionKey;
use svode_runtime::channel::{ChannelClient, ChannelError, PositionedItem, RequestAddress};
use svode_runtime::stream::Stream;
use svode_runtime::{Capability, RuntimeError};

use super::client::RECONNECT_INTERVAL;
use super::{RemoteProject, channel_error, decode};

static NEXT_RESOURCE: AtomicU64 = AtomicU64::new(1 << 40);

impl RemoteProject {
    pub(super) async fn agent_hold(
        &self,
        operation: &str,
        target: RequestAddress,
        mut params: Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        if matches!(
            operation,
            "agent_sessions_release_catalog" | "agent_runtime_release_draft"
        ) {
            let id = params
                .get("hold")
                .and_then(Value::as_u64)
                .ok_or(RuntimeError::AddressDenied)?;
            let mut state = self.state.lock().await;
            let held = if operation == "agent_sessions_release_catalog" {
                state.catalogs.remove(&id)
            } else {
                state.drafts.remove(&id)
            };
            if let Some(wire) = held
                && let Some(client) = state.client.as_ref().filter(|client| !client.is_closed())
                && client
                    .hello()
                    .capabilities
                    .contains(&Capability::AgentSessions)
            {
                params.insert("hold".into(), json!(wire));
                client
                    .call(target, operation, params)
                    .await
                    .map_err(channel_error)?;
            }
            return Ok(Value::Null);
        }
        let client = self.connect().await?;
        let mut state = self.state.lock().await;
        self.require_client(&state, &client)?;
        if !client
            .hello()
            .capabilities
            .contains(&Capability::AgentSessions)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        match operation {
            "agent_runtime_hold_draft" => {
                let mut result = client
                    .call(target, operation, params)
                    .await
                    .map_err(channel_error)?;
                if let Some(wire) = result.get("hold").and_then(Value::as_u64) {
                    let id = NEXT_RESOURCE.fetch_add(1, Ordering::Relaxed);
                    state.drafts.insert(id, wire);
                    result["hold"] = json!(id);
                }
                self.scope_agent_result(&client, &mut state, operation, &mut result, None)?;
                Ok(result)
            }
            "agent_sessions_hold_catalog" => {
                let id = NEXT_RESOURCE.fetch_add(1, Ordering::Relaxed);
                let wire = decode(
                    client
                        .call(target, operation, params)
                        .await
                        .map_err(channel_error)?,
                )?;
                state.catalogs.insert(id, wire);
                Ok(json!(id))
            }
            _ => Err(RuntimeError::CapabilityUnavailable),
        }
    }

    pub(super) async fn activity(
        self: &Arc<Self>,
        operation: &str,
        params: &Map<String, Value>,
        stream: Option<Stream>,
    ) -> Result<Value, RuntimeError> {
        if operation == "agent_runtime_unsubscribe" {
            let id = params
                .get("subscription")
                .and_then(Value::as_u64)
                .ok_or(RuntimeError::AddressDenied)?;
            if let Some(task) = self.state.lock().await.activities.remove(&id) {
                task.abort();
            }
            return Ok(Value::Null);
        }
        let stream = stream.ok_or(RuntimeError::InvalidParameters {
            message: "A runtime stream channel is required".into(),
        })?;
        let client = self.connect().await?;
        let mut session = params["session"].clone();
        let session = self.un_scope_session_key(&client, &mut session)?;
        let target = self.project_target();
        let mut object = session.origin_storage_key();
        if operation == "agent_runtime_queue_snapshot" {
            object.insert_str(0, "queue:");
        }
        // Establish the first snapshot before the subscription is returned.
        // Its stream is then driven on the same client as other operations.
        let id = NEXT_RESOURCE.fetch_add(1, Ordering::Relaxed);
        let (ready, started) = tokio::sync::oneshot::channel();
        let mut state = self.state.lock().await;
        self.require_client(&state, &client)?;
        let project = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut stop = project.stopped.subscribe();
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => {},
                _ = project.follow_activity(client, target, session, object, stream, ready) => {},
            }
            project.state.lock().await.activities.remove(&id);
        });
        state.activities.insert(id, task);
        drop(state);
        started
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)??;
        Ok(json!(id))
    }

    async fn follow_activity(
        &self,
        mut client: Arc<ChannelClient>,
        target: RequestAddress,
        session: SessionKey,
        object: String,
        stream: Stream,
        ready: tokio::sync::oneshot::Sender<Result<(), RuntimeError>>,
    ) {
        let queue = object.starts_with("queue:");
        let mut ready = Some(ready);
        let mut resume = None;
        let mut instance = client.hello().instance_id;
        loop {
            if !client
                .hello()
                .capabilities
                .contains(&Capability::AgentSessions)
            {
                fail_activity(&mut ready, &stream, RuntimeError::CapabilityUnavailable);
                return;
            }
            if client.hello().instance_id != instance {
                resume = None;
                instance = client.hello().instance_id;
                let session_id = self.state.lock().await.sessions.get(&session).cloned();
                if !queue && let Some(session_id) = session_id {
                    let _ = client
                        .call(
                            target.clone(),
                            "agent_runtime_open_session",
                            Map::from_iter([
                                ("sessionId".into(), json!(session_id)),
                                ("intent".into(), json!("read")),
                                ("settings".into(), json!([])),
                            ]),
                        )
                        .await;
                }
            }
            match client
                .follow(
                    target.clone(),
                    Capability::AgentSessions,
                    object.clone(),
                    resume.take(),
                )
                .await
            {
                Ok(mut activity) => loop {
                    let item = match activity.next().await {
                        Ok(Some(item)) => item,
                        Ok(None) if !client.is_closed() => {
                            fail_activity(&mut ready, &stream, RuntimeError::RuntimeUnavailable);
                            return;
                        }
                        Ok(None) | Err(ChannelError::Closed | ChannelError::PositionGap) => break,
                        Err(ChannelError::StreamClosed(_)) if client.is_closed() => break,
                        Err(error) => {
                            fail_activity(&mut ready, &stream, channel_error(error));
                            return;
                        }
                    };
                    let (kind, mut value) = match item {
                        PositionedItem::Snapshot { value, .. } => ("snapshot", value),
                        PositionedItem::Delta { value, .. } => ("delta", value),
                        PositionedItem::Gap => break,
                    };
                    let state = self.state.lock().await;
                    if self.require_client(&state, &client).is_err() {
                        break;
                    }
                    // Queue changes invalidate the read, which also checks steering
                    // against the current agent connection and active turn.
                    if queue {
                        if let Some(ready) = ready.take() {
                            let _ = ready.send(Ok(()));
                        }
                        if !stream.send(json!({"type":"changed"})) {
                            return;
                        }
                        continue;
                    }
                    if self
                        .scope_agent_activity(&client, &state, kind == "snapshot", &mut value)
                        .is_err()
                    {
                        fail_activity(&mut ready, &stream, RuntimeError::AddressDenied);
                        return;
                    }
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(Ok(()));
                    }
                    if !stream.send(json!({ "type": kind, "value": value })) {
                        return;
                    }
                    resume = activity.resume_position();
                },
                Err(error) => {
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(Err(channel_error(error)));
                        return;
                    }
                    if !client.is_closed() {
                        fail_activity(&mut ready, &stream, channel_error(error));
                        return;
                    }
                }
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

fn fail_activity(
    ready: &mut Option<tokio::sync::oneshot::Sender<Result<(), RuntimeError>>>,
    stream: &Stream,
    error: RuntimeError,
) {
    if let Some(ready) = ready.take() {
        let _ = ready.send(Err(error));
    } else {
        // Loss of delivery is not an agent stop or a session status change.
        let _ = stream.send(json!({"type": "unavailable"}));
    }
}
