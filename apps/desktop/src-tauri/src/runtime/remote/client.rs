//! Typed channel calls, reconnect admission and mutation recovery.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::project_keys::NavigationKeys;
use serde_json::{Map, Value, json};
use svode_client::outcomes::{self, Body, Check, Mode, ReadBack};
use svode_client::project::Project;
use svode_client::{management::Removal, session::Session};
use svode_core::space_config::SpaceConfig;
use svode_protocol::{
    Capability, OperationKey, OperationOutcome, RequestAddress, RuntimeError,
    routing::{OperationRouting, TargetAddress, operations},
    stream::PositionedItem,
};
use svode_runtime::channel::{ChannelClient, ChannelError};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use svode_runtime::local::control::ControlError;
use svode_runtime::stream::Stream;

use crate::AppError;

use super::{
    Connected, ProjectPlacement, RemoteProject, channel_error, decode, remote_open_error,
    status::{ConnectionFailure, elapsed},
};
use crate::runtime::copy_address::{related_key, un_related_key};

pub(super) const RECONNECT_INTERVAL: Duration = Duration::from_millis(250);
pub(super) const OUTCOME_TIMEOUT: Duration = Duration::from_secs(3);

impl RemoteProject {
    /// Deletion is host registry management and must not open the project
    /// or create a new service approval just to remove its registration.
    pub(in crate::runtime) async fn remove_saved_project(
        &self,
        delete_files: bool,
        check_only: bool,
        package: &tauri::PackageInfo,
    ) -> Result<Value, RuntimeError> {
        let channel = self.connect_channel(None).await.map_err(|error| {
            if matches!(error.error, RuntimeError::RuntimeUnavailable) {
                RuntimeError::RemoteConnectionUnavailable
            } else {
                error.error
            }
        })?;
        let removal = Removal::bind(channel.hello(), &self.address)?;
        if check_only {
            return Self::check_removal(&removal, &channel).await;
        }
        let params = removal.external_params(channel.hello(), delete_files, || {
            channel
                .hello()
                .build
                .parse()
                .ok()
                .is_some_and(|build| std::cmp::Ord::cmp(&build, &package.version).is_lt())
        })?;
        match channel
            .call(RequestAddress::Host, "delete_project", params)
            .await
        {
            Ok(_) => Ok(Value::Null),
            Err(ChannelError::Closed | ChannelError::UnexpectedReply) => {
                // Never replay the destructive request. A fresh authenticated
                // host registry read can confirm absence, not a pending or
                // failed filesystem mutation.
                let Ok(reader) = self.connect_channel(None).await else {
                    return Err(RuntimeError::OperationOutcomeUnknown);
                };
                Self::check_removal(&removal, &reader)
                    .await
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)
            }
            Err(error) => Err(channel_error(error)),
        }
    }

    async fn check_removal(
        removal: &Removal<'_>,
        channel: &ChannelClient,
    ) -> Result<Value, RuntimeError> {
        use svode_protocol::routing::names::LIST_OPERATION;
        use svode_runtime::project_open::KnownProject;
        removal.reader(channel.hello())?;
        let records: Vec<KnownProject> = decode(
            channel
                .call(RequestAddress::Host, LIST_OPERATION, Map::new())
                .await
                .map_err(channel_error)?,
        )?;
        removal.verify(records.iter().map(|record| &record.address))?;
        Ok(Value::Null)
    }

    pub(crate) async fn config(&self) -> Result<SpaceConfig, AppError> {
        let client = self.connect().await.map_err(remote_open_error)?;
        let config = client
            .call(self.root_target(), "get_space_config", Map::new())
            .await
            .map_err(|error| remote_open_error(channel_error(error)))?;
        decode(config).map_err(remote_open_error)
    }

    pub(super) async fn connect(&self) -> Result<Arc<ChannelClient>, RuntimeError> {
        self.can_connect()?;
        let mut state = self.state.lock().await;
        self.can_connect()?;
        let mut access = self.access.subscribe();
        state.synchronize(&access.borrow_and_update())?;
        if let Some(client) = state.client.as_ref().filter(|client| !client.is_closed()) {
            return Ok(client.clone());
        }
        state.session.admit_join(elapsed(), state.metadata_only)?;
        let mut stop = self.stopped.subscribe();
        // Keep connection setup and subscription replay out of the future
        // carried by every call on an already connected project.
        let attempt = Box::pin(async {
            let client = self.connect_channel(state.client.as_deref()).await?;
            self.install_channel(&mut state, client)
                .await
                .map_err(ConnectionFailure::hydration)
        });
        let result = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable.into()),
            _ = access.changed() => return Err(RuntimeError::RemoteConnectionUnavailable),
            result = attempt => result,
        };
        result.map_err(|error| state.session.recovery.failed(error, elapsed()))
    }

    /// An explicitly authenticated saved-machine channel repairs this same
    /// window route; it never opens a new copy or resets its interests.
    pub(crate) async fn restore_channel(&self, channel: ChannelClient) -> Result<(), RuntimeError> {
        if !self.is_external() {
            return Err(RuntimeError::AddressDenied);
        }
        self.restore_admitted_channel(channel).await
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) async fn restore_selected_local_channel(
        &self,
        channel: ChannelClient,
    ) -> Result<(), RuntimeError> {
        if !self.is_prepared_local() {
            return Err(RuntimeError::AddressDenied);
        }
        self.restore_admitted_channel(channel).await
    }

    async fn restore_admitted_channel(&self, channel: ChannelClient) -> Result<(), RuntimeError> {
        self.can_connect()?;
        let mut state = self.state.lock().await;
        self.can_connect()?;
        let mut access = self.access.subscribe();
        state.synchronize(&access.borrow_and_update())?;
        state.session.validate(&self.address, channel.hello())?;
        if state
            .client
            .as_ref()
            .is_some_and(|client| !client.is_closed())
            && state.session.already_connected(channel.hello())
        {
            // The background attempt already restored the route. Retire the
            // extra interactive channel without disturbing its subscriptions.
            channel.disconnect();
            return Ok(());
        }
        // A different authenticated instance is authoritative even if the
        // old transport has not yet delivered EOF. Do not leave old reads
        // or signals admitted if hydrating its replacement fails.
        state.retire_channel();
        let mut stop = self.stopped.subscribe();
        let result = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable),
            _ = access.changed() => return Err(RuntimeError::RemoteConnectionUnavailable),
            result = self.install_channel(&mut state, channel) => result,
        };
        if let Err(error) = &result {
            state
                .session
                .recovery
                .failed(ConnectionFailure::hydration(error.clone()), elapsed());
        }
        self.reconnect_wake.notify_one();
        result.map(|_| ())
    }

    /// A short-lived local metadata route skips operational hydration and
    /// project interests: its registered source may have no operational store.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) async fn install_metadata_channel(
        &self,
        client: ChannelClient,
    ) -> Result<(), RuntimeError> {
        self.can_connect()?;
        if !self.is_prepared_local() {
            return Err(RuntimeError::AddressDenied);
        }
        let mut state = self.state.lock().await;
        if state.client.is_some() {
            return Err(RuntimeError::AddressDenied);
        }
        state.session.install(&self.address, client.hello())?;
        state.metadata_only = true;
        self.connection_state.lock().unwrap().capabilities = client.hello().capabilities.clone();
        state.client = Some(Arc::new(client));
        Ok(())
    }

    pub(super) async fn install_channel(
        &self,
        state: &mut Connected,
        client: ChannelClient,
    ) -> Result<Arc<ChannelClient>, RuntimeError> {
        if self.uses_connection_recovery() {
            tokio::time::timeout(Duration::from_secs(15), self.hydrate_channel(state, client))
                .await
                .unwrap_or(Err(RuntimeError::RuntimeUnavailable))
        } else {
            self.hydrate_channel(state, client).await
        }
    }

    async fn hydrate_channel(
        &self,
        state: &mut Connected,
        client: ChannelClient,
    ) -> Result<Arc<ChannelClient>, RuntimeError> {
        let hello = client.hello();
        state.session.validate_project(&self.address, hello)?;
        let confirmed = self
            .apply_interests(&state.session.interests, &client, true)
            .await?;

        // Streams open after session/new or load. Opt in before either
        // can start an ACP process, including on an authenticated rejoin.
        if hello.capabilities.contains(&Capability::AgentDelegation)
            && hello
                .capabilities
                .contains(&Capability::AgentDelegationActivation)
        {
            client
                .call(
                    RequestAddress::Host,
                    "agent_runtime_enable_delegation",
                    Map::new(),
                )
                .await
                .map_err(channel_error)?;
        }
        if hello.capabilities.contains(&Capability::AgentSessions) {
            for runtime_id in state.catalogs.values_mut() {
                let replacement = client
                    .call(
                        RequestAddress::Host,
                        "agent_sessions_hold_catalog",
                        Map::new(),
                    )
                    .await
                    .map_err(channel_error)?;
                *runtime_id = decode(replacement)?;
            }
        }
        self.can_connect()?;
        if !state.session.current_access(&self.access.borrow()) {
            return Err(RuntimeError::RemoteConnectionUnavailable);
        }
        state.drafts.clear();
        state.session.install(&self.address, hello)?;
        state.session.interests.commit(confirmed);
        self.connection_state.lock().unwrap().capabilities = hello.capabilities.clone();
        let client = Arc::new(client);
        state.client = Some(client.clone());
        Ok(client)
    }

    async fn connect_channel(
        &self,
        previous: Option<&ChannelClient>,
    ) -> Result<ChannelClient, ConnectionFailure> {
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let _ = previous;
        let client = match &self.placement {
            ProjectPlacement::External { connector, .. } => (connector)().await?,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            ProjectPlacement::Local { control, .. } => match previous {
                Some(lost) => control.rejoin_after_loss(lost).await,
                None => control.join_only().await,
            }
            .map_err(|error| match error {
                ControlError::MachineChanged => ConnectionFailure::machine_changed(),
                error => super::local::control_error(error).into(),
            })?
            .ok_or_else(ConnectionFailure::stopped_local)?,
        };
        Session::verify_host(&self.address, client.hello())?;
        Ok(client)
    }

    pub(super) fn scope_repository(&self, value: &mut Value) {
        if self.is_external()
            && let Some(id) = value["repositoryId"].as_str()
        {
            value["repositoryId"] = json!(related_key(&self.address, "repository", id));
        }
    }

    pub(super) fn un_scope_related(
        &self,
        value: &mut Value,
        kind: &str,
    ) -> Result<(), RuntimeError> {
        if self.is_external() {
            let raw = un_related_key(
                &self.address,
                kind,
                value.as_str().ok_or(RuntimeError::AddressDenied)?,
            )?;
            *value = json!(raw);
        }
        Ok(())
    }

    fn scope_attachments_result(
        &self,
        value: &mut Value,
        requested_space: Option<&str>,
    ) -> Result<(), RuntimeError> {
        if !self.is_external() {
            return Ok(());
        }
        let owner = value.get_mut("owner").ok_or(RuntimeError::AddressDenied)?;
        let project = owner["projectPath"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        let space = owner["spacePath"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        let repo = owner["repositoryPath"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        if owner["spaceId"].as_str() != requested_space
            || (!owner["spaceId"].is_null() && !owner["spaceId"].is_string())
        {
            return Err(RuntimeError::AddressDenied);
        }
        let (space_key, id) = match owner["spaceId"].as_str() {
            None => (self.root.to_string_lossy().into_owned(), Value::Null),
            Some(id) => {
                let key = self
                    .spaces
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .ok_or(RuntimeError::AddressDenied)?;
                (key.clone(), json!(key))
            }
        };
        let repo_key = if repo == project {
            self.root.to_string_lossy().into_owned()
        } else if repo == space {
            space_key.clone()
        } else {
            return Err(RuntimeError::AddressDenied);
        };
        owner["repositoryPath"] = json!(repo_key);
        owner["projectPath"] = json!(self.root);
        owner["spacePath"] = json!(space_key);
        owner["spaceId"] = id;
        Ok(())
    }

    // Schemas store a portable registered Space id. The Desktop surface
    // uses a copy-scoped Space id so equal ids in two clones cannot collide.
    fn routed_target(
        &self,
        operation: &str,
        params: &Value,
    ) -> Result<(OperationRouting, RequestAddress), RuntimeError> {
        let (route, address) = svode_runtime::route_target(operation, params)?;
        Ok((route, Project(self).target(route, address)?))
    }

    pub(in crate::runtime) async fn call(
        self: &Arc<Self>,
        operation: &str,
        params: Value,
        stream: Option<Stream>,
    ) -> Result<Value, RuntimeError> {
        self.call_inner(operation, params, stream, None).await
    }

    /// Only the Desktop association owner may admit an inert foreign key.
    pub(in crate::runtime) async fn call_navigation(
        self: &Arc<Self>,
        operation: &str,
        params: Value,
        admission: &super::linked_sessions::NavigationAdmission,
    ) -> Result<Value, RuntimeError> {
        admission.require_request(&self.address, operation, &params)?;
        self.call_inner(operation, params, None, Some(admission))
            .await
    }

    async fn call_inner(
        self: &Arc<Self>,
        operation: &str,
        params: Value,
        stream: Option<Stream>,
        navigation: Option<&super::linked_sessions::NavigationAdmission>,
    ) -> Result<Value, RuntimeError> {
        if self.state.lock().await.metadata_only
            && !svode_runtime::project_open::registered_metadata_operation(operation)
        {
            return Err(RuntimeError::AddressDenied);
        }
        if operation == svode_protocol::routing::operations::read_page.name {
            let (_, RequestAddress::Space { space_id, .. }) =
                self.routed_target(operation, &params)?
            else {
                return Err(RuntimeError::AddressDenied);
            };
            let path = params["path"].as_str().ok_or(RuntimeError::AddressDenied)?;
            let mut stop = self.stopped.subscribe();
            return tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable),
                result = async {
                    let client = self.connect().await?;
                    self.read_page_on(&client, space_id, path).await
                } => result,
            };
        }
        // Paired copies keep the existing explicit process controls, not
        // the same-device open-or-launch workflow or its viewport.
        if operation.starts_with("app_local_view_")
            || (operation == "app_process_open_host" && self.is_external())
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        if operation == "git_close_version_groups" {
            let paths = params["spacePaths"]
                .as_array()
                .ok_or(RuntimeError::AddressDenied)?;
            let targets = paths
                .iter()
                .map(|path| {
                    self.space_target(Path::new(path.as_str().ok_or(RuntimeError::AddressDenied)?))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let (declaration, _) =
                svode_runtime::route_operation(operation, &params, |_, routing| (routing, ()))?;
            let Value::Object(original) = params else {
                return Err(RuntimeError::AddressDenied);
            };
            let mut stop = self.stopped.subscribe();
            return tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable),
                result = async {
                    for target in targets {
                        self.dispatch(operation, declaration, target, &mut original.clone(), None, None, None).await?;
                    }
                    Ok(Value::Null)
                } => result,
            };
        }
        if operation == "unwatch_space" {
            let space = params
                .get("space")
                .and_then(Value::as_str)
                .ok_or(RuntimeError::AddressDenied)?;
            return self.unwatch_space(Path::new(space)).await;
        }
        let (declaration, target) = self.routed_target(operation, &params)?;
        let Value::Object(mut params) = params else {
            return Err(RuntimeError::AddressDenied);
        };
        let mut stop = self.stopped.subscribe();
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable),
            result = self.dispatch(operation, declaration, target, &mut params, stream, navigation, None) => result.map_err(|mut error| {
                Project(self.as_ref()).settings_error(&mut error);
                if declaration.capability == Capability::Git
                    && let RuntimeError::Operation { evidence, .. } = &mut error
                    && self.scope_git_evidence(evidence).is_err()
                { return RuntimeError::AddressDenied; }
                error
            }),
        }
    }

    /// A previously admitted same-device App opening may issue a static
    /// WebSource only on its captured channel. Keep the normal R2 source
    /// binding/revalidation path, but never obtain another channel for it.
    pub(super) async fn issue_local_app_static_on(
        self: &Arc<Self>,
        client: &Arc<ChannelClient>,
        params: Value,
    ) -> Result<Value, RuntimeError> {
        if !self.is_prepared_local() || params["kind"] != "static_app" {
            return Err(RuntimeError::AddressDenied);
        }
        let operation = "content_source_web_issue";
        let (declaration, target) = self.routed_target(operation, &params)?;
        let Value::Object(mut params) = params else {
            return Err(RuntimeError::AddressDenied);
        };
        let mut stopped = self.stopped.subscribe();
        tokio::select! {
            biased;
            _ = stopped.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable),
            result = self.dispatch(operation,declaration,target,&mut params,None,None,Some(client)) => result,
        }
    }

    async fn dispatch(
        self: &Arc<Self>,
        operation: &str,
        declaration: OperationRouting,
        target: RequestAddress,
        params: &mut Map<String, Value>,
        stream: Option<Stream>,
        navigation: Option<&super::linked_sessions::NavigationAdmission>,
        admitted_client: Option<&Arc<ChannelClient>>,
    ) -> Result<Value, RuntimeError> {
        if declaration.channel_stream
            || (operation == "agent_runtime_queue_snapshot" && stream.is_some())
        {
            if declaration.capability == Capability::Git {
                return self
                    .git_transfer_subscription(operation, target, params, stream)
                    .await;
            }
            if declaration.capability == Capability::Terminals {
                return self
                    .terminal_subscription(operation, target, params, stream)
                    .await;
            }
            return self.activity(operation, params, stream).await;
        }
        // Releasing a connection-owned hold must work even if reconnect no
        // longer advertises the capability. It does not require a new call.
        if matches!(
            operation,
            "agent_sessions_release_catalog" | "agent_runtime_release_draft"
        ) {
            return self
                .agent_hold(operation, target, std::mem::take(params))
                .await;
        }
        if matches!(
            operation,
            "content_source_validate" | "content_source_revoke"
        ) {
            let token = params
                .get("capabilityToken")
                .and_then(Value::as_str)
                .ok_or(RuntimeError::AddressDenied)?;
            let binding = {
                let mut sources = self.content_sources.lock().unwrap();
                if sources.get(token).is_some_and(|binding| binding.session) {
                    return Err(RuntimeError::AddressDenied);
                }
                if operation == "content_source_revoke" {
                    sources.remove(token)
                } else {
                    sources.get(token).cloned()
                }
            };
            let Some(binding) = binding else {
                return if operation == "content_source_revoke" {
                    Ok(Value::Null)
                } else {
                    Err(RuntimeError::AddressDenied)
                };
            };
            if operation == "content_source_revoke" {
                binding.retired.send_replace(true);
            }
            if binding.client.is_closed() {
                return if operation == "content_source_revoke" {
                    Ok(Value::Null)
                } else {
                    Err(RuntimeError::RuntimeUnavailable)
                };
            }
            self.require_client(&*self.state.lock().await, &binding.client)?;
            let reply = binding
                .client
                .call(
                    target,
                    operation,
                    Map::from_iter([("capabilityToken".into(), json!(token))]),
                )
                .await
                .map_err(channel_error)?;
            if operation == "content_source_validate" {
                self.ensure_content_binding_current(token, &binding.client)
                    .await?;
            }
            return Ok(reply);
        }
        let client = if let Some(client) = admitted_client {
            self.require_client(&*self.state.lock().await, client)?;
            if client.is_closed() {
                return Err(RuntimeError::RuntimeUnavailable);
            }
            client.clone()
        } else {
            self.connect().await?
        };
        let delivery = {
            let state = self.state.lock().await;
            self.require_client(&state, &client)?;
            state
                .session
                .begin_call(client.hello(), &target, declaration)?
        };
        let project = Project(self.as_ref());
        if let Some(value) = project.personal_view(declaration)? {
            return Ok(value);
        }

        if declaration.capability == Capability::Terminals
            && let Some(pty) = params.get_mut("ptyId")
        {
            *pty =
                json!(self.un_scope_terminal_id(
                    &client,
                    pty.as_str().ok_or(RuntimeError::AddressDenied)?
                )?);
        }
        if declaration.capability == Capability::AgentSessions {
            self.un_scope_agent_call(&client, operation, params)?;
        }
        if matches!(
            operation,
            "content_source_session_issue"
                | "content_source_session_web_issue"
                | "content_source_session_html_preview"
        ) {
            self.un_scope_session_source_reference(&client, params)?;
        }
        if declaration.capability == Capability::Navigation {
            if let Some(admission) = navigation {
                // The channel may have joined asynchronously. Recheck the
                // exact association before the newly admitted write.
                admission.require_current()?;
            }
            project.navigation_params(
                params,
                &NavigationKeys {
                    project: self,
                    client: &client,
                    operation,
                    admission: navigation,
                },
            )?;
        }
        let standalone_space =
            project.settings_params(declaration, &target, params, &client.hello().capabilities)?;
        if declaration.capability == Capability::Git {
            if operation == "git_retry_parent"
                && !params["expectedParent"]
                    .as_str()
                    .is_some_and(|path| self.is_root(Path::new(path)))
            {
                return Err(RuntimeError::AddressDenied);
            }
            if operation == "git_set_remote"
                && self.is_external()
                && let Some(id) = params.get_mut("spaceId").filter(|value| !value.is_null())
            {
                let space =
                    self.space_target(Path::new(id.as_str().ok_or(RuntimeError::AddressDenied)?))?;
                if space != target {
                    return Err(RuntimeError::AddressDenied);
                }
                let RequestAddress::Space { space_id, .. } = space else {
                    return Err(RuntimeError::AddressDenied);
                };
                *id = json!(space_id);
            }
        }

        let progress_path = match operation {
            "git_clone_space" => params.get("targetPath"),
            "clone_missing_space" if self.is_external() => params.get("spaceId"),
            _ => None,
        }
        .cloned()
        .or_else(|| {
            if operation != "clone_missing_space" || self.is_external() {
                return None;
            }
            let id = params.get("spaceId")?.as_str()?;
            self.spaces.lock().unwrap().get(id).map(|path| json!(path))
        });
        project.params(declaration, params)?;
        project.channel_params(declaration, params)?;
        let prompt = if operation == "agent_runtime_queue" {
            let action = &mut params
                .get_mut("request")
                .ok_or(RuntimeError::AddressDenied)?["action"];
            let container = if action["kind"] == "send" {
                &mut action["source"]
            } else {
                action
            };
            container.pointer_mut("/message/parts")
        } else {
            params.get_mut("prompt")
        };
        if let Some(parts) = prompt.and_then(Value::as_array_mut) {
            for part in parts {
                if part["kind"] == "file" || part["type"] == "file" {
                    part["path"] = json!(self.relative_prompt_file(
                        part["path"].as_str().ok_or(RuntimeError::AddressDenied)?
                    )?);
                }
            }
        }
        match operation {
            "watch_space" => return self.watch_space(target, std::mem::take(params)).await,
            "agent_sessions_hold_catalog" | "agent_runtime_hold_draft" => {
                return self
                    .agent_hold(operation, target, std::mem::take(params))
                    .await;
            }
            _ => {}
        }

        if operation == "agent_runtime_start_session" {
            let state = self.state.lock().await;
            self.require_client(&state, &client)?;
            if let Some(hold) = params.get_mut("hold")
                && !hold.is_null()
            {
                let wire = hold
                    .as_u64()
                    .and_then(|id| state.drafts.get(&id))
                    .ok_or(RuntimeError::RuntimeUnavailable)?;
                *hold = json!(wire);
            }
        }

        let mut progress = if stream.is_some() && progress_path.is_some() {
            let id = uuid::Uuid::new_v4().to_string();
            let follower = client
                .follow(target.clone(), Capability::Spaces, id.clone(), None)
                .await
                .map_err(channel_error)?;
            params.insert("progressId".into(), json!(id));
            Some(follower)
        } else {
            None
        };
        let key = outcomes::key_for(declaration, params, || client.operation_key())?;
        let request = std::mem::take(params);
        let playback_source = operation == "content_source_issue"
            && matches!(
                request.get("kind").and_then(Value::as_str),
                Some("playback" | "playback_asset" | "skill_playback")
            );
        let attachment_space = (operation == "attachments_list")
            .then(|| {
                request
                    .get("spaceId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .flatten();
        // Only a CAS write needs its input after an interrupted delivery.
        let recovery = Body::capture(operation, &request);
        let opened_id = request
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let request_call = async {
            match key {
                Some(key) => {
                    client
                        .call_keyed(target.clone(), operation, request, key)
                        .await
                }
                None => client.call(target.clone(), operation, request).await,
            }
        };
        tokio::pin!(request_call);
        let reply = if let (Some(follower), Some(stream), Some(progress_path)) =
            (&mut progress, stream, progress_path)
        {
            loop {
                tokio::select! {
                    result = &mut request_call => break result,
                    item = follower.next() => match item {
                        Ok(Some(PositionedItem::Snapshot { mut value, .. } | PositionedItem::Delta { mut value, .. })) => {
                            if value.is_object() {
                                value["spacePath"] = progress_path.clone();
                                if !stream.send(value) { break request_call.await; }
                            }
                        }
                        Ok(Some(PositionedItem::Gap)) => {},
                        Ok(None) | Err(_) => break request_call.await,
                    }
                }
            }
        } else {
            request_call.await
        };
        let mut value = match reply {
            Ok(mut value) => {
                // An accepted pending shell belongs to the original copy even
                // if the window has detached since the reply. Its projection
                // only needs the original immutable host/instance evidence.
                if outcomes::original_handle(operation) {
                    let key = key.ok_or(RuntimeError::OperationOutcomeUnknown)?;
                    outcomes::require_attempt(operation, &value, key)?;
                    self.scope_terminal_result(&client, operation, &mut value)?;
                    return Ok(value);
                }
                let mut state = self.state.lock().await;
                self.require_client(&state, &client)?;
                state.session.deliver(delivery, Ok(()))?;
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                if declaration.capability == Capability::Mcp
                    && let ProjectPlacement::Local { control, .. } = &self.placement
                {
                    control.present_mcp_status(&mut value);
                }
                if declaration.capability == Capability::AgentSessions {
                    self.scope_agent_result(
                        &client,
                        &mut state,
                        operation,
                        &mut value,
                        opened_id.as_deref(),
                    )?;
                }
                self.scope_terminal_result(&client, operation, &mut value)?;
                self.project_result(declaration, &mut value)?;
                project.settings_result(
                    operation,
                    &mut value,
                    standalone_space.as_deref(),
                    client.hello().instance_id,
                )?;
                if declaration.capability == Capability::Navigation {
                    project.navigation_result(
                        operation,
                        &mut value,
                        &NavigationKeys {
                            project: self,
                            client: &client,
                            operation,
                            admission: navigation,
                        },
                    )?;
                }
                if matches!(
                    operation,
                    "content_source_issue" | "content_source_session_issue"
                ) {
                    if operation == "content_source_session_issue"
                        && (!value["sourceSpaceRelative"].is_null()
                            || !value["sourcePath"].is_null()
                            || value["displayName"]
                                .as_str()
                                .is_none_or(|name| name.is_empty() || name.contains(['/', '\\'])))
                    {
                        return Err(RuntimeError::AddressDenied);
                    }
                    if let Some(relative) = value["sourceSpaceRelative"].as_str() {
                        value["sourceSpacePath"] = json!(if relative == "." {
                            self.root_key()
                        } else {
                            self.artifact_key(relative)?
                        });
                    }
                    let token = value["capabilityToken"]
                        .as_str()
                        .ok_or(RuntimeError::AddressDenied)?
                        .to_owned();
                    let length = value["sizeBytes"]
                        .as_u64()
                        .ok_or(RuntimeError::AddressDenied)?;
                    let mime = value["mimeType"]
                        .as_str()
                        .unwrap_or("application/octet-stream")
                        .to_owned();
                    let family = value["family"].as_str();
                    let playback_source = if operation == "content_source_session_issue" {
                        matches!(family, Some("audio" | "video"))
                    } else {
                        playback_source
                    };
                    if playback_source {
                        if !matches!(family, Some("audio" | "video"))
                            || !svode_runtime::content_source::media::MediaFormat::supports_mime(
                                &mime, true,
                            )
                        {
                            return Err(RuntimeError::AddressDenied);
                        }
                    } else if mime != "application/octet-stream"
                        && !svode_runtime::content_source::media::MediaFormat::supports_mime(
                            &mime, false,
                        )
                    {
                        return Err(RuntimeError::AddressDenied);
                    }
                    self.content_sources.lock().unwrap().insert(
                        token,
                        super::ContentBinding {
                            client: client.clone(),
                            length,
                            mime,
                            playback: playback_source,
                            web: false,
                            session: operation == "content_source_session_issue",
                            web_parent: None,
                            revision: tokio::sync::watch::channel(0).0,
                            retired: tokio::sync::watch::channel(false).0,
                        },
                    );
                }
                if matches!(
                    operation,
                    "content_source_web_issue" | "content_source_session_web_issue"
                ) {
                    let token = value["capabilityToken"]
                        .as_str()
                        .ok_or(RuntimeError::AddressDenied)?
                        .to_owned();
                    let entry = value["entry"].as_str().ok_or(RuntimeError::AddressDenied)?;
                    if svode_core::git::path::normalize_repo_relative(
                        entry,
                        svode_core::git::path::RootMode::Reject,
                    )
                    .ok()
                    .as_deref()
                        != Some(entry)
                    {
                        return Err(RuntimeError::AddressDenied);
                    }
                    self.content_sources.lock().unwrap().insert(
                        token,
                        super::ContentBinding {
                            client: client.clone(),
                            length: 0,
                            mime: String::new(),
                            playback: false,
                            web: true,
                            session: operation == "content_source_session_web_issue",
                            web_parent: None,
                            revision: tokio::sync::watch::channel(0).0,
                            retired: tokio::sync::watch::channel(false).0,
                        },
                    );
                }
                if operation == "attachments_list" {
                    self.scope_attachments_result(&mut value, attachment_space.as_deref())?;
                }
                if declaration.capability == Capability::RepositoryAccess {
                    self.scope_repository(&mut value);
                }
                value
            }
            Err(ChannelError::Operation(mut error)) => {
                if !outcomes::original_handle(operation) {
                    let state = self.state.lock().await;
                    self.require_client(&state, &client)?;
                    state.session.deliver(delivery, Ok(()))?;
                }
                if declaration.capability != Capability::Git {
                    self.scope_access_error(&mut error);
                }
                return Err(error);
            }
            Err(ChannelError::Closed | ChannelError::UnexpectedReply) => {
                match outcomes::interrupted(
                    declaration,
                    key,
                    recovery,
                    self.uses_connection_recovery(),
                )? {
                    ReadBack::Key(key) => {
                        let mut result =
                            match self.recover_key(target.clone(), operation, key).await {
                                Err(
                                    RuntimeError::OperationOutcomeUnknown
                                    | RuntimeError::RuntimeUnavailable,
                                ) if outcomes::original_handle(operation)
                                    && self.uses_connection_recovery() =>
                                {
                                    return Err(RuntimeError::CreationOutcomeUnknown { key });
                                }
                                result => result?,
                            };
                        if declaration.capability == Capability::Terminals {
                            if outcomes::original_handle(operation) {
                                // recover_key proved the original instance; no
                                // second current-route connection is required.
                                self.scope_terminal_result(&client, operation, &mut result)?;
                            } else {
                                let recovered_client = self.connect().await?;
                                if recovered_client.hello().instance_id != key.instance_id {
                                    return Err(RuntimeError::OperationOutcomeUnknown);
                                }
                                self.scope_terminal_result(
                                    &recovered_client,
                                    operation,
                                    &mut result,
                                )?;
                            }
                        }
                        self.project_result(declaration, &mut result)?;
                        if declaration.capability == Capability::AgentSessions {
                            let client = self.connect().await?;
                            let mut state = self.state.lock().await;
                            self.require_client(&state, &client)?;
                            if client.hello().instance_id != key.instance_id {
                                return Err(RuntimeError::OperationOutcomeUnknown);
                            }
                            self.scope_agent_result(
                                &client,
                                &mut state,
                                operation,
                                &mut result,
                                opened_id.as_deref(),
                            )?;
                        }
                        project.settings_result(
                            operation,
                            &mut result,
                            standalone_space.as_deref(),
                            key.instance_id,
                        )?;
                        result
                    }
                    ReadBack::Body(body) => self.read_body_evidence(&target, body).await?,
                }
            }
            Err(error) => return Err(channel_error(error)),
        };
        if matches!(
            operation,
            "content_source_web_issue" | "content_source_session_web_issue"
        ) {
            // A host invalidation can precede the issue reply; the private
            // token notification cannot be bound until that reply arrives.
            // Re-prove the host's root after installation, before exposing it.
            let token = value["capabilityToken"]
                .as_str()
                .ok_or(RuntimeError::AddressDenied)?;
            self.validate_web_content(token).await?;
        }
        if let Some(key) = key {
            outcomes::require_attempt(operation, &value, key)?;
        }
        if declaration.capability == Capability::Git {
            self.scope_git_evidence(&mut value)?;
        }
        Ok(value)
    }

    pub(in crate::runtime) async fn retry_connection(&self) -> Result<(), RuntimeError> {
        self.state
            .lock()
            .await
            .session
            .recovery
            .retry_now(self.is_prepared_local());
        let result = self.connect().await.map(|_| ());
        self.reconnect_wake.notify_one();
        result
    }

    pub(in crate::runtime) async fn check_body(
        &self,
        params: Value,
    ) -> Result<Value, RuntimeError> {
        let operation = operations::write_page_body.name;
        let (_, target) = self.routed_target(operation, &params)?;
        let body = params
            .as_object()
            .and_then(|params| Body::capture(operation, params))
            .ok_or(RuntimeError::OperationOutcomeUnknown)?;
        let value = self.read_body_evidence(&target, body).await?;
        Ok(json!(OperationOutcome::Completed { value }))
    }

    pub(in crate::runtime) async fn check_creation(
        &self,
        operation: &str,
        params: Value,
        key: OperationKey,
    ) -> Result<Value, RuntimeError> {
        let check = Check::explicit(operation)?;
        if matches!(check, Check::Body | Check::Home) {
            return Err(RuntimeError::AddressDenied);
        }
        if check == Check::Terminal {
            outcomes::attempt(&params, key)?;
        }
        // A check carries only the original address fields. Never ask
        // the renderer to retain or resubmit a clone URL or write payload.
        let route = operations::lookup(operation).ok_or(RuntimeError::AddressDenied)?;
        let address = route.address(&params)?;
        if !matches!(
            address,
            TargetAddress::Project(_) | TargetAddress::Space { .. }
        ) {
            return Err(RuntimeError::AddressDenied);
        }
        let target = Project(self).target(route, address)?;
        let mut outcome = self
            .read_key(target, operation, key, Mode::Explicit)
            .await?;
        if let OperationOutcome::Completed { value } = &mut outcome {
            match check {
                Check::Terminal => {
                    outcomes::require_attempt(operation, value, key)
                        .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                    let client = self.connect().await?;
                    outcomes::admit_key(operation, key, client.hello().instance_id)?;
                    self.scope_terminal_result(&client, operation, value)?;
                }
                Check::Collection => {
                    self.project_result(route, value)?;
                }
                _ => {}
            }
        }
        Ok(json!(outcome))
    }

    pub(super) async fn recover_key(
        &self,
        target: RequestAddress,
        operation: &str,
        key: OperationKey,
    ) -> Result<Value, RuntimeError> {
        outcomes::recorded(
            self.read_key(target, operation, key, Mode::Automatic)
                .await?,
        )
    }

    async fn read_key(
        &self,
        target: RequestAddress,
        operation: &str,
        key: OperationKey,
        mode: Mode,
    ) -> Result<OperationOutcome, RuntimeError> {
        tokio::time::timeout(OUTCOME_TIMEOUT, async {
            loop {
                self.live()
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                if let Ok(client) = self.connect().await {
                    let read = {
                        let state = self.state.lock().await;
                        self.require_client(&state, &client)
                            .and_then(|_| {
                                state
                                    .session
                                    .read_outcome(client.hello(), &target, operation, key)
                            })
                            .map_err(|_| RuntimeError::OperationOutcomeUnknown)?
                    };
                    let outcome = client
                        .operation_outcome(read.address, read.operation, read.key)
                        .await;
                    let state = self.state.lock().await;
                    self.require_client(&state, &client)
                        .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                    if let Some(outcome) = mode.observe(outcome.ok()) {
                        return state
                            .session
                            .deliver(read.delivery, Ok(outcome))
                            .map_err(|_| RuntimeError::OperationOutcomeUnknown);
                    }
                }
                tokio::time::sleep(RECONNECT_INTERVAL).await;
            }
        })
        .await
        .unwrap_or(Err(RuntimeError::OperationOutcomeUnknown))
    }

    fn scope_access_error(&self, error: &mut RuntimeError) {
        if self.is_external()
            && let RuntimeError::Operation { code, evidence } = error
            && code == "repository_access_denied"
        {
            self.scope_repository(evidence);
            if let Some(blockers) = evidence["blockers"].as_array_mut() {
                for blocker in blockers {
                    self.scope_repository(blocker);
                }
            }
        }
    }

    async fn read_page_on(
        &self,
        client: &Arc<ChannelClient>,
        space_id: Option<String>,
        path: &str,
    ) -> Result<Value, RuntimeError> {
        let read = {
            let state = self.state.lock().await;
            self.require_client(&state, client)?;
            state
                .session
                .read_page(client.hello(), space_id, path.to_owned())?
        };
        let result = client
            .call(read.address, read.operation, read.params)
            .await
            .map_err(channel_error);
        let state = self.state.lock().await;
        self.require_client(&state, client)?;
        state
            .session
            .deliver(read.delivery, result)
            .map_err(|mut error| {
                self.scope_access_error(&mut error);
                error
            })
    }

    pub(super) async fn read_body_evidence(
        &self,
        target: &RequestAddress,
        body: Body,
    ) -> Result<Value, RuntimeError> {
        let (space_id, path) = body.read(target, &self.address)?;
        tokio::time::timeout(OUTCOME_TIMEOUT, async {
            loop {
                self.live()
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                if let Ok(client) = self.connect().await
                    && let Ok(current) = self.read_page_on(&client, space_id.clone(), path).await
                {
                    return body.reconcile(&current);
                }
                tokio::time::sleep(RECONNECT_INTERVAL).await;
            }
        })
        .await
        .unwrap_or(Err(RuntimeError::OperationOutcomeUnknown))
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod actor_projection_tests {
    use super::*;
    use svode_protocol::ProjectAddress;
    use svode_runtime::local::control::LocalControl;

    const ROOT: &str = r"C:\projects\Example";
    const OWNER: &str = r"\\?\C:\projects\Example";

    fn route() -> RemoteProject {
        RemoteProject::local(
            ROOT.into(),
            OWNER.into(),
            ProjectAddress {
                machine_id: uuid::Uuid::new_v4(),
                project_id: "example".into(),
            },
            Arc::new(LocalControl::new("unused", "test")),
        )
    }

    fn catalogue(project: &str, owner: &str) -> Value {
        json!({
            "projectPath": project,
            "resolution": {
                "actors": [{
                    "actor": { "id": "test", "name": "Test", "binding": {"participant":true} },
                    "ownerPath": owner,
                    "mode": null,
                    "version": "version"
                }],
                "diagnostics": []
            },
            "ownerFingerprints": {(owner): "version"},
            "bindableAgents": []
        })
    }

    #[test]
    fn projects_canonical_actor_owners_and_fingerprints_to_the_same_selected_copy() {
        let project = route();
        let child = format!(r"{OWNER}\Notes");
        let selected = Path::new(ROOT).join("Notes");
        let mut dto = catalogue(ROOT, &child);
        dto["ownerFingerprints"][OWNER] = json!("root");
        Project(&project)
            .settings_result("agent_actors_get", &mut dto, None, uuid::Uuid::nil())
            .unwrap();
        assert_eq!(dto["projectPath"], ROOT);
        assert_eq!(dto["resolution"]["actors"][0]["ownerPath"], json!(selected));
        assert_eq!(
            dto["ownerFingerprints"],
            json!({ (ROOT): "root", (selected.to_str().unwrap()): "version" })
        );
        assert_eq!(dto["resolution"]["actors"][0]["version"], "version");

        let mut preview = json!({
            "projectPath": ROOT,
            "references": [{"ownerPath": &child, "path": format!(r"{child}\.routines\test.md")}],
            "diagnostics": []
        });
        Project(&project)
            .settings_result(
                "agent_actors_preview_delete_references",
                &mut preview,
                None,
                uuid::Uuid::nil(),
            )
            .unwrap();
        assert_eq!(preview["references"][0]["ownerPath"], json!(selected));
        assert_eq!(
            preview["references"][0]["path"],
            json!(Path::new(ROOT).join("Notes/.routines/test.md"))
        );
    }

    #[test]
    fn a_selected_alias_uses_its_verified_canonical_root_without_merging_fingerprints() {
        let mut project = route();
        project.root = r"C:\projects\Shortcut".into();
        let mut dto = catalogue(ROOT, OWNER);
        Project(&project)
            .settings_result("agent_actors_get", &mut dto, None, uuid::Uuid::nil())
            .unwrap();
        assert_eq!(dto["projectPath"], project.root_key());
        assert_eq!(
            dto["resolution"]["actors"][0]["ownerPath"],
            project.root_key()
        );
        assert_eq!(
            dto["ownerFingerprints"],
            json!({ (project.root_key()): "version" })
        );

        let mut collision = catalogue(ROOT, OWNER);
        collision["ownerFingerprints"][ROOT] = json!("different");
        assert!(matches!(
            Project(&project).settings_result(
                "agent_actors_get",
                &mut collision,
                None,
                uuid::Uuid::nil()
            ),
            Err(RuntimeError::AddressDenied)
        ));
    }

    #[test]
    fn standalone_does_not_inherit_the_project_and_foreign_paths_are_rejected() {
        let project = route();
        let child = format!(r"{OWNER}\Notes");
        let selected = format!(r"{ROOT}\Notes");
        let mut dto = catalogue(&selected, &child);
        Project(&project)
            .settings_result(
                "agent_actors_get",
                &mut dto,
                Some(&selected),
                uuid::Uuid::nil(),
            )
            .unwrap();
        assert_eq!(
            dto["ownerFingerprints"],
            json!({ (selected.as_str()): "version" })
        );
        for (root, owner, space) in [
            (selected.as_str(), OWNER, Some(selected.as_str())),
            (ROOT, r"\\?\C:\projects\Example-2", None),
            (ROOT, r"\\?\D:\projects\Example", None),
            (ROOT, r"\\?\C:\projects\Example\..\Other", None),
            (r"C:\projects\Other", OWNER, None),
        ] {
            assert!(matches!(
                Project(&project).settings_result(
                    "agent_actors_get",
                    &mut catalogue(root, owner),
                    space,
                    uuid::Uuid::nil()
                ),
                Err(RuntimeError::AddressDenied)
            ));
        }
    }
}
