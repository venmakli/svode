//! Prepared app-level Home connection. Its lifetime is independent of
//! project windows and never starts the scheduler in the client.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};

use serde_json::{Map, json};
use svode_protocol::routing::names::PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT;
use svode_protocol::{
    Capability, RequestAddress, RuntimeError, SignalNotification,
    routing::names::SET_LOCAL_AUTOMATION_HOLD,
};
use svode_runtime::git::GitSignal;
use svode_runtime::project_runtime::LocalMcpActiveContextUpdate;
use svode_runtime::signals::{DeviceAgentSignal, ProjectSignal, Signal, VariablesChange};

use super::{LocalHostIntent, LocalHostRoute};
use crate::mcp::active::{ActiveProjectState, PreparedWindowContext};
use crate::runtime::remote::{
    RemoteRoutes, RemoteRoutesState, channel_error, decode, status::elapsed,
};
use svode_client::recovery::{Recovery, Wait};
use tauri::{AppHandle, Manager};

/// One retained channel and one signal reader, owned for the Desktop
/// lifetime. The synchronous delivery fence prevents late notifications
/// after this connection has been replaced or explicitly detached.
pub(in crate::runtime::remote) struct LocalHomeConnection {
    host: Arc<LocalHostRoute>,
    relay: tokio::task::JoinHandle<()>,
    delivery: Arc<HomeDelivery>,
    // A delivery cursor on this exact native publisher, not another
    // selection owner. Its lock serializes only active context writes.
    active_revision: Arc<tokio::sync::Mutex<Option<u64>>>,
}

impl Drop for LocalHomeConnection {
    fn drop(&mut self) {
        *self.delivery.enabled.lock().unwrap() = false;
        self.host.channel.disconnect();
        self.relay.abort();
    }
}

struct HomeDelivery {
    enabled: Mutex<bool>,
    deliver: Box<dyn Fn(Signal) + Send + Sync>,
}

impl HomeDelivery {
    fn publish(&self, signal: Signal) {
        let enabled = self.enabled.lock().unwrap();
        if *enabled {
            (self.deliver)(signal);
        }
    }

    fn invalidate(&self) {
        self.publish(Signal::Project(ProjectSignal::RegistryChanged(())));
        self.publish(Signal::variables(VariablesChange::Unspecified(())));
        self.publish(Signal::Git(GitSignal::GlobalIdentityChanged(())));
        self.publish(Signal::DeviceAgents(DeviceAgentSignal::CustomChanged(())));
        self.publish(Signal::DeviceAgents(DeviceAgentSignal::EnabledChanged(())));
        self.publish(Signal::mcp_status_changed());
    }

    async fn relay(&self, host: &LocalHostRoute) {
        self.invalidate();
        while let Ok(notification) = host.next_host_signal().await {
            if !host.channel.is_closed() {
                self.forward(notification);
            }
        }
        self.invalidate();
    }

    fn forward(&self, notification: SignalNotification) {
        match notification {
            SignalNotification::Changed {
                address: RequestAddress::Host,
                name,
                evidence,
            } if evidence.is_null() => self.publish(match name.as_str() {
                "projects:changed" => Signal::Project(ProjectSignal::RegistryChanged(())),
                "app-settings:variables-changed" => {
                    Signal::variables(VariablesChange::Unspecified(()))
                }
                "git-identity:global-changed" => Signal::Git(GitSignal::GlobalIdentityChanged(())),
                "agents:custom-changed" => {
                    Signal::DeviceAgents(DeviceAgentSignal::CustomChanged(()))
                }
                "agents:enabled-changed" => {
                    Signal::DeviceAgents(DeviceAgentSignal::EnabledChanged(()))
                }
                "mcp:status-changed" => Signal::mcp_status_changed(),
                _ => return,
            }),
            SignalNotification::Refresh => self.invalidate(),
            _ => {}
        }
    }
}

impl LocalHostRoute {
    async fn set_local_automation_hold(&self, enabled: bool) -> Result<(), RuntimeError> {
        if !self
            .channel
            .hello()
            .capabilities
            .contains(&Capability::LocalAutomationHold)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let result = self
            .channel
            .call(
                RequestAddress::Host,
                SET_LOCAL_AUTOMATION_HOLD,
                Map::from_iter([("enabled".into(), json!(enabled))]),
            )
            .await
            .map_err(channel_error)?;
        decode(result)
    }
}

impl RemoteRoutes {
    /// Register the one explicit native launch before creating the first
    /// renderer. A reader can await completion without initiating a launch.
    pub(crate) fn begin_local_home_startup(&self) -> Option<tokio::sync::watch::Sender<bool>> {
        let mut startup = self.local_home_startup.lock().unwrap();
        if startup.is_some() {
            return None;
        }
        let (complete, wait) = tokio::sync::watch::channel(false);
        *startup = Some(wait);
        Some(complete)
    }

    /// Only the first native launch runs this step, including when it
    /// joined a live server. Recovery and later windows do not repeat it.
    pub(crate) async fn finish_local_home_startup(
        &self,
        complete: tokio::sync::watch::Sender<bool>,
        result: Result<Arc<LocalHostRoute>, RuntimeError>,
    ) {
        // A provider repair can take time. Release renderer bootstrap as
        // soon as Home admission has finished.
        // Publish the original admission error before releasing GitGate. A
        // passive join cannot diagnose a failed first opening or migration.
        if self.retained_local_home().await.is_none() {
            *self.local_start_failure.lock().unwrap() = result.as_ref().err().cloned();
        }
        complete.send_replace(true);
        let host = match result {
            Ok(host) => host,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    "local runtime startup failed before renderer bootstrap"
                );
                return;
            }
        };
        // Initialization belongs to the exact admitted stream. A reconnect
        // may already have replaced it by the time the renderer is released.
        if self.client_exiting.load(Ordering::SeqCst)
            || !self
                .retained_local_home()
                .await
                .is_some_and(|current| Arc::ptr_eq(&current, &host))
        {
            return;
        }
        if let Err(error) = host.call("mcp_get_status", json!({})).await {
            tracing::warn!(?error, "startup agent client reconciliation failed");
        }
    }

    pub(crate) async fn await_local_home_startup(&self) {
        let startup = self.local_home_startup.lock().unwrap().clone();
        if let Some(mut wait) = startup {
            // Also release readers if the startup task is cancelled.
            let _ = wait.wait_for(|complete| *complete).await;
        }
    }

    pub(crate) async fn retained_local_home(&self) -> Option<Arc<LocalHostRoute>> {
        self.local_home
            .lock()
            .await
            .as_ref()
            .filter(|home| !home.host.channel.is_closed())
            .map(|home| home.host.clone())
    }

    async fn admit_local_home(
        &self,
        intent: LocalHostIntent<'_>,
    ) -> Result<Arc<LocalHostRoute>, RuntimeError> {
        let host = self.local_host(intent).await?;
        let hello = host.channel.hello();
        // Subscribe before the first invalidation/read, including after a
        // restart, using only the new instance's advertised capabilities.
        host.set_catalogue_interest(true).await?;
        for capability in [
            Capability::Variables,
            Capability::Git,
            Capability::DeviceAgents,
            Capability::Mcp,
        ] {
            if hello.capabilities.contains(&capability) {
                host.channel
                    .set_signal_interest(RequestAddress::Host, capability, true)
                    .await
                    .map_err(channel_error)?;
            }
        }
        if self.client_exiting.load(Ordering::SeqCst) {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        host.set_local_automation_hold(true).await?;
        Ok(Arc::new(host))
    }

    /// The one admitted Desktop relay owns recovery. A passive catalogue
    /// read never installs a hold and cannot start this loop.
    async fn recover_local_home(
        owner: &Weak<RemoteRoutesState>,
        previous: &Arc<LocalHostRoute>,
    ) -> Option<Arc<LocalHostRoute>> {
        let mut retries = Recovery::default();
        loop {
            let routes = Self(owner.upgrade()?);
            if routes.client_exiting.load(Ordering::SeqCst) {
                return None;
            }
            // Never block detach or explicit Retry on a stalled handshake.
            let joined = routes
                .admit_local_home(LocalHostIntent::RejoinAfterLoss(&previous.channel))
                .await;
            let mut slot = routes.local_home.lock().await;
            let home = slot.as_mut()?;
            if !Arc::ptr_eq(&home.host, previous) || routes.client_exiting.load(Ordering::SeqCst) {
                return None;
            }
            match joined {
                Ok(host) => {
                    *routes.local_start_failure.lock().unwrap() = None;
                    home.host = host.clone();
                    // The new accepted stream has its own server high water.
                    home.active_revision = Arc::default();
                    return Some(host);
                }
                Err(error) => {
                    let now = elapsed();
                    retries.failed(error.into(), now);
                    let Wait::After(delay) = retries.wait(now) else {
                        // Permanent rejection needs an explicit new admission.
                        drop(slot.take());
                        return None;
                    };
                    drop(slot);
                    drop(routes);
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    pub(crate) async fn retain_local_home(
        &self,
        intent: LocalHostIntent<'_>,
        active: &ActiveProjectState,
        deliver: impl Fn(Signal) + Send + Sync + 'static,
    ) -> Result<Arc<LocalHostRoute>, RuntimeError> {
        let mut home = self.local_home.lock().await;
        if self.client_exiting.load(Ordering::SeqCst) {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        if let Some(prior) = home
            .as_ref()
            .filter(|prior| !prior.host.channel.is_closed())
        {
            return Ok(prior.host.clone());
        }
        drop(home.take());
        let result = self.admit_local_home(intent).await;
        *self.local_start_failure.lock().unwrap() = result.as_ref().err().cloned();
        let host = result?;
        if self.client_exiting.load(Ordering::SeqCst) {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        let delivery = Arc::new(HomeDelivery {
            enabled: Mutex::new(true),
            deliver: Box::new(deliver),
        });
        let relay = tokio::spawn({
            let owner = Arc::downgrade(&self.0);
            let active = active.clone();
            let mut host = host.clone();
            let delivery = delivery.clone();
            async move {
                delivery.relay(&host).await;
                while let Some(joined) = Self::recover_local_home(&owner, &host).await {
                    host = joined;
                    // A project may still be hydrating. Its context must
                    // neither block host signals nor outlive this stream.
                    tokio::join!(delivery.relay(&host), async {
                        let Some(routes) = owner.upgrade().map(Self) else {
                            return;
                        };
                        tokio::select! {
                            _ = host.channel.closed() => {}
                            result = routes.publish_prepared_mcp_context(&active) => {
                                if let Err(error) = result {
                                    tracing::debug!(?error, "local active context publication refused");
                                }
                            }
                        }
                    });
                }
            }
        });
        *home = Some(LocalHomeConnection {
            host: host.clone(),
            relay,
            delivery,
            active_revision: Arc::default(),
        });
        drop(home);
        if let Err(error) = self.publish_prepared_mcp_context(active).await {
            tracing::debug!(?error, "local active context publication refused");
        }
        Ok(host)
    }

    /// A confirmed Stop retires this client's recovery for that instance.
    /// A late response cannot disconnect a newer, explicitly opened host.
    pub(crate) async fn detach_stopped_home(&self, instance: uuid::Uuid) {
        let mut slot = self.local_home.lock().await;
        if let Some(home) = slot.as_ref()
            && home.host.native_instance() == instance
        {
            home.delivery.invalidate();
            drop(slot.take());
        }
    }

    /// Re-observe the selected route without joining or starting anything.
    /// Only the actual prepared local project channel to this Home instance
    /// can present a typed address. A disconnected, retired, or remapped
    /// selection is a clear, not permission to use another local window.
    async fn current_active_update(
        &self,
        host: &LocalHostRoute,
        revision: u64,
        selected: Option<PreparedWindowContext>,
    ) -> LocalMcpActiveContextUpdate {
        let clear = LocalMcpActiveContextUpdate::Clear { revision };
        let Some(selected) = selected else {
            return clear;
        };
        let Some(route) = selected.route.upgrade() else {
            return clear;
        };
        if !self.current(&selected.label, &route)
            || !matches!(&route.placement, super::super::ProjectPlacement::Local { control, .. } if Arc::ptr_eq(control, &host.control))
            || route.address != selected.project
            || selected.project.machine_id != host.channel.hello().machine.id
        {
            return clear;
        }
        let state = route.state.lock().await;
        if state.metadata_only
            || !state.client.as_ref().is_some_and(|channel| {
                !channel.is_closed()
                    && channel.hello().instance_id == host.channel.hello().instance_id
                    && channel.hello().caller == host.channel.hello().caller
            })
            || route.live().is_err()
            || !self.current(&selected.label, &route)
            || selected.context.active_space_id.as_ref().is_some_and(|id| {
                route.spaces.lock().unwrap().get(id) != Some(&selected.context.active_space_path)
            })
        {
            return clear;
        }
        LocalMcpActiveContextUpdate::Set {
            revision,
            project: selected.project,
            space_id: selected.context.active_space_id,
        }
    }

    pub(crate) async fn publish_prepared_mcp_context(
        &self,
        active: &ActiveProjectState,
    ) -> Result<(), RuntimeError> {
        // Do not use a per-window channel, JoinOnly, or explicit startup.
        // Detach remains independent of a pending acknowledgement.
        let (host, cursor) = {
            let home = self.local_home.lock().await;
            let Some(home) = home.as_ref().filter(|home| {
                !home.host.channel.is_closed()
                    && home
                        .host
                        .channel
                        .hello()
                        .capabilities
                        .contains(&Capability::LocalMcpActiveContext)
            }) else {
                return Ok(());
            };
            (home.host.clone(), home.active_revision.clone())
        };
        let mut attempted = cursor.lock().await;
        loop {
            if self.client_exiting.load(Ordering::SeqCst)
                || !self
                    .retained_local_home()
                    .await
                    .is_some_and(|current| Arc::ptr_eq(&current, &host))
            {
                return Ok(());
            }
            let (revision, selected) = active.prepared_selection();
            if *attempted == Some(revision) {
                return Ok(());
            }
            let update = self.current_active_update(&host, revision, selected).await;
            if active.prepared_revision() != revision {
                continue;
            }
            if host.channel.is_closed() {
                return Ok(());
            }
            let params = serde_json::to_value(update).expect("serializable active context");
            let serde_json::Value::Object(params) = params else {
                unreachable!()
            };
            *attempted = Some(revision);
            let result = host
                .channel
                .call(
                    RequestAddress::Host,
                    PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT,
                    params,
                )
                .await
                .map_err(channel_error)
                .and_then(decode);
            // A queued focus/clear may have superseded this acknowledgement.
            // Read only the latest aggregate on the same retained stream.
            if active.prepared_revision() != revision {
                continue;
            }
            return result;
        }
    }

    /// Full client detach/Quit releases the host connection independently
    /// of project-window retargets. Never send Stop from this boundary.
    pub(crate) async fn detach_local_home(&self) {
        drop(self.local_home.lock().await.take());
    }
}

/// Native window/renderer handlers keep their existing synchronous arrival
/// order and never wait for host IO on the main thread. The asynchronous
/// publisher resolves the latest aggregate after acquiring its delivery lock.
pub(crate) fn schedule_active_context_publication(app: &AppHandle) {
    if app.try_state::<RemoteRoutes>().is_none() {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let routes = app.state::<RemoteRoutes>();
        let active = app.state::<ActiveProjectState>();
        if let Err(error) = routes.publish_prepared_mcp_context(&active).await {
            tracing::debug!(?error, "local active context publication refused");
        }
    });
}
