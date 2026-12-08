//! Prepared app-level Home connection. Its lifetime is independent of
//! project windows and never starts the scheduler in the client.

use std::sync::{Arc, Mutex};

use serde_json::{Map, json};
use svode_runtime::channel::{RequestAddress, SignalNotification};
use svode_runtime::git::GitSignal;
use svode_runtime::lifecycle::local_automation::SET_LOCAL_AUTOMATION_HOLD;
use svode_runtime::project_runtime::{
    LocalMcpActiveContextUpdate, PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT,
};
use svode_runtime::signals::{DeviceAgentSignal, ProjectSignal, Signal, VariablesChange};
use svode_runtime::{Capability, RuntimeError};

use super::{LocalHostIntent, LocalHostRoute};
use crate::mcp::active::{ActiveProjectState, PreparedWindowContext};
use crate::runtime::remote::{RemoteRoutes, channel_error, decode};
use tauri::{AppHandle, Manager};

/// One retained channel and one signal reader, owned for the Desktop
/// lifetime. The synchronous delivery fence prevents late notifications
/// after this connection has been replaced or explicitly detached.
pub(in crate::runtime::remote) struct LocalHomeConnection {
    host: Arc<LocalHostRoute>,
    relay: tokio::task::JoinHandle<()>,
    deliverable: Arc<Mutex<bool>>,
    // A delivery cursor on this exact native publisher, not another
    // selection owner. Its lock serializes only active context writes.
    active_revision: Arc<tokio::sync::Mutex<Option<u64>>>,
}

impl Drop for LocalHomeConnection {
    fn drop(&mut self) {
        *self.deliverable.lock().unwrap() = false;
        self.host.channel.disconnect();
        self.relay.abort();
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
        if !self.is_client_only() {
            return None;
        }
        let mut startup = self.local_home_startup.lock().unwrap();
        if startup.is_some() {
            return None;
        }
        let (complete, wait) = tokio::sync::watch::channel(false);
        *startup = Some(wait);
        Some(complete)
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

    /// Only an admitted Desktop lifecycle (startup/explicit Retry, or
    /// join-only recovery of that client) calls this. Ordinary catalogue
    /// refreshes never enrol new automation or launch a server.
    ///
    /// The later setup consumer supplies the existing RuntimeSignals
    /// publisher, not a window-specific callback.
    #[allow(dead_code, reason = "prepared target, activated in 7.3c/7.6")]
    pub(crate) async fn retain_local_home(
        &self,
        intent: LocalHostIntent<'_>,
        active: &ActiveProjectState,
        deliver: impl Fn(Signal) + Send + Sync + 'static,
    ) -> Result<(), RuntimeError> {
        let mut home = self.local_home.lock().await;
        if self
            .client_exiting
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        if home
            .as_ref()
            .is_some_and(|prior| !prior.host.channel.is_closed())
        {
            return Ok(());
        }
        drop(home.take());
        let host = Arc::new(self.local_host(intent).await?);
        host.set_local_automation_hold(true).await?;
        // Subscribe before the first invalidation/read. A registry change
        // during the read cannot be lost between channel and snapshot.
        host.set_catalogue_interest(true).await?;
        // Variables are installation-wide, not delivered by a specific
        // project window. Older hosts without this capability can still
        // provide the catalogue; a Variables action will report unavailable.
        if host
            .channel
            .hello()
            .capabilities
            .contains(&Capability::Variables)
        {
            host.channel
                .set_signal_interest(RequestAddress::Host, Capability::Variables, true)
                .await
                .map_err(channel_error)?;
        }

        // The global Git config also belongs to the installation, even
        // when Home is open instead of a project window.
        if host.channel.hello().capabilities.contains(&Capability::Git) {
            host.channel
                .set_signal_interest(RequestAddress::Host, Capability::Git, true)
                .await
                .map_err(channel_error)?;
        }

        for capability in [Capability::DeviceAgents, Capability::Mcp] {
            if host.channel.hello().capabilities.contains(&capability) {
                host.channel
                    .set_signal_interest(RequestAddress::Host, capability, true)
                    .await
                    .map_err(channel_error)?;
            }
        }

        let deliverable = Arc::new(Mutex::new(true));
        let relay = tokio::spawn({
            let host = host.clone();
            let deliverable = deliverable.clone();
            async move {
                let publish = |signal| {
                    let active = deliverable.lock().unwrap();
                    if *active {
                        deliver(signal);
                    }
                };
                let catalogue = || publish(Signal::Project(ProjectSignal::RegistryChanged(())));
                let variables = || publish(Signal::variables(VariablesChange::Unspecified(())));
                let git_identity = || publish(Signal::Git(GitSignal::GlobalIdentityChanged(())));
                let custom = || publish(Signal::DeviceAgents(DeviceAgentSignal::CustomChanged(())));
                let enabled =
                    || publish(Signal::DeviceAgents(DeviceAgentSignal::EnabledChanged(())));
                let mcp = || publish(Signal::mcp_status_changed());
                let invalidate = || {
                    catalogue();
                    variables();
                    git_identity();
                    custom();
                    enabled();
                    mcp();
                };
                invalidate();
                loop {
                    match host.next_host_signal().await {
                        Ok(SignalNotification::Changed {
                            address: RequestAddress::Host,
                            name,
                            evidence,
                        }) if name == "projects:changed" && evidence.is_null() => catalogue(),
                        Ok(SignalNotification::Changed {
                            address: RequestAddress::Host,
                            name,
                            evidence,
                        }) if name == "app-settings:variables-changed" && evidence.is_null() => {
                            variables()
                        }
                        Ok(SignalNotification::Changed {
                            address: RequestAddress::Host,
                            name,
                            evidence,
                        }) if name == "git-identity:global-changed" && evidence.is_null() => {
                            git_identity()
                        }
                        Ok(SignalNotification::Changed {
                            address: RequestAddress::Host,
                            name,
                            evidence,
                        }) if evidence.is_null() => match name.as_str() {
                            "agents:custom-changed" => custom(),
                            "agents:enabled-changed" => enabled(),
                            "mcp:status-changed" => mcp(),
                            _ => (),
                        },
                        Ok(SignalNotification::Refresh) => invalidate(),
                        Ok(_) => {}
                        // The server has dropped this hold. Invalidate the
                        // snapshot, but do not relaunch or re-enrol through
                        // the passive catalogue reader. Recovery uses the
                        // same explicit lifecycle seam and JoinOnly.
                        Err(_) => {
                            invalidate();
                            break;
                        }
                    }
                }
            }
        });
        if self
            .client_exiting
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            host.channel.disconnect();
            relay.abort();
            return Err(RuntimeError::RuntimeUnavailable);
        }
        *home = Some(LocalHomeConnection {
            host,
            relay,
            deliverable,
            active_revision: Arc::default(),
        });
        drop(home);
        // A replacement accepted stream has its own server high water.
        // Send the latest native aggregate, never a cached prior target.
        if let Err(error) = self.publish_prepared_mcp_context(active).await {
            tracing::debug!(?error, "local active context publication refused");
        }
        Ok(())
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
            || !matches!(&route.placement, super::super::ProjectPlacement::Local { control, compatibility_owner: None, .. } if Arc::ptr_eq(control, &host.control))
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
            if self
                .client_exiting
                .load(std::sync::atomic::Ordering::SeqCst)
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
    #[allow(dead_code, reason = "prepared target, activated in 7.3c/7.6")]
    pub(crate) async fn detach_local_home(&self) {
        drop(self.local_home.lock().await.take());
    }
}

/// Native window/renderer handlers keep their existing synchronous arrival
/// order and never wait for host IO on the main thread. The asynchronous
/// publisher resolves the latest aggregate after acquiring its delivery lock.
pub(crate) fn schedule_active_context_publication(app: &AppHandle) {
    if !app
        .try_state::<RemoteRoutes>()
        .is_some_and(|routes| routes.is_client_only())
    {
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
