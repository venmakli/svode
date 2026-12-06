//! Prepared app-level Home connection. Its lifetime is independent of
//! project windows and never starts the scheduler in the client.

use std::sync::{Arc, Mutex};

use serde_json::{Map, json};
use svode_runtime::channel::{RequestAddress, SignalNotification};
use svode_runtime::git::GitSignal;
use svode_runtime::lifecycle::local_automation::SET_LOCAL_AUTOMATION_HOLD;
use svode_runtime::signals::{DeviceAgentSignal, ProjectSignal, Signal, VariablesChange};
use svode_runtime::{Capability, RuntimeError};

use super::{LocalHostIntent, LocalHostRoute};
use crate::runtime::remote::{RemoteRoutes, channel_error, decode};

/// One retained channel and one signal reader, owned for the Desktop
/// lifetime. The synchronous delivery fence prevents late notifications
/// after this connection has been replaced or explicitly detached.
pub(in crate::runtime::remote) struct LocalHomeConnection {
    host: Arc<LocalHostRoute>,
    relay: tokio::task::JoinHandle<()>,
    deliverable: Arc<Mutex<bool>>,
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
        });
        Ok(())
    }

    /// Full client detach/Quit releases the host connection independently
    /// of project-window retargets. Never send Stop from this boundary.
    #[allow(dead_code, reason = "prepared target, activated in 7.3c/7.6")]
    pub(crate) async fn detach_local_home(&self) {
        drop(self.local_home.lock().await.take());
    }
}
