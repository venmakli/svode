//! Native channel and WebView delivery for project session resources.
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};
use svode_client::agent_sessions::{Activity, ActivityKey, Interrupted, Resource};
use svode_protocol::{Capability, RequestAddress, RuntimeError};
use svode_runtime::agent_sessions::ActivityTarget;
use svode_runtime::channel::{ChannelClient, ChannelError};
use svode_runtime::stream::Stream;

use super::client::RECONNECT_INTERVAL;
use super::{RemoteProject, channel_error, decode};

// WebView handles are unique even across two windows opening the same copy.
static NEXT_RESOURCE: AtomicU64 = AtomicU64::new(1 << 40);

impl RemoteProject {
    pub(super) async fn release_agent_hold(
        &self,
        resource: Resource,
        operation: &str,
        target: RequestAddress,
        mut params: Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        let mut state = self.state.lock().await;
        if state.session.agents.release(resource, &mut params)?
            && let Some(client) = state.client.as_ref().filter(|client| !client.is_closed())
            && client
                .hello()
                .capabilities
                .contains(&Capability::AgentSessions)
        {
            client
                .call(target, operation, params)
                .await
                .map_err(channel_error)?;
        }
        Ok(Value::Null)
    }

    pub(super) async fn agent_hold(
        &self,
        client: &Arc<ChannelClient>,
        resource: Resource,
        operation: &str,
        target: RequestAddress,
        params: Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        let mut state = self.state.lock().await;
        self.require_client(&state, client)?;
        let result = client
            .call(target, operation, params)
            .await
            .map_err(channel_error)?;
        self.require_client(&state, client)?;
        let id = NEXT_RESOURCE.fetch_add(1, Ordering::Relaxed);
        let agents = &mut state.session.agents;
        let mut value = agents.held(resource, id, result)?;
        self.agent_addresses(client)
            .projection()
            .result(agents, operation, &mut value, None)?;
        Ok(value)
    }

    pub(super) async fn unsubscribe_activity(
        &self,
        params: &Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        let id = Activity::subscription(params)?;
        if let Some(task) = self.state.lock().await.activities.remove(&id) {
            task.abort();
        }
        Ok(Value::Null)
    }

    pub(super) async fn activity(
        self: &Arc<Self>,
        operation: &str,
        params: &Map<String, Value>,
        stream: Option<Stream>,
    ) -> Result<Value, RuntimeError> {
        let stream = stream.ok_or(RuntimeError::InvalidParameters {
            message: "A runtime stream channel is required".into(),
        })?;
        let client = self.connect().await?;
        let activity = Activity::new(
            operation,
            params,
            client.hello().instance_id,
            |mut session, assignment| {
                self.agent_addresses(&client)
                    .projection()
                    .session_key(&mut session)?;
                let target = ActivityTarget {
                    session: decode(session)?,
                    assignment,
                };
                Ok(ActivityKey {
                    origin: target.session.origin_storage_key(),
                    delegated: target.object(),
                    root: target.session.session_id,
                })
            },
        )?;
        let id = NEXT_RESOURCE.fetch_add(1, Ordering::Relaxed);
        let (ready, started) = tokio::sync::oneshot::channel();
        let mut state = self.state.lock().await;
        self.require_client(&state, &client)?;
        let project = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut stop = project.stopped.subscribe();
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => {},
                _ = project.follow_activity(id,client,activity,stream,ready) => {},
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
        id: u64,
        mut client: Arc<ChannelClient>,
        mut activity: Activity,
        stream: Stream,
        ready: tokio::sync::oneshot::Sender<Result<(), RuntimeError>>,
    ) {
        let target = self.project_target();
        let mut ready = Some(ready);
        loop {
            let hello = client.hello();
            let open = {
                let state = self.state.lock().await;
                if !state.activities.contains_key(&id) {
                    return;
                }
                if self.require_client(&state, &client).is_err() {
                    drop(state);
                    client = self.rejoin_activity().await;
                    continue;
                }
                match activity.open(
                    &state.session.agents,
                    hello.instance_id,
                    &hello.capabilities,
                ) {
                    Ok(open) => open,
                    Err(error) => return fail_activity(&mut ready, &stream, error),
                }
            };
            if let Some((operation, params)) = open.reopen {
                let _ = client.call(target.clone(), operation, params).await;
            }
            let mut follower = match client
                .follow(
                    target.clone(),
                    Capability::AgentSessions,
                    open.object,
                    open.resume,
                )
                .await
            {
                Err(_) if activity.retry(Interrupted::Opening, client.is_closed()) => {
                    client = self.rejoin_activity().await;
                    continue;
                }
                Err(error) => {
                    let state = self.state.lock().await;
                    if state.activities.contains_key(&id)
                        && self.require_client(&state, &client).is_ok()
                    {
                        return fail_activity(&mut ready, &stream, channel_error(error));
                    }
                    drop(state);
                    client = self.rejoin_activity().await;
                    continue;
                }
                Ok(follower) => follower,
            };
            loop {
                let item = follower.next().await;
                let state = self.state.lock().await;
                if !state.activities.contains_key(&id) {
                    return;
                }
                if self.require_client(&state, &client).is_err() {
                    break;
                }
                let item = match item {
                    Ok(Some(item)) => item,
                    end => {
                        let cause = match &end {
                            Ok(None) | Err(ChannelError::StreamClosed(_)) => Interrupted::End,
                            Err(ChannelError::Closed) => Interrupted::Closed,
                            Err(ChannelError::PositionGap) => Interrupted::PositionGap,
                            _ => Interrupted::Failed,
                        };
                        if activity.retry(cause, client.is_closed()) {
                            break;
                        }
                        return fail_activity(
                            &mut ready,
                            &stream,
                            end.err()
                                .map(channel_error)
                                .unwrap_or(RuntimeError::RuntimeUnavailable),
                        );
                    }
                };
                let message = match activity.event(
                    &state.session.agents,
                    &self.agent_addresses(&client),
                    item,
                ) {
                    Ok(Some(message)) => message,
                    Ok(None) => break,
                    Err(_) => {
                        return fail_activity(&mut ready, &stream, RuntimeError::AddressDenied);
                    }
                };
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Ok(()));
                }
                if !stream.send(message) {
                    return;
                }
                activity.delivered(follower.resume_position());
            }
            drop(follower);
            client = self.rejoin_activity().await;
        }
    }

    async fn rejoin_activity(&self) -> Arc<ChannelClient> {
        loop {
            tokio::time::sleep(RECONNECT_INTERVAL).await;
            if let Ok(next) = self.connect().await {
                return next;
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
        let _ = stream.send(json!({"type":"unavailable"}));
    }
}
