//! Watches and notifications for the current project window.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use svode_runtime::channel::{ChannelClient, RequestAddress, SignalNotification};
use svode_runtime::signals::SignalScope;
use svode_runtime::{Capability, RuntimeError};
use tauri::{AppHandle, Manager};

use super::client::RECONNECT_INTERVAL;
use super::status::{ConnectionFailure, ConnectionPhase};
use super::{RemoteProject, RemoteRoutes, channel_error};
use crate::runtime::RuntimeSignals;

impl RemoteProject {
    pub(in crate::runtime) fn matches_scope(&self, scope: &SignalScope) -> bool {
        match scope {
            SignalScope::Project { project } | SignalScope::Space { project, .. } => {
                self.contains(Path::new(project))
            }
            SignalScope::Host => false,
            SignalScope::ExecutionHost => true,
        }
    }

    pub(super) async fn set_channel_interest(
        &self,
        client: &ChannelClient,
        target: RequestAddress,
        capability: Capability,
        enabled: bool,
    ) -> Result<(), svode_runtime::channel::ChannelError> {
        if client.hello().capabilities.contains(&capability) {
            client
                .set_signal_interest(target.clone(), capability, enabled)
                .await?;
        }
        let companions: &[Capability] = match capability {
            Capability::Pages => &[
                Capability::Git,
                Capability::Attachments,
                Capability::Actors,
                Capability::AgentContext,
                Capability::RoutineDefinitions,
                Capability::Storage,
                Capability::PersonalViewQuery,
            ],
            Capability::ProjectDetails => &[
                Capability::ContentSource,
                Capability::Git,
                Capability::AppProcess,
                Capability::Actors,
                Capability::AgentContext,
                Capability::RoutineDefinitions,
                Capability::Storage,
                Capability::Navigation,
                Capability::PersonalViewQuery,
            ],
            Capability::DeviceAgents => &[Capability::Mcp, Capability::Variables],
            _ => &[],
        };
        for &companion in companions {
            // The prepared own-installation Home connection delivers
            // Variables to all local windows, independent of project routes.
            if companion == Capability::Variables && self.is_prepared_local() {
                continue;
            }
            if client.hello().capabilities.contains(&companion) {
                client
                    .set_signal_interest(target.clone(), companion, enabled)
                    .await?;
            }
        }
        Ok(())
    }

    pub(in crate::runtime) async fn set_interest(
        &self,
        scope: SignalScope,
        enabled: bool,
    ) -> Result<(), RuntimeError> {
        if !enabled {
            let mut state = self.state.lock().await;
            if let Some((target, capability)) = state.scopes.remove(&scope)
                && capability != Capability::ProjectDetails
                && !state.watches.values().any(|(watch, _)| *watch == target)
                && let Some(client) = state.client.as_ref().filter(|client| !client.is_closed())
            {
                self.set_channel_interest(client, target, capability, false)
                    .await
                    .map_err(channel_error)?;
            }
            return Ok(());
        }
        let target = match &scope {
            SignalScope::Project { project } if self.is_root(Path::new(project)) => {
                (self.project_target(), Capability::ProjectDetails)
            }
            SignalScope::Space { project, space } if self.is_root(Path::new(project)) => {
                (self.space_target(Path::new(space))?, Capability::Pages)
            }
            SignalScope::ExecutionHost => (RequestAddress::Host, Capability::DeviceAgents),
            _ => return Err(RuntimeError::AddressDenied),
        };
        let client = self.connect(None).await?;
        let mut state = self.state.lock().await;
        self.require_client(&state, &client)?;
        self.set_channel_interest(&client, target.0.clone(), target.1, true)
            .await
            .map_err(channel_error)?;
        state.scopes.insert(scope, target);
        Ok(())
    }

    pub(super) async fn watch_space(
        &self,
        target: RequestAddress,
        params: Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        let client = self.connect(None).await?;
        let mut state = self.state.lock().await;
        self.require_client(&state, &client)?;
        let space = self
            .space_path(&target)
            .ok_or(RuntimeError::AddressDenied)?;
        self.set_channel_interest(&client, target.clone(), Capability::Pages, true)
            .await
            .map_err(channel_error)?;
        let watch_files = params
            .get("watchFiles")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        client
            .call(target.clone(), "watch_space", params)
            .await
            .map_err(channel_error)?;
        state.watches.insert(space, (target, watch_files));
        Ok(Value::Null)
    }

    pub(super) async fn unwatch_space(&self, path: &Path) -> Result<Value, RuntimeError> {
        let local;
        let space = if self.is_external() {
            path.to_str().ok_or(RuntimeError::AddressDenied)?
        } else {
            local = self.root.join(self.relative(path)?);
            local.to_str().ok_or(RuntimeError::AddressDenied)?
        };
        let mut state = self.state.lock().await;
        if let Some((target, _)) = state.watches.remove(space)
            && let Some(client) = state.client.as_ref().filter(|client| !client.is_closed())
        {
            client
                .call(target.clone(), "unwatch_space", Map::new())
                .await
                .map_err(channel_error)?;
            if !state.scopes.values().any(|(scope, _)| *scope == target) {
                self.set_channel_interest(client, target, Capability::Pages, false)
                    .await
                    .map_err(channel_error)?;
            } else {
                // The explicit scope remains passively interested in files.
                client
                    .call(
                        target,
                        "watch_space",
                        Map::from_iter([("watchFiles".into(), json!(false))]),
                    )
                    .await
                    .map_err(channel_error)?;
            }
        }
        Ok(Value::Null)
    }

    pub(super) fn space_path(&self, target: &RequestAddress) -> Option<String> {
        match target {
            RequestAddress::Space {
                project,
                space_id: None,
            } if *project == self.address => Some(self.root.to_string_lossy().into_owned()),
            RequestAddress::Space {
                project,
                space_id: Some(id),
            } if *project == self.address => self.spaces.lock().unwrap().get(id).cloned(),
            _ => None,
        }
    }

    pub(crate) fn relay(self: &Arc<Self>, app: &AppHandle, label: &str) {
        let mut stop = self.stopped.subscribe();
        let remote = Arc::clone(self);
        let current = Arc::clone(self);
        let app = app.clone();
        let label = label.to_owned();
        tokio::spawn(async move {
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => {},
                _ = remote.relay_signals(move |mut signal| {
                    if let Some(session) = current.copy_session() {
                        signal["copySession"] = json!(session);
                    }
                    let routes = app.state::<RemoteRoutes>();
                    // A response from a window's retired route is never delivered.
                    let _ = routes.with_current(&label, &current, || {
                        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                        if routes.is_client_only()
                            && current.is_prepared_local()
                            // A fast channel replacement can preserve the connection
                            // phase; its existing hydration refresh is still evidence.
                            && matches!(signal["name"].as_str(), Some("runtime:connection" | "runtime:refresh"))
                            && app.state::<crate::mcp::active::ActiveProjectState>()
                                .refresh_prepared_route(&label, &current)
                        {
                            super::local::schedule_active_context_publication(&app);
                        }
                        if signal["name"] == "content:web-changed" {
                            use tauri::Emitter;
                            let _ = app.emit_to(&label, crate::apps::WEB_SOURCE_CHANGED_EVENT, signal["payload"].clone());
                        } else {
                            app.state::<RuntimeSignals>().deliver_remote(&label, signal);
                        }
                    });
                }) => {},
            }
        });
    }

    pub(super) async fn relay_signals(&self, deliver: impl Fn(Value)) {
        let mut previous: Option<Arc<ChannelClient>> = None;
        let mut manual = self.manually_paused.subscribe();
        loop {
            if self.live().is_err() {
                return;
            }
            let phase = *manual.borrow_and_update();
            if let Some(phase) = phase {
                self.publish_connection_state(phase, None, None, &deliver);
                let _ = manual.changed().await;
                continue;
            }
            let client = match self.connect(None).await {
                Ok(client) => client,
                Err(error) => {
                    if manual.has_changed().unwrap_or(false) {
                        continue;
                    }
                    if self.uses_connection_recovery() {
                        let state = self.state.lock().await;
                        if let Some(failure) = state.reconnect.failure() {
                            self.publish_connection_state(
                                failure.phase,
                                None,
                                failure.diagnostic.as_deref(),
                                &deliver,
                            );
                        }
                        let deadline = state.reconnect.next_attempt();
                        let still_failed = state.reconnect.failure().is_some();
                        drop(state);
                        match deadline {
                            Some(deadline) => tokio::select! {
                                _ = tokio::time::sleep_until(deadline) => {},
                                _ = self.reconnect_wake.notified() => {},
                            },
                            None if still_failed => self.reconnect_wake.notified().await,
                            None => {}
                        }
                    } else {
                        self.publish_connection_state(error.into(), None, None, &deliver);
                        tokio::time::sleep(RECONNECT_INTERVAL).await;
                    }
                    continue;
                }
            };
            let phase = if previous
                .as_ref()
                .is_some_and(|old| old.hello().instance_id != client.hello().instance_id)
            {
                ConnectionPhase::Restarted
            } else {
                ConnectionPhase::Connected
            };
            {
                let state = self.state.lock().await;
                if self.require_client(&state, &client).is_err() {
                    continue;
                }
                self.publish_connection_state(
                    phase,
                    Some(&client.hello().machine.name),
                    None,
                    &deliver,
                );
                if previous
                    .as_ref()
                    .is_some_and(|old| !Arc::ptr_eq(old, &client))
                {
                    // Hydration re-declared the interests before reading
                    // snapshots. Only the current generation may request a
                    // refresh of the renderer.
                    deliver(self.refresh_for(&state));
                }
                previous = Some(client.clone());
            }
            while let Ok(signal) = client.next_signal().await {
                if matches!(&signal, SignalNotification::Changed { address, name, .. } if address == &self.project_target() && name == "project:retired")
                {
                    let mut state = self.state.lock().await;
                    if self.require_client(&state, &client).is_ok() {
                        state
                            .reconnect
                            .failed(ConnectionFailure::hydration(RuntimeError::AddressDenied));
                        client.disconnect();
                    }
                    break;
                }
                if let Some(signal) = self.translate(&client, signal).await {
                    let state = self.state.lock().await;
                    if self.require_client(&state, &client).is_ok() {
                        deliver(signal);
                    }
                }
            }
            let mut state = self.state.lock().await;
            if !state
                .client
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, &client))
                || self.live().is_err()
            {
                continue;
            }
            if self.uses_connection_recovery() && state.reconnect.failure().is_none() {
                // Even channels that close immediately after hydration
                // must not create a hot retry loop.
                state
                    .reconnect
                    .failed(ConnectionFailure::from(RuntimeError::RuntimeUnavailable));
            }
            self.publish_connection_state(ConnectionPhase::Reconnecting, None, None, &deliver);
        }
    }

    fn refresh_for(&self, state: &super::Connected) -> Value {
        let mut spaces: std::collections::BTreeSet<String> =
            self.spaces.lock().unwrap().values().cloned().collect();
        spaces.extend(state.watches.keys().cloned());
        json!({
            "name": "runtime:refresh",
            "payload": { "projectPath": self.root, "spaces": spaces }
        })
    }

    pub(super) async fn translate(
        &self,
        client: &ChannelClient,
        signal: SignalNotification,
    ) -> Option<Value> {
        let SignalNotification::Changed {
            address,
            name,
            mut evidence,
        } = signal
        else {
            {
                let state = self.state.lock().await;
                let active = state.client.as_ref()?;
                if !std::ptr::eq(active.as_ref(), client) {
                    return None;
                }
                self.require_client(&state, active).ok()?;
                self.release_web_content();
            }
            self.reload_spaces(client).await?;
            let state = self.state.lock().await;
            let active = state.client.as_ref()?;
            if !std::ptr::eq(active.as_ref(), client) {
                return None;
            }
            self.require_client(&state, active).ok()?;
            return Some(self.refresh_for(&state));
        };
        if name == "content:web-changed" {
            if address != self.project_target()
                || !self.receive_web_signal(
                    evidence["capabilityToken"].as_str()?,
                    client,
                    evidence["invalid"].as_bool()?,
                )
            {
                return None;
            }
            return Some(json!({"name":name,"payload":evidence}));
        }
        if address == RequestAddress::Host
            && matches!(
                name.as_str(),
                "agents:enabled-changed"
                    | "agents:custom-changed"
                    | "mcp:status-changed"
                    | "app-settings:variables-changed"
            )
        {
            // The retained own-installation Home channel already relays
            // installation-wide invalidations; only external copies relay here.
            return (!self.is_prepared_local()).then(|| json!({ "name": name, "payload": null }));
        }
        if matches!(
            name.as_str(),
            "actors:invalidated"
                | "agent-actors:invalidated"
                | "agent-context:changed"
                | "routines:invalidated"
        ) {
            let host_project = evidence["projectPath"].as_str()?.to_owned();
            if name == "actors:invalidated" {
                self.scope_repository(&mut evidence);
            } else if name == "agent-actors:invalidated" {
                let key = self
                    .scope_host_artifact(&host_project, evidence["ownerPath"].as_str()?)
                    .ok()?;
                evidence["ownerPath"] = json!(key);
            } else {
                let key = self
                    .scope_host_artifact(&host_project, evidence["spacePath"].as_str()?)
                    .ok()?;
                evidence["spacePath"] = json!(key);
            }
            evidence["projectPath"] = json!(self.root);
            return Some(json!({ "name": name, "payload": evidence }));
        }
        if name == "app-process:changed" && address == self.project_target() {
            let owner = self.artifact_key(evidence["ownerPath"].as_str()?).ok()?;
            return Some(json!({
                "name": name,
                "payload": {"projectPath": self.root, "ownerDirectory": owner}
            }));
        }
        if matches!(
            name.as_str(),
            "navigation:changed" | "personal-view:changed"
        ) && address == self.project_target()
        {
            return Some(json!({"name":name, "payload":{"projectPath":self.root}}));
        }
        if name == "space:lfs_state_changed" && address == self.project_target() {
            let mut payload = evidence["status"].take();
            let id = evidence["spaceId"].as_str();
            payload["spaceId"] = match id {
                Some(id) if self.is_external() => json!(super::space_key(&self.address, id)),
                Some(id) => json!(id),
                None => Value::Null,
            };
            payload["projectPath"] = json!(self.root);
            return Some(json!({ "name": name, "payload": payload }));
        }
        if name == "space:assets_changed" {
            let space = if address == self.project_target() {
                let key = self.artifact_key(evidence["relativePath"].as_str()?).ok()?;
                let target = self.space_target(Path::new(&key)).ok()?;
                self.space_path(&target)?
            } else {
                self.space_path(&address)?
            };
            return Some(
                json!({ "name": name, "payload": { "projectPath": self.root, "space": space } }),
            );
        }
        if matches!(
            name.as_str(),
            "git:committed"
                | "git:auto-version"
                | "git:sync-state"
                | "git:publication"
                | "space:dirty"
                | "space:synced"
        ) {
            self.scope_git_evidence(&mut evidence).ok()?;
            if name == "space:synced"
                && self.is_external()
                && let Some(id) = evidence["spaceId"].as_str()
            {
                evidence["spaceId"] = json!(super::space_key(&self.address, id));
            }
            return Some(json!({"name":name,"payload":evidence}));
        }
        if name == "git-identity:global-changed"
            && address == RequestAddress::Host
            && !self.is_external()
            && !self.is_prepared_local()
        {
            return Some(json!({"name":name,"payload":null}));
        }
        if address == RequestAddress::Host && name == "git:repository-access-changed" {
            evidence["repositoryId"].as_str()?;
            self.scope_repository(&mut evidence);
        } else if let Some(space) = self.space_path(&address) {
            if name == "attachments:invalidated" {
                evidence["spacePath"] = json!(space);
                evidence["projectPath"] = json!(self.root);
            } else {
                evidence["space"] = json!(space);
            }
        } else if address == self.project_target() {
            match name.as_str() {
                "spaces:list_changed" => {
                    self.reload_spaces(client).await?;
                    evidence["projectPath"] = json!(self.root);
                }
                "space:added" | "space:removed" | "space:status_changed" => {
                    self.reload_spaces(client).await?;
                    evidence["projectPath"] = json!(self.root);
                    if name == "space:added" {
                        let id = evidence["spaceId"].as_str()?;
                        evidence["spacePath"] = json!(self.spaces.lock().unwrap().get(id)?);
                    }
                    if self.is_external() {
                        let id = evidence["spaceId"].as_str()?;
                        evidence["spaceId"] = json!(super::space_key(&self.address, id));
                    }
                }
                _ => return None,
            }
        } else {
            return None;
        }
        Some(json!({ "name": name, "payload": evidence }))
    }

    async fn reload_spaces(&self, client: &ChannelClient) -> Option<()> {
        let mut spaces = client
            .call(self.project_target(), "list_spaces", Map::new())
            .await
            .ok()?;
        let state = self.state.lock().await;
        let active = state
            .client
            .as_ref()
            .filter(|active| std::ptr::eq(active.as_ref(), client))?;
        self.require_client(&state, active).ok()?;
        self.install_spaces(&mut spaces).ok()
    }
}
