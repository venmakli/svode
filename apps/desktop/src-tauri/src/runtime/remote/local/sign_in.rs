//! Device presentation of a private sign-in PTY on the retained local host.
//! No credential, terminal process or replay state lives here.
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use svode_core::agent_adapters::AgentAdapterKind;
use svode_runtime::channel::{ChannelError, PositionedItem, RequestAddress};
use svode_runtime::stream::Stream;
use svode_runtime::terminal::{TerminalSession, local_sign_in};
use svode_runtime::{Capability, RuntimeError};
use uuid::Uuid;

use super::LocalHostRoute;
use crate::runtime::remote::{RemoteRoutes, channel_error, decode};

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostedSignIn {
    #[serde(flatten)]
    pub session: TerminalSession,
    pub host_instance_id: Uuid,
}

pub(in crate::runtime::remote) struct SignInView {
    window: String,
    deliverable: Arc<Mutex<bool>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SignInView {
    fn drop(&mut self) {
        *self.deliverable.lock().unwrap() = false;
        self.task.abort();
    }
}

impl LocalHostRoute {
    async fn sign_in_call(&self, operation: &str, params: Value) -> Result<Value, RuntimeError> {
        if !self
            .channel
            .hello()
            .capabilities
            .contains(&Capability::LocalAgentSignIn)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let Value::Object(params) = params else {
            return Err(RuntimeError::AddressDenied);
        };
        self.channel
            .call(RequestAddress::Host, operation, params)
            .await
            .map_err(|error| match error {
                ChannelError::Closed | ChannelError::UnexpectedReply => {
                    if matches!(operation, local_sign_in::PATHS | local_sign_in::RESOURCES) {
                        RuntimeError::RuntimeUnavailable
                    } else {
                        RuntimeError::OperationOutcomeUnknown
                    }
                }
                other => channel_error(other),
            })
    }
}

impl RemoteRoutes {
    async fn sign_in_host(
        &self,
        instance: Option<Uuid>,
    ) -> Result<Arc<LocalHostRoute>, RuntimeError> {
        if !self.is_client_only() {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let host = self
            .retained_local_home()
            .await
            .ok_or(RuntimeError::RuntimeUnavailable)?;
        if instance.is_some_and(|id| id != host.channel.hello().instance_id) {
            return Err(RuntimeError::RuntimeRestarted);
        }
        Ok(host)
    }

    pub(crate) async fn start_local_sign_in(
        &self,
        window: &str,
        agent: AgentAdapterKind,
    ) -> Result<HostedSignIn, RuntimeError> {
        if self.window(window).is_some_and(|route| route.is_external()) {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let host = self.sign_in_host(None).await?;
        let session = decode(
            host.sign_in_call(local_sign_in::START, json!({"agent":agent}))
                .await?,
        )?;
        Ok(HostedSignIn {
            session,
            host_instance_id: host.channel.hello().instance_id,
        })
    }

    pub(crate) async fn start_linked_local_sign_in(
        &self,
        app: &tauri::AppHandle,
        window: &str,
        agent: AgentAdapterKind,
        source: crate::agent_setup::commands::LinkedSignInSource,
    ) -> Result<HostedSignIn, RuntimeError> {
        let route = self
            .linked
            .admitted_remote(
                app,
                window,
                source.lease,
                &source.project_path,
                Some(source.participant_id),
            )
            .await?;
        self.start_sign_in_for_linked_route(
            &route,
            source.participant_id,
            source.instance_id,
            agent,
            || {
                self.linked
                    .remote_current(app, window, source.lease, &route)
            },
        )
        .await
    }

    /// Bind private login to the already authenticated source generation, then
    /// use the retained local host's existing sign-in owner. No connect/start
    /// or replay is implied by either a stale lease or a foreign route.
    pub(in crate::runtime::remote) async fn start_sign_in_for_linked_route(
        &self,
        route: &Arc<super::super::RemoteProject>,
        participant: Uuid,
        instance: Uuid,
        agent: AgentAdapterKind,
        current: impl Fn() -> bool,
    ) -> Result<HostedSignIn, RuntimeError> {
        if !route.is_prepared_local() || !current() {
            return Err(RuntimeError::AddressDenied);
        }
        let client = {
            let state = route.state.lock().await;
            state
                .client
                .as_ref()
                .filter(|client| !client.is_closed())
                .cloned()
                .ok_or(RuntimeError::RuntimeUnavailable)?
        };
        let hello = client.hello();
        if hello.instance_id != instance
            || hello.caller.participant_id != participant
            || hello.machine.id != route.address.machine_id
        {
            return Err(RuntimeError::AddressDenied);
        }
        let host = self.sign_in_host(Some(instance)).await?;
        if host.channel.hello().machine.id != route.address.machine_id
            || host.channel.hello().caller.participant_id != participant
            || !current()
        {
            return Err(RuntimeError::AddressDenied);
        }
        route.require_client(&*route.state.lock().await, &client)?;
        let session = decode(
            host.sign_in_call(local_sign_in::START, json!({"agent":agent}))
                .await?,
        )?;
        if !current() {
            return Err(RuntimeError::RuntimeRestarted);
        }
        Ok(HostedSignIn {
            session,
            host_instance_id: instance,
        })
    }

    pub(crate) async fn call_local_sign_in(
        &self,
        instance: Uuid,
        operation: &str,
        params: Value,
    ) -> Result<Value, RuntimeError> {
        // Exact captured installation instance, no implied login or fallback.
        self.sign_in_host(Some(instance))
            .await?
            .sign_in_call(operation, params)
            .await
    }

    pub(crate) async fn attach_local_sign_in(
        &self,
        window: &str,
        instance: Uuid,
        pty: String,
        after: u64,
        stream: Stream,
    ) -> Result<Uuid, RuntimeError> {
        let host = self.sign_in_host(Some(instance)).await?;
        let id = Uuid::new_v4();
        let deliverable = Arc::new(Mutex::new(true));
        let fence = deliverable.clone();
        let (ready, started) = tokio::sync::oneshot::channel();
        {
            let mut views = self.sign_in_views.lock().unwrap();
            views.retain(|_, view| !view.task.is_finished());
            // Leave regular data/stream slots available on the retained channel.
            if views.len() >= svode_runtime::channel::MAX_STREAMS_PER_DIRECTION - 2 {
                return Err(RuntimeError::TransportBusy);
            }
            let task = tokio::spawn(async move {
                let send = |value| {
                    let current = fence.lock().unwrap();
                    *current && stream.send(value)
                };
                let target = RequestAddress::Host;
                let resume = (after > 0).then(|| {
                    host.channel.resume_at(
                        target.clone(),
                        Capability::LocalAgentSignIn,
                        pty.clone(),
                        after,
                    )
                });
                let mut attachment = match host
                    .channel
                    .follow(target, Capability::LocalAgentSignIn, pty, resume)
                    .await
                {
                    Ok(stream) => stream,
                    Err(error) => {
                        let _ = ready.send(Err(channel_error(error)));
                        return;
                    }
                };
                let mut ready = Some(ready);
                loop {
                    match attachment.next().await {
                        Ok(Some(mut item)) => {
                            let ended = match &mut item {
                                PositionedItem::Snapshot { value, .. } => {
                                    value["channelBacked"] = json!(true);
                                    value["live"] == false
                                }
                                PositionedItem::Delta { value, .. } => value["type"] == "exit",
                                PositionedItem::Gap => false,
                            };
                            if !send(json!(item)) {
                                return;
                            }
                            if let Some(ready) = ready.take() {
                                let _ = ready.send(Ok(()));
                            }
                            if ended {
                                return;
                            }
                        }
                        _ => {
                            if let Some(ready) = ready.take() {
                                let _ = ready.send(Err(RuntimeError::RuntimeUnavailable));
                            } else {
                                send(json!({"kind":"unavailable"}));
                            }
                            return;
                        }
                    }
                }
            });
            views.insert(
                id,
                SignInView {
                    window: window.into(),
                    deliverable,
                    task,
                },
            );
        }
        match started.await {
            Ok(Ok(())) => Ok(id),
            Ok(Err(error)) => {
                self.detach_local_sign_in(window, id);
                Err(error)
            }
            Err(_) => {
                self.detach_local_sign_in(window, id);
                Err(RuntimeError::RuntimeUnavailable)
            }
        }
    }

    pub(crate) fn detach_local_sign_in(&self, window: &str, id: Uuid) {
        let mut views = self.sign_in_views.lock().unwrap();
        if views.get(&id).is_some_and(|view| view.window == window) {
            views.remove(&id);
        }
    }

    pub(crate) fn detach_sign_in_window(&self, window: &str) {
        self.sign_in_views
            .lock()
            .unwrap()
            .retain(|_, view| view.window != window);
    }
}
