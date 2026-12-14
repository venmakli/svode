//! Typed channel calls, reconnect admission and mutation recovery.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use svode_core::space_config::SpaceConfig;
use svode_runtime::channel::{
    ChannelClient, ChannelError, OperationKey, OperationOutcome, PositionedItem, RequestAddress,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use svode_runtime::local::Placement;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use svode_runtime::local::{OwnerIdentity, control::ControlError};
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
type OwnerIdentity = ();
use svode_runtime::stream::Stream;
use svode_runtime::{Address, Capability, Kind, OperationRouting, Projection, RuntimeError, Scope};

use crate::AppError;

use super::{
    Connected, ProjectPlacement, RemoteProject, channel_error, decode, remote_open_error,
    status::{ConnectionFailure, ReconnectGate},
};
use crate::runtime::copy_address::{related_key, space_key, un_related_key};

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
        let (channel, _) = self.connect_channel(None, None).await.map_err(|error| {
            if matches!(error.error, RuntimeError::RuntimeUnavailable) {
                RuntimeError::RemoteConnectionUnavailable
            } else {
                error.error
            }
        })?;
        if check_only {
            return self.check_removal(&channel).await;
        }
        if !channel
            .hello()
            .capabilities
            .contains(&Capability::ProjectRemoval)
        {
            let update_host = channel
                .hello()
                .build
                .parse()
                .ok()
                .is_some_and(|build| std::cmp::Ord::cmp(&build, &package.version).is_lt());
            return Err(RuntimeError::RemoteCapabilityUnavailable { update_host });
        }
        match channel
            .call(
                RequestAddress::Host,
                "delete_project",
                Map::from_iter([
                    ("id".into(), json!(self.address.project_id)),
                    ("hostAddress".into(), json!(self.address)),
                    ("deleteFiles".into(), json!(delete_files)),
                ]),
            )
            .await
        {
            Ok(_) => Ok(Value::Null),
            Err(ChannelError::Closed | ChannelError::UnexpectedReply) => {
                // Never replay the destructive request. A fresh authenticated
                // host registry read can confirm absence, not a pending or
                // failed filesystem mutation.
                let Ok((reader, _)) = self.connect_channel(None, None).await else {
                    return Err(RuntimeError::OperationOutcomeUnknown);
                };
                self.check_removal(&reader)
                    .await
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)
            }
            Err(error) => Err(channel_error(error)),
        }
    }

    async fn check_removal(&self, channel: &ChannelClient) -> Result<Value, RuntimeError> {
        use svode_runtime::project_open::{KnownProject, LIST_OPERATION};
        let records: Vec<KnownProject> = decode(
            channel
                .call(RequestAddress::Host, LIST_OPERATION, Map::new())
                .await
                .map_err(channel_error)?,
        )?;
        if records.iter().any(|record| record.address == self.address) {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        Ok(Value::Null)
    }

    pub(crate) async fn config(&self) -> Result<SpaceConfig, AppError> {
        let client = self.connect(None).await.map_err(remote_open_error)?;
        let config = client
            .call(self.root_target(), "get_space_config", Map::new())
            .await
            .map_err(|error| remote_open_error(channel_error(error)))?;
        decode(config).map_err(remote_open_error)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn owner(&self) -> Result<OwnerIdentity, RuntimeError> {
        let ProjectPlacement::Local {
            canonical,
            compatibility_owner: Some(owner),
            ..
        } = &self.placement
        else {
            return Err(RuntimeError::AddressDenied);
        };
        let owner = owner.clone();
        let path = canonical.clone();
        let evidence = tokio::task::spawn_blocking(move || owner.project_owner(&path))
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)?
            .map_err(|error| {
                tracing::debug!(%error, "failed to verify separate project owner");
                RuntimeError::RuntimeUnavailable
            })?;
        evidence
            .filter(|owner| owner.placement == Placement::Standalone)
            .ok_or(RuntimeError::RuntimeUnavailable)
    }

    pub(super) async fn connect(
        &self,
        expected: Option<OwnerIdentity>,
    ) -> Result<Arc<ChannelClient>, RuntimeError> {
        self.can_connect()?;
        let mut state = self.state.lock().await;
        self.can_connect()?;
        if self
            .resume_pending
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            state.reconnect = ReconnectGate::default();
        }
        if let Some(client) = state.client.as_ref().filter(|client| !client.is_closed()) {
            return Ok(client.clone());
        }
        if state.metadata_only {
            return Err(RuntimeError::RuntimeUnavailable);
        }
        if self.uses_connection_recovery()
            && let Some(error) = state.reconnect.denied()
        {
            return Err(error);
        }
        let mut stop = self.stopped.subscribe();
        let mut pause = self.manually_paused.subscribe();
        let attempt = async {
            let (client, owner) = self
                .connect_channel(expected, state.client.as_deref())
                .await?;
            self.install_channel(&mut state, client, owner)
                .await
                .map_err(ConnectionFailure::hydration)
        };
        let result = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable.into()),
            _ = pause.wait_for(|paused| paused.is_some()) => Err(ConnectionFailure::ssh(super::ConnectionPhase::Disconnected, "Disconnected on this Desktop".into())),
            result = attempt => result,
        };
        match result {
            Ok(client) => {
                state.reconnect = ReconnectGate::default();
                Ok(client)
            }
            Err(error) if self.uses_connection_recovery() => Err(state.reconnect.failed(error)),
            Err(error) => Err(error.error),
        }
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
        if channel.hello().machine.id != self.address.machine_id
            || channel.hello().projection != Projection::Interface
        {
            return Err(RuntimeError::AddressDenied);
        }
        let mut state = self.state.lock().await;
        self.can_connect()?;
        if state
            .participant
            .is_some_and(|owner| owner != channel.hello().caller.participant_id)
        {
            return Err(RuntimeError::AddressDenied);
        }
        if state.client.as_ref().is_some_and(|client| {
            !client.is_closed() && client.hello().instance_id == channel.hello().instance_id
        }) {
            // The background attempt already restored the route. Retire the
            // extra interactive channel without disturbing its subscriptions.
            channel.disconnect();
            return Ok(());
        }
        // A different authenticated instance is authoritative even if the
        // old transport has not yet delivered EOF. Do not leave old reads
        // or signals admitted if hydrating its replacement fails.
        if let Some(previous) = state.client.take() {
            previous.disconnect();
        }
        let mut stop = self.stopped.subscribe();
        let mut pause = self.manually_paused.subscribe();
        let result = tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable),
            _ = pause.wait_for(|paused| paused.is_some()) => Err(RuntimeError::RemoteConnectionUnavailable),
            result = self.install_channel(&mut state, channel, None) => result,
        };
        match result {
            Ok(_) => {
                state.reconnect = ReconnectGate::default();
                self.reconnect_wake.notify_one();
                Ok(())
            }
            Err(error) => {
                state
                    .reconnect
                    .failed(ConnectionFailure::hydration(error.clone()));
                self.reconnect_wake.notify_one();
                Err(error)
            }
        }
    }

    /// A short-lived local metadata route skips operational hydration and
    /// project interests: its registered source may have no operational store.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) async fn install_metadata_channel(
        &self,
        client: ChannelClient,
    ) -> Result<(), RuntimeError> {
        self.can_connect()?;
        if !self.is_prepared_local()
            || client.hello().machine.id != self.address.machine_id
            || client.hello().projection != Projection::Interface
        {
            return Err(RuntimeError::AddressDenied);
        }
        let mut state = self.state.lock().await;
        if state.client.is_some() {
            return Err(RuntimeError::AddressDenied);
        }
        state.metadata_only = true;
        state.participant = Some(client.hello().caller.participant_id);
        self.connection_state.lock().unwrap().capabilities = client.hello().capabilities.clone();
        state.generation = state.generation.wrapping_add(1);
        state.client = Some(Arc::new(client));
        Ok(())
    }

    pub(super) async fn install_channel(
        &self,
        state: &mut Connected,
        client: ChannelClient,
        owner: Option<OwnerIdentity>,
    ) -> Result<Arc<ChannelClient>, RuntimeError> {
        if self.uses_connection_recovery() {
            tokio::time::timeout(
                Duration::from_secs(15),
                self.hydrate_channel(state, client, owner),
            )
            .await
            .unwrap_or(Err(RuntimeError::RuntimeUnavailable))
        } else {
            self.hydrate_channel(state, client, owner).await
        }
    }

    async fn hydrate_channel(
        &self,
        state: &mut Connected,
        client: ChannelClient,
        owner: Option<OwnerIdentity>,
    ) -> Result<Arc<ChannelClient>, RuntimeError> {
        let hello = client.hello();
        if state
            .participant
            .is_some_and(|owner| owner != hello.caller.participant_id)
        {
            return Err(RuntimeError::AddressDenied);
        }
        let project_target = self.project_target();
        if !hello.capabilities.contains(&Capability::ProjectDetails)
            || !hello.capabilities.contains(&Capability::Pages)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        // Membership changes can race this first read.
        self.set_channel_interest(
            &client,
            project_target.clone(),
            Capability::ProjectDetails,
            true,
        )
        .await
        .map_err(channel_error)?;
        if hello.capabilities.contains(&Capability::RepositoryAccess) {
            client
                .set_signal_interest(RequestAddress::Host, Capability::RepositoryAccess, true)
                .await
                .map_err(channel_error)?;
        }
        if !self.is_external()
            && !self.is_prepared_local()
            && hello.capabilities.contains(&Capability::Git)
        {
            client
                .set_signal_interest(RequestAddress::Host, Capability::Git, true)
                .await
                .map_err(channel_error)?;
        }
        let mut spaces = client
            .call(project_target, "list_spaces", Map::new())
            .await
            .map_err(channel_error)?;
        self.install_spaces(&mut spaces)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(owner) = owner
            && self.owner().await? != owner
        {
            return Err(RuntimeError::RuntimeRestarted);
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = owner;

        for (target, capability) in state.scopes.values() {
            let result = self
                .set_channel_interest(&client, target.clone(), *capability, true)
                .await;
            tolerate_gone_space(result)?;
        }
        for (target, watch_files) in state.watches.values() {
            let result = self
                .set_channel_interest(&client, target.clone(), Capability::Pages, true)
                .await;
            tolerate_gone_space(result)?;
            let result = client
                .call(
                    target.clone(),
                    "watch_space",
                    Map::from_iter([("watchFiles".into(), json!(watch_files))]),
                )
                .await
                .map(|_| ());
            tolerate_gone_space(result)?;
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
        state.drafts.clear();
        state.participant = Some(hello.caller.participant_id);
        self.connection_state.lock().unwrap().capabilities = hello.capabilities.clone();
        let client = Arc::new(client);
        state.generation = state.generation.wrapping_add(1);
        state.client = Some(client.clone());
        Ok(client)
    }

    async fn connect_channel(
        &self,
        expected: Option<OwnerIdentity>,
        previous: Option<&ChannelClient>,
    ) -> Result<(ChannelClient, Option<OwnerIdentity>), ConnectionFailure> {
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let _ = (expected, previous);
        let (client, owner) = match &self.placement {
            ProjectPlacement::External { connector, .. } => ((connector)().await?, None),
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            ProjectPlacement::Local {
                control,
                compatibility_owner,
                ..
            } => {
                let owner = {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if compatibility_owner.is_some() {
                        Some(self.owner().await?)
                    } else {
                        None
                    }
                    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                    {
                        let _ = compatibility_owner;
                        None
                    }
                };
                if expected.is_some() && expected != owner {
                    return Err(RuntimeError::RuntimeRestarted.into());
                }
                let client = match previous {
                    Some(lost) if self.is_prepared_local() => control.rejoin_after_loss(lost).await,
                    _ => control.join_only().await,
                }
                .map_err(|error| match error {
                    ControlError::MachineChanged => ConnectionFailure::machine_changed(),
                    error => super::local::control_error(error).into(),
                })?
                .ok_or_else(|| {
                    if self.is_prepared_local() {
                        ConnectionFailure::stopped_local()
                    } else {
                        RuntimeError::RuntimeUnavailable.into()
                    }
                })?;
                if owner.is_some_and(|owner| client.hello().instance_id != owner.instance_id) {
                    return Err(RuntimeError::AddressDenied.into());
                }
                (client, owner)
            }
        };
        let hello = client.hello();
        if self.uses_connection_recovery() && hello.machine.id != self.address.machine_id {
            return Err(ChannelError::Rejected(
                svode_runtime::channel::Rejection::MachineChanged {
                    expected: self.address.machine_id,
                    actual: hello.machine.id,
                },
            )
            .into());
        }
        if hello.machine.id != self.address.machine_id || hello.projection != Projection::Interface
        {
            return Err(RuntimeError::AddressDenied.into());
        }
        Ok((client, owner))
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

    fn scope_review(&self, review: &mut Value) {
        self.scope_repository(review);
        if let Some(path) = review["ownerPath"].as_str() {
            review["ownerPath"] = json!(related_key(&self.address, "actor-owner-review", path));
        }
    }

    fn scope_context_item(&self, item: &mut Value) -> Result<(), RuntimeError> {
        let id = item["id"].as_str().ok_or(RuntimeError::AddressDenied)?;
        item["id"] = json!(related_key(&self.address, "context-item", id));
        // A host path is evidence for display; any action that would use it as
        // a local filesystem path is fenced and uses the opaque item handle instead.
        if let Some(components) = item["components"].as_array_mut() {
            for component in components {
                self.scope_context_item(component)?;
            }
        }
        Ok(())
    }

    fn scope_routine_snapshot(&self, snapshot: &mut Value) {
        if let Some(id) = snapshot["owner"]["spaceId"].as_str() {
            snapshot["owner"]["spaceId"] = json!(if id == "root" {
                self.root_key()
            } else {
                space_key(&self.address, id)
            });
        }
    }

    fn scope_agent_actor_result(
        &self,
        value: &mut Value,
        standalone_space: Option<&str>,
    ) -> Result<(), RuntimeError> {
        // The catalogue presents projectPath without the verbatim prefix,
        // but canonical owner and reference paths can still carry it. This
        // is the host's syntax, even when the WebView runs on another OS.
        fn drive_absolute(path: &str) -> bool {
            matches!(path.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
        }
        fn catalogue_path(path: &str) -> &str {
            path.strip_prefix(r"\\?\")
                .filter(|rest| drive_absolute(rest))
                .unwrap_or(path)
        }
        let host_project = value["projectPath"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?
            .to_owned();
        if self.is_prepared_local() {
            // A selected alias can differ from the canonical drive path.
            // Check both host spellings against the already admitted route.
            let admitted = |path: &str| {
                standalone_space.map_or_else(
                    || self.is_root(Path::new(path)),
                    |space| self.scope_local_agent_path(path) == space,
                )
            };
            if !(admitted(&host_project)
                || drive_absolute(&host_project) && admitted(&format!(r"\\?\{host_project}")))
            {
                return Err(RuntimeError::AddressDenied);
            }
        }
        let scope = |path: &str| {
            let path = catalogue_path(path);
            if let Some(space) = standalone_space {
                // The owner is read as an independent catalogue (not inherited).
                return (path == host_project)
                    .then_some(space.to_owned())
                    .ok_or(RuntimeError::AddressDenied);
            }
            self.scope_host_artifact(&host_project, path)
        };
        for pointer in [
            "/resolution/actors",
            "/resolution/diagnostics",
            "/references",
            "/diagnostics",
        ] {
            if let Some(rows) = value.pointer_mut(pointer).and_then(Value::as_array_mut) {
                for row in rows {
                    if let Some(path) = row["ownerPath"].as_str() {
                        row["ownerPath"] = if pointer.ends_with("diagnostics") {
                            json!(scope(path).unwrap_or_else(|_| if self.is_external() {
                                related_key(&self.address, "diagnostic-owner", path)
                            } else {
                                path.to_owned()
                            }))
                        } else {
                            json!(scope(path)?)
                        };
                    }
                    if let Some(path) = row["path"].as_str() {
                        // Reference paths may already be relative. Keep those
                        // portable paths and scope actual host absolute paths.
                        let path = catalogue_path(path);
                        if path.starts_with('/') || drive_absolute(path) {
                            row["path"] = if pointer.ends_with("diagnostics") {
                                json!(
                                    self.scope_host_artifact(&host_project, path)
                                        .unwrap_or_else(|_| if self.is_external() {
                                            related_key(&self.address, "diagnostic-path", path)
                                        } else {
                                            path.to_owned()
                                        })
                                )
                            } else {
                                json!(self.scope_host_artifact(&host_project, path)?)
                            };
                        }
                    }
                }
            }
        }
        if let Some(fingerprints) = value
            .get_mut("ownerFingerprints")
            .and_then(Value::as_object_mut)
        {
            let raw = std::mem::take(fingerprints);
            for (path, version) in raw {
                if fingerprints.insert(scope(&path)?, version).is_some() {
                    return Err(RuntimeError::AddressDenied);
                }
            }
        }
        value["projectPath"] = json!(
            standalone_space
                .map(str::to_owned)
                .unwrap_or_else(|| self.root_key())
        );
        Ok(())
    }

    fn scope_phase_36e_result(
        &self,
        operation: &str,
        value: &mut Value,
        standalone_space: Option<&str>,
    ) -> Result<(), RuntimeError> {
        if !self.is_external() {
            if self.is_prepared_local() {
                match operation {
                    "agent_actors_get" | "agent_actors_preview_delete_references" => {
                        self.scope_agent_actor_result(value, standalone_space)?;
                    }
                    "agent_context_get_items" | "agent_context_refresh_items" => {
                        // Keep the raw Skill handle and its server evidence;
                        // only the selected surface's root paths are projected.
                        let root = value["projectRoot"]
                            .as_str()
                            .ok_or(RuntimeError::AddressDenied)?;
                        if !self.is_root(Path::new(root)) {
                            return Err(RuntimeError::AddressDenied);
                        }
                        value["projectRoot"] = json!(self.root_key());
                        for field in ["targetRoot", "repositoryRoot"] {
                            let path = value[field].as_str().ok_or(RuntimeError::AddressDenied)?;
                            value[field] = json!(self.scope_local_agent_path(path));
                        }
                    }
                    _ => {}
                }
            }
            return Ok(());
        }
        match operation {
            "actors_get_catalog" | "actors_refresh_catalog" | "actors_get_activity" => {
                self.scope_repository(value)
            }
            "actors_apply_mutation" => {
                if let Some(catalog) = value.get_mut("catalog") {
                    self.scope_repository(catalog);
                }
            }
            "actors_preview_mutation"
            | "actors_get_mailmap_save_review"
            | "agent_actors_get_catalog_save_review" => {
                if let Some(review) = value.get_mut("review") {
                    self.scope_review(review);
                }
            }
            "agent_actors_get" | "agent_actors_preview_delete_references" => {
                self.scope_agent_actor_result(value, standalone_space)?
            }
            "agent_context_get_items" | "agent_context_refresh_items" => {
                let project = value["projectRoot"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned();
                for field in ["targetRoot", "repositoryRoot"] {
                    let path = value[field].as_str().ok_or(RuntimeError::AddressDenied)?;
                    value[field] = json!(self.scope_host_artifact(&project, path)?);
                }
                value["projectRoot"] = json!(self.root_key());
                if let Some(items) = value["items"].as_array_mut() {
                    for item in items {
                        self.scope_context_item(item)?;
                    }
                }
            }
            "agent_context_list_skill_files" => {
                if let Some(files) = value["files"].as_array_mut() {
                    for file in files {
                        if let Some(path) = file["canonicalPath"].as_str() {
                            file["canonicalPath"] =
                                json!(related_key(&self.address, "context-file", path));
                        }
                    }
                }
            }
            "routines_list" | "routines_refresh" => self.scope_routine_snapshot(value),
            "routines_create" | "routines_update" | "routines_delete" => {
                if let Some(snapshot) = value.get_mut("snapshot") {
                    self.scope_routine_snapshot(snapshot);
                }
                if let Some(conflict) = value.get_mut("conflict") {
                    self.scope_routine_snapshot(conflict);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Some project-scoped operations identify a registered child with a
    /// client-issued key. Only keys belonging to this open copy may cross
    /// the transport, and the host resolves the resulting registered id.
    fn un_scope_variable_owner(&self, owner: &mut Value) -> Result<(), RuntimeError> {
        if owner["scope"] == "space" {
            self.un_scope_space_id(&mut owner["id"])?;
        }
        Ok(())
    }

    fn un_scope_variable_scope(&self, scope: &mut Value) -> Result<(), RuntimeError> {
        if let Some(project) = scope.get("projectPath").and_then(Value::as_str)
            && !self.is_root(Path::new(project))
        {
            return Err(RuntimeError::AddressDenied);
        }
        if let Some(id) = scope.get_mut("spaceId") {
            self.un_scope_space_id(id)?;
        }
        Ok(())
    }

    fn un_scope_bindings(&self, bindings: &mut Value) -> Result<(), RuntimeError> {
        if !bindings.is_null() {
            for field in ["accessKey", "secretKey"] {
                if let Some(source) = bindings.get_mut(field) {
                    self.un_scope_variable_owner(&mut source["owner"])?;
                }
            }
        }
        Ok(())
    }

    fn un_scope_storage_call(
        &self,
        operation: &str,
        params: &mut Map<String, Value>,
        capability: Capability,
    ) -> Result<(), RuntimeError> {
        match capability {
            Capability::Storage => {
                if let Some(id) = params.get_mut("spaceId") {
                    self.un_scope_space_id(id)?;
                }
                for field in ["s3Bindings", "bindings"] {
                    if let Some(bindings) = params.get_mut(field) {
                        self.un_scope_bindings(bindings)?;
                    }
                }
            }
            Capability::Variables => {
                for field in ["context", "scope"] {
                    if let Some(scope) = params.get_mut(field) {
                        self.un_scope_variable_scope(scope)?;
                    }
                }
                if let Some(input) = params.get_mut("input") {
                    for field in ["scope", "context"] {
                        if let Some(scope) = input.get_mut(field) {
                            self.un_scope_variable_scope(scope)?;
                        }
                    }
                    if let Some(source) = input.get_mut("source").filter(|source| !source.is_null())
                    {
                        self.un_scope_variable_owner(&mut source["owner"])?;
                    }
                }
                if operation == "recover_app_variables" {
                    if let Some(source) = params.get_mut("source") {
                        self.un_scope_variable_owner(source)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn scope_variable_owner(&self, owner: &mut Value) {
        if owner["scope"] == "space"
            && let Some(id) = owner["id"].as_str()
        {
            owner["id"] = json!(space_key(&self.address, id));
        }
    }

    fn scope_storage_result(&self, operation: &str, value: &mut Value) {
        if !self.is_external() {
            return;
        }
        match operation {
            "app_process_control_host" => {
                if let Some(problem) = value.get_mut("variablesProblem") {
                    self.scope_variable_owner(&mut problem["owner"]);
                }
            }
            "list_assets" => {
                if let Some(rows) = value.as_array_mut() {
                    for row in rows {
                        if let Some(id) = row["id"].as_str() {
                            row["id"] = json!(related_key(&self.address, "asset", id));
                        }
                    }
                }
            }
            "get_assets_config" => {
                if let Some(id) = value["ownerSpaceId"].as_str() {
                    value["ownerSpaceId"] = json!(space_key(&self.address, id));
                }
            }
            "get_s3_bindings" => {
                for field in ["accessKey", "secretKey"] {
                    if let Some(source) = value["bindings"].get_mut(field) {
                        self.scope_variable_owner(&mut source["owner"]);
                    }
                }
            }
            "get_app_variables" => {
                self.scope_variable_owner(&mut value["defaultOwner"]);
                if let Some(owners) = value["owners"].as_array_mut() {
                    for owner in owners {
                        if owner["owner"]["scope"] == "project" {
                            owner["label"] = json!(self.root);
                        }
                        self.scope_variable_owner(&mut owner["owner"]);
                        if !owner["problem"].is_null() {
                            self.scope_variable_owner(&mut owner["problem"]["owner"]);
                        }
                    }
                }
                if let Some(entries) = value["entries"].as_array_mut() {
                    for entry in entries {
                        if entry["source"]["owner"]["scope"] == "project" {
                            entry["ownerLabel"] = json!(self.root);
                        }
                        self.scope_variable_owner(&mut entry["source"]["owner"]);
                    }
                }
                if let Some(context) = value["context"].as_array_mut() {
                    for reference in context {
                        self.scope_variable_owner(&mut reference["source"]["owner"]);
                    }
                }
                // usedIn.ownerDirectory and problem.file are display evidence for
                // this host, never client filesystem targets.
            }
            "upsert_app_variable" | "remove_app_variable" | "recover_app_variables" => {
                if let Some(effects) = value["effects"].as_array_mut() {
                    for effect in effects {
                        if let Some(path) = effect["ownerPath"].as_str() {
                            effect["ownerPath"] =
                                json!(related_key(&self.address, "variable-owner", path));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn un_scope_child_id(&self, params: &mut Map<String, Value>) -> Result<(), RuntimeError> {
        if !self.is_external() {
            return Ok(());
        }
        let Some(value) = params.get_mut("spaceId") else {
            return Ok(());
        };
        if value.is_null() {
            return Ok(());
        }
        let key = value.as_str().ok_or(RuntimeError::AddressDenied)?;
        let spaces = self.spaces.lock().unwrap();
        let id = spaces
            .iter()
            .find(|(_, issued)| issued.as_str() == key)
            .map(|(id, _)| id)
            .ok_or(RuntimeError::AddressDenied)?;
        *value = json!(id);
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
    fn scope_collection_schema(&self, schema: &mut Value) {
        if !self.is_external() {
            return;
        }
        let Some(columns) = schema.get_mut("columns").and_then(Value::as_array_mut) else {
            return;
        };
        for column in columns {
            if let Some(scope) = column.get_mut("relation_scope")
                && scope["type"] == "space"
                && let Some(id) = scope["id"].as_str()
            {
                scope["id"] = json!(space_key(&self.address, id));
            }
        }
    }

    fn scope_collection_result(&self, operation: &str, value: &mut Value) {
        match operation {
            "get_page_schema" | "change_schema_type" => {
                if let Some(schema) = value.get_mut("schema") {
                    self.scope_collection_schema(schema);
                }
            }
            // Only schema-valued operations; never rewrite user Page fields.
            "get_collection_schema"
            | "set_default_template"
            | "reorder_templates"
            | "add_view"
            | "rename_view"
            | "update_view"
            | "delete_view"
            | "duplicate_view"
            | "reorder_views"
            | "add_schema_column"
            | "normalize_unique_id_counter"
            | "rename_schema_column"
            | "update_schema_column"
            | "delete_schema_column"
            | "add_option"
            | "rename_option"
            | "delete_option"
            | "update_option"
            | "promote_orphan"
            | "update_system_field_label" => self.scope_collection_schema(value),
            _ => {}
        }
    }

    fn un_scope_relation_column(&self, column: &mut Value) -> Result<(), RuntimeError> {
        if !self.is_external() {
            return Ok(());
        }
        if let Some(scope) = column.get_mut("relation_scope")
            && scope["type"] == "space"
        {
            let key = scope["id"].as_str().ok_or(RuntimeError::AddressDenied)?;
            let spaces = self.spaces.lock().unwrap();
            let id = spaces
                .iter()
                .find(|(_, issued)| issued.as_str() == key)
                .map(|(id, _)| id)
                .ok_or(RuntimeError::AddressDenied)?;
            scope["id"] = json!(id);
        }
        Ok(())
    }

    pub(super) fn un_scope_space_id(&self, value: &mut Value) -> Result<(), RuntimeError> {
        if !self.is_external() || value.is_null() {
            return Ok(());
        }
        let key = value.as_str().ok_or(RuntimeError::AddressDenied)?;
        let spaces = self.spaces.lock().unwrap();
        let id = spaces
            .iter()
            .find(|(_, issued)| issued.as_str() == key)
            .map(|(id, _)| id)
            .ok_or(RuntimeError::AddressDenied)?;
        *value = json!(id);
        Ok(())
    }

    fn un_scope_index_filters(&self, value: &mut Value) -> Result<(), RuntimeError> {
        match value {
            Value::Object(fields) => {
                if let Some(id) = fields.get_mut("spaceId") {
                    self.un_scope_space_id(id)?;
                }
                for child in fields.values_mut() {
                    self.un_scope_index_filters(child)?;
                }
            }
            Value::Array(children) => {
                for child in children {
                    self.un_scope_index_filters(child)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn scope_space_response(&self, row: &mut Value) -> Result<(), RuntimeError> {
        let id = row["id"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?
            .to_owned();
        let key = if self.is_external() {
            space_key(&self.address, &id)
        } else {
            let path = row["path"].as_str().ok_or(RuntimeError::AddressDenied)?;
            self.root
                .join(self.relative(Path::new(path))?)
                .to_string_lossy()
                .into_owned()
        };
        self.spaces.lock().unwrap().insert(id.clone(), key.clone());
        if let Some(folder) = row["relativePath"].as_str() {
            self.space_folders
                .lock()
                .unwrap()
                .insert(id, folder.to_owned());
        }
        if self.is_external() {
            row["id"] = json!(&key);
        }
        row["path"] = json!(&key);
        Ok(())
    }

    fn scope_index_source(&self, source: &mut Value) {
        if let Some(raw) = source["spaceId"].as_str() {
            source["spaceId"] = json!(space_key(&self.address, raw));
        }
    }

    fn scope_knowledge_sources(&self, value: &mut Value) {
        for (list, sources) in [
            ("nodes", &["source"][..]),
            ("edges", &["source", "target"][..]),
            ("searchItems", &["source"][..]),
        ] {
            if let Some(rows) = value[list].as_array_mut() {
                for row in rows {
                    for field in sources {
                        if let Some(source) = row.get_mut(*field) {
                            self.scope_index_source(source);
                        }
                    }
                    if let Some(provenance) = row.get_mut("provenance")
                        && let Some(id) = provenance["effectiveSpaceId"].as_str()
                    {
                        provenance["effectiveSpaceId"] = json!(space_key(&self.address, id));
                    }
                }
            }
        }
        for list in ["freshness", "diagnostics"] {
            if let Some(rows) = value[list].as_array_mut() {
                for row in rows {
                    self.scope_index_source(row);
                }
            }
        }
    }

    fn scope_structure_index_result(
        &self,
        operation: &str,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        match operation {
            "list_spaces" | "reorder_spaces" => self.install_spaces(value)?,
            "create_space" | "register_cloned_space" => self.scope_space_response(value)?,
            "search_project_files" => {
                for path in value.as_array_mut().ok_or(RuntimeError::AddressDenied)? {
                    *path = json!(
                        self.artifact_key(path.as_str().ok_or(RuntimeError::AddressDenied)?)?
                    );
                }
            }
            "resolve_doc_link" if !self.is_external() => {
                if let Some(path) = value["targetSpacePath"].as_str() {
                    value["targetSpacePath"] =
                        json!(self.root.join(self.relative(Path::new(path))?));
                }
            }
            "search_project_pages_by_title" if !self.is_external() => {
                if let Some(items) = value["items"].as_array_mut() {
                    for item in items {
                        let path = item["spacePath"]
                            .as_str()
                            .ok_or(RuntimeError::AddressDenied)?;
                        item["spacePath"] = json!(self.root.join(self.relative(Path::new(path))?));
                    }
                }
            }
            "resolve_doc_link" if self.is_external() => {
                let key = value["targetSpaceId"]
                    .as_str()
                    .map(|id| space_key(&self.address, id));
                if !value["targetSpacePath"].is_null() {
                    value["targetSpacePath"] =
                        json!(key.clone().unwrap_or_else(|| self.root_key()));
                }
                value["targetSpaceId"] = json!(key);
            }
            "search_project_pages_by_title" if self.is_external() => {
                if let Some(items) = value["items"].as_array_mut() {
                    for item in items {
                        let key = item["spaceId"]
                            .as_str()
                            .map(|id| space_key(&self.address, id));
                        item["spacePath"] = json!(key.clone().unwrap_or_else(|| self.root_key()));
                        item["spaceId"] = json!(key);
                        if let Some(id) = item["id"].as_str() {
                            item["id"] = json!(related_key(&self.address, "search", id));
                        }
                    }
                }
            }
            "get_knowledge_documents" if self.is_external() => {
                self.scope_knowledge_sources(value);
                for (list, fields) in [
                    ("nodes", &["id"][..]),
                    ("edges", &["sourceId", "targetId"][..]),
                    ("searchItems", &["nodeId"][..]),
                ] {
                    if let Some(rows) = value[list].as_array_mut() {
                        for row in rows {
                            for field in fields {
                                if let Some(id) = row[*field].as_str() {
                                    row[*field] =
                                        json!(related_key(&self.address, "knowledge", id));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn scope_page_result(&self, operation: &str, value: &mut Value) {
        let (sources, key) = match operation {
            "write_page_body" | "restore_page_file" => {
                (value.get_mut("modified_sources"), "spaceId")
            }
            "get_backlinks" => (Some(value), "sourceSpaceId"),
            _ => return,
        };
        if let Some(sources) = sources.and_then(Value::as_array_mut) {
            for source in sources {
                if let Some(id) = source[key].as_str() {
                    source[key] = json!(space_key(&self.address, id));
                }
            }
        }
    }

    fn target(&self, address: Address<'_>, scope: Scope) -> Result<RequestAddress, RuntimeError> {
        match address {
            Address::Host if scope == Scope::Project => Ok(self.project_target()),
            Address::Host => Ok(RequestAddress::Host),
            Address::Project(project) if self.is_root(Path::new(project)) => {
                Ok(self.project_target())
            }
            Address::Space { space, project } | Address::SpaceConfig { space, project } => {
                if project.is_some_and(|p| !p.is_empty() && !self.is_root(Path::new(p))) {
                    return Err(RuntimeError::AddressDenied);
                }
                self.space_target(Path::new(space))
            }
            Address::SpaceSet(spaces) if spaces.len() == 1 => {
                self.space_target(Path::new(&spaces[0]))
            }
            Address::AgentWorkdir(path) => self.space_target(path),
            Address::ReleaseSpace(Some(space)) => self.space_target(Path::new(space)),
            Address::DocumentPair { source, target } => {
                self.relative_wire(source)?;
                self.relative_wire(target)?;
                Ok(self.project_target())
            }
            _ => Err(RuntimeError::AddressDenied),
        }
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
                svode_runtime::inspect_operation(operation, &params, |_, routing| (routing, ()))?;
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
        let (declaration, target) =
            svode_runtime::inspect_operation(operation, &params, |address, declaration| {
                let target = if declaration.channel_fields.is_none() && !declaration.channel_stream
                {
                    Err(RuntimeError::CapabilityUnavailable)
                } else if declaration.capability == Capability::Mcp
                    && matches!(address, Address::Host)
                {
                    // Existing selected-copy default: the caller chose this
                    // exact project context. Home uses the explicit host route.
                    Ok(self.project_target())
                } else {
                    self.target(address, declaration.scope)
                };
                (declaration, target)
            })?;
        let target = target?;
        let Value::Object(mut params) = params else {
            return Err(RuntimeError::AddressDenied);
        };
        let mut stop = self.stopped.subscribe();
        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable),
            result = self.dispatch(operation, declaration, target, &mut params, stream, navigation, None) => result.map_err(|mut error| {
                if self.is_external() && let RuntimeError::Operation { code, evidence } = &mut error
                    && code == "variables_problem"
                {
                    self.scope_variable_owner(&mut evidence["problem"]["owner"]);
                }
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
        let (declaration, target) =
            svode_runtime::inspect_operation(operation, &params, |address, declaration| {
                (declaration, self.target(address, declaration.scope))
            })?;
        let Value::Object(mut params) = params else {
            return Err(RuntimeError::AddressDenied);
        };
        let mut stopped = self.stopped.subscribe();
        tokio::select! {
            biased;
            _ = stopped.wait_for(|stopped| *stopped) => Err(RuntimeError::RuntimeUnavailable),
            result = self.dispatch(operation,declaration,target?,&mut params,None,None,Some(client)) => result,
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
        if declaration.channel_stream {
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
            self.connect(None).await?
        };
        if !client
            .hello()
            .capabilities
            .contains(&declaration.capability)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }

        // The local same-device query overlay stays in the renderer's
        // existing preference store. This explicit owner response follows
        // exact Space admission and a live authenticated server channel,
        // never a fallback after an unavailable participant query.
        if self.is_prepared_local() && declaration.capability == Capability::PersonalViewQuery {
            return if operation == "personal_view_read" {
                Ok(json!({"owner":"client"}))
            } else {
                Err(RuntimeError::CapabilityUnavailable)
            };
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
            self.un_scope_navigation_call(&client, operation, params, navigation)?;
        }
        self.un_scope_storage_call(operation, params, declaration.capability)?;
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
        match operation {
            "add_schema_column" => {
                if let Some(column) = params.get_mut("column") {
                    self.un_scope_relation_column(column)?;
                }
            }
            "update_schema_column" => {
                if let Some(patch) = params.get_mut("patch") {
                    self.un_scope_relation_column(patch)?;
                }
            }
            "change_schema_type" => {
                if let Some(strategy) = params.get_mut("conversionStrategy") {
                    self.un_scope_relation_column(strategy)?;
                }
            }
            _ => {}
        }
        if matches!(
            operation,
            "attachments_list"
                | "app_manifest_metadata"
                | "content_source_issue"
                | "content_source_web_issue"
                | "content_source_html_app_directory"
                | "app_process_status"
                | "app_process_control_host"
                | "reindex_space"
                | "delete_space"
                | "clone_missing_space"
                | "remove_missing_space"
        ) {
            self.un_scope_child_id(params)?;
        }
        if self.is_external() {
            for name in ["sourceSpaceId", "targetSpaceId"] {
                if matches!(operation, "resolve_doc_link" | "suggest_link_fix")
                    && let Some(value) = params.get_mut(name)
                {
                    self.un_scope_space_id(value)?;
                }
            }
            if operation == "reorder_spaces"
                && let Some(ids) = params
                    .get_mut("orderedSpaceIds")
                    .and_then(Value::as_array_mut)
            {
                for id in ids {
                    self.un_scope_space_id(id)?;
                }
            }
            if matches!(
                operation,
                "search_project_pages_by_title" | "get_knowledge_documents"
            ) {
                for field in ["scope", "filters"] {
                    if let Some(value) = params.get_mut(field) {
                        self.un_scope_index_filters(value)?;
                    }
                }
            }
        }
        if self.is_external() {
            if matches!(
                operation,
                "content_source_issue" | "content_source_web_issue"
            ) && let Some(item) = params.get_mut("itemId")
                && !item.is_null()
            {
                self.un_scope_related(item, "context-item")?;
            }
            if matches!(
                operation,
                "agent_context_list_skill_files" | "agent_context_read_skill_file"
            ) {
                let item = params
                    .get_mut("itemId")
                    .ok_or(RuntimeError::AddressDenied)?;
                self.un_scope_related(item, "context-item")?;
            }
            if matches!(
                operation,
                "actors_apply_mutation" | "actors_save_mailmap" | "agent_actors_save_catalog"
            ) {
                let review = params
                    .get_mut("review")
                    .ok_or(RuntimeError::AddressDenied)?;
                self.un_scope_related(&mut review["repositoryId"], "repository")?;
                if operation == "agent_actors_save_catalog" {
                    self.un_scope_related(&mut review["ownerPath"], "actor-owner-review")?;
                }
            }
            if operation.starts_with("routines_")
                && let Some(id) = params.get_mut("spaceId")
            {
                let key = id.as_str().ok_or(RuntimeError::AddressDenied)?;
                // Root SpaceInfo.id is the opaque project key, not a child
                // Space key. Resolve both owner fields against the same copy.
                // The legacy literal root is valid only for its exact root target.
                let owner = if key == "root" {
                    self.root_target()
                } else {
                    self.space_target(Path::new(key))?
                };
                if owner != target {
                    return Err(RuntimeError::AddressDenied);
                }
                let RequestAddress::Space { space_id, .. } = owner else {
                    return Err(RuntimeError::AddressDenied);
                };
                *id = json!(space_id.as_deref().unwrap_or("root"));
            }
        } else if declaration.capability == Capability::Routines
            && let Some(id) = params.get_mut("spaceId")
        {
            // Local SpaceInfo names the root by project ID. Execution and
            // history share the scheduler's "root" owner, including Collections.
            let RequestAddress::Space { project, space_id } = &target else {
                return Err(RuntimeError::AddressDenied);
            };
            let issued = id.as_str().ok_or(RuntimeError::AddressDenied)?;
            match space_id {
                None if issued == project.project_id || issued == "root" => *id = json!("root"),
                Some(child) if issued == child => {}
                _ => return Err(RuntimeError::AddressDenied),
            }
        }
        let standalone_space = (operation == "agent_actors_get"
            && params
                .get("standalone")
                .and_then(Value::as_bool)
                .unwrap_or(false))
        .then(|| self.space_path(&target))
        .flatten();
        for field in declaration.channel_fields.unwrap_or_default() {
            let mut owner = &mut *params;
            let mut pieces = field.split('.').peekable();
            while let Some(piece) = pieces.next() {
                if pieces.peek().is_none() {
                    owner.remove(piece);
                    break;
                }
                match owner.get_mut(piece) {
                    Some(Value::Object(nested)) => owner = nested,
                    None | Some(Value::Null) => break,
                    _ => return Err(RuntimeError::AddressDenied),
                }
            }
        }
        for field in declaration.relative_fields {
            let value = params.get_mut(*field).ok_or(RuntimeError::AddressDenied)?;
            *value = self.relative_value(value)?;
        }
        if let Some(parts) = params.get_mut("prompt").and_then(Value::as_array_mut) {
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
        let mut key = (declaration.kind == Kind::Create).then(|| client.operation_key());
        if operation == "terminal_spawn_session" {
            let attempt = params
                .get("attemptId")
                .and_then(Value::as_str)
                .and_then(|value| uuid::Uuid::parse_str(value).ok())
                .ok_or(RuntimeError::AddressDenied)?;
            if let Some(key) = &mut key {
                key.key = attempt;
            }
        }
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
        let recovery = (operation == "write_page_body").then(|| request.clone());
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
                if operation == "terminal_spawn_session" {
                    let key = key.ok_or(RuntimeError::OperationOutcomeUnknown)?;
                    if value["attemptId"] != json!(key.key) {
                        return Err(RuntimeError::CreationOutcomeUnknown { key });
                    }
                    self.scope_terminal_result(&client, operation, &mut value)?;
                    return Ok(value);
                }
                let mut state = self.state.lock().await;
                self.require_client(&state, &client)?;
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                if declaration.capability == Capability::Mcp
                    && let ProjectPlacement::Local {
                        control,
                        compatibility_owner: None,
                        ..
                    } = &self.placement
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
                self.scope_structure_index_result(operation, &mut value)?;
                self.scope_collection_result(operation, &mut value);
                self.scope_phase_36e_result(operation, &mut value, standalone_space.as_deref())?;
                self.scope_storage_result(operation, &mut value);
                if declaration.capability == Capability::Navigation {
                    self.scope_navigation_result(&client, operation, &mut value)?;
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
                let instance = json!(client.hello().instance_id);
                if matches!(
                    operation,
                    "actors_get_catalog"
                        | "actors_refresh_catalog"
                        | "actors_get_activity"
                        | "agent_context_get_items"
                        | "agent_context_refresh_items"
                ) {
                    value["runtimeInstanceId"] = instance;
                } else if operation == "actors_apply_mutation"
                    && let Some(catalog) = value.get_mut("catalog")
                {
                    catalog["runtimeInstanceId"] = instance;
                }
                if operation == "attachments_list" {
                    self.scope_attachments_result(&mut value, attachment_space.as_deref())?;
                }
                if declaration.capability == Capability::RepositoryAccess {
                    self.scope_repository(&mut value);
                }
                if self.is_external() && declaration.capability == Capability::Pages {
                    self.scope_page_result(operation, &mut value);
                }
                value
            }
            Err(ChannelError::Operation(mut error)) => {
                if operation != "terminal_spawn_session" {
                    let state = self.state.lock().await;
                    self.require_client(&state, &client)?;
                }
                if declaration.capability != Capability::Git
                    && self.is_external()
                    && let RuntimeError::Operation { code, evidence } = &mut error
                    && code == "repository_access_denied"
                {
                    self.scope_repository(evidence);
                    if let Some(blockers) = evidence["blockers"].as_array_mut() {
                        for blocker in blockers {
                            self.scope_repository(blocker);
                        }
                    }
                }
                return Err(error);
            }
            Err(ChannelError::Closed | ChannelError::UnexpectedReply) => {
                match (key, recovery, declaration.kind) {
                    (Some(key), _, _)
                        if self.uses_connection_recovery()
                            && (operation == "create_page"
                                || matches!(
                                    declaration.capability,
                                    Capability::Collections | Capability::Spaces
                                )) =>
                    {
                        return Err(RuntimeError::CreationOutcomeUnknown { key });
                    }
                    (Some(key), _, _) => {
                        let mut result =
                            match self.recover_key(target.clone(), operation, key).await {
                                Err(
                                    RuntimeError::OperationOutcomeUnknown
                                    | RuntimeError::RuntimeUnavailable,
                                ) if operation == "terminal_spawn_session"
                                    && self.uses_connection_recovery() =>
                                {
                                    return Err(RuntimeError::CreationOutcomeUnknown { key });
                                }
                                result => result?,
                            };
                        if declaration.capability == Capability::Terminals {
                            if operation == "terminal_spawn_session" {
                                // recover_key proved the original instance; no
                                // second current-route connection is required.
                                self.scope_terminal_result(&client, operation, &mut result)?;
                            } else {
                                let recovered_client = self.connect(None).await?;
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
                        self.scope_structure_index_result(operation, &mut result)?;
                        self.scope_storage_result(operation, &mut result);
                        if declaration.capability == Capability::AgentSessions {
                            let client = self.connect(None).await?;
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
                        self.scope_phase_36e_result(
                            operation,
                            &mut result,
                            standalone_space.as_deref(),
                        )?;
                        result
                    }
                    (None, Some(request), _) => self.recover_body(target.clone(), request).await?,
                    (_, _, Kind::Read | Kind::Subscription) => {
                        return Err(RuntimeError::RuntimeUnavailable);
                    }
                    _ => return Err(RuntimeError::OperationOutcomeUnknown),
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
        if operation == "terminal_spawn_session"
            && key.is_none_or(|key| value["attemptId"] != json!(key.key))
        {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        if declaration.capability == Capability::Git {
            self.scope_git_evidence(&mut value)?;
        }
        Ok(value)
    }

    pub(in crate::runtime) async fn retry_connection(&self) -> Result<(), RuntimeError> {
        {
            let mut state = self.state.lock().await;
            if self.is_prepared_local() {
                // A local explicit retry can check whether another admitted
                // client has restored the source. It still never launches
                // or selects a project; that belongs to explicit admission.
                state.reconnect = ReconnectGate::default();
            } else {
                state.reconnect.retry_now();
            }
        }
        let result = self.connect(None).await.map(|_| ());
        self.reconnect_wake.notify_one();
        result
    }

    pub(in crate::runtime) async fn check_terminal_creation(
        &self,
        params: Value,
        key: OperationKey,
    ) -> Result<Value, RuntimeError> {
        let attempt = params
            .get("attemptId")
            .and_then(Value::as_str)
            .and_then(|value| uuid::Uuid::parse_str(value).ok());
        if attempt != Some(key.key) {
            return Err(RuntimeError::AddressDenied);
        }
        let operation = "terminal_spawn_session";
        let target = svode_runtime::inspect_operation(operation, &params, |address, routing| {
            self.target(address, routing.scope)
        })??;
        let mut result = self.recover_key(target, operation, key).await?;
        if result["attemptId"] != json!(key.key) {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        let client = self.connect(None).await?;
        if client.hello().instance_id != key.instance_id {
            return Err(RuntimeError::OperationOutcomeUnknown);
        }
        self.scope_terminal_result(&client, operation, &mut result)?;
        Ok(result)
    }

    pub(in crate::runtime) async fn check_page_creation(
        &self,
        params: Value,
        key: OperationKey,
    ) -> Result<Value, RuntimeError> {
        let target =
            svode_runtime::inspect_operation("create_page", &params, |address, routing| {
                self.target(address, routing.scope)
            })??;
        self.recover_key(target, "create_page", key).await
    }

    pub(in crate::runtime) async fn check_collection_creation(
        &self,
        operation: &str,
        params: Value,
        key: OperationKey,
    ) -> Result<Value, RuntimeError> {
        let (target, routing) =
            svode_runtime::inspect_operation(operation, &params, |address, routing| {
                (self.target(address, routing.scope), routing)
            })?;
        if !matches!(
            routing.capability,
            Capability::Collections | Capability::Spaces
        ) || routing.kind != Kind::Create
        {
            return Err(RuntimeError::AddressDenied);
        }
        let mut result = self.recover_key(target?, operation, key).await?;
        self.scope_collection_result(operation, &mut result);
        self.scope_structure_index_result(operation, &mut result)?;
        Ok(result)
    }

    fn relative_value(&self, path: &Value) -> Result<Value, RuntimeError> {
        Ok(json!(self.relative_wire(
            path.as_str().ok_or(RuntimeError::AddressDenied)?
        )?))
    }

    pub(super) async fn recover_key(
        &self,
        target: RequestAddress,
        operation: &str,
        key: OperationKey,
    ) -> Result<Value, RuntimeError> {
        tokio::time::timeout(OUTCOME_TIMEOUT, async {
            loop {
                self.live()
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                if let Ok(client) = self.connect(None).await {
                    if client.hello().instance_id != key.instance_id {
                        return Err(RuntimeError::OperationOutcomeUnknown);
                    }
                    let outcome = client
                        .operation_outcome(target.clone(), operation, key)
                        .await;
                    self.require_client(&*self.state.lock().await, &client)
                        .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                    match outcome {
                        Ok(OperationOutcome::Completed { value }) => return Ok(value),
                        Ok(OperationOutcome::Failed { error }) => return Err(error),
                        Ok(OperationOutcome::Unknown) => {
                            return Err(RuntimeError::OperationOutcomeUnknown);
                        }
                        _ => {}
                    }
                }
                tokio::time::sleep(RECONNECT_INTERVAL).await;
            }
        })
        .await
        .unwrap_or(Err(RuntimeError::OperationOutcomeUnknown))
    }

    pub(super) async fn recover_body(
        &self,
        target: RequestAddress,
        request: Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        tokio::time::timeout(OUTCOME_TIMEOUT, async {
            loop {
                self.live()
                    .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                if let Ok(client) = self.connect(None).await {
                    let path = request
                        .get("path")
                        .ok_or(RuntimeError::OperationOutcomeUnknown)?;
                    if let Ok(current) = client
                        .call(
                            target.clone(),
                            "read_page",
                            Map::from_iter([("path".into(), path.clone())]),
                        )
                        .await
                    {
                        self.require_client(&*self.state.lock().await, &client)
                            .map_err(|_| RuntimeError::OperationOutcomeUnknown)?;
                        // The read proves the current body and revision. It cannot
                        // prove a rename, backlink rewrite, or the write's nonce.
                        let body = request.get("content");
                        let version = current.get("source_version").and_then(Value::as_str);
                        if body.is_some()
                            && current.get("body") == body
                            && version.is_some()
                            && current.get("source_version") != request.get("sourceVersion")
                        {
                            return Ok(json!({
                                "new_path": null, "modified_files": [], "modified_sources": [],
                                "source_version": version, "write_nonce": "",
                            }));
                        }
                        return Err(RuntimeError::OperationOutcomeUnknown);
                    }
                }
                tokio::time::sleep(RECONNECT_INTERVAL).await;
            }
        })
        .await
        .unwrap_or(Err(RuntimeError::OperationOutcomeUnknown))
    }
}

fn tolerate_gone_space(result: Result<(), ChannelError>) -> Result<(), RuntimeError> {
    match result {
        Ok(()) | Err(ChannelError::Operation(RuntimeError::AddressDenied)) => Ok(()),
        Err(error) => Err(channel_error(error)),
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod actor_projection_tests {
    use super::*;
    use svode_runtime::{identity::ProjectAddress, local::control::LocalControl};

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
            None,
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
        project
            .scope_phase_36e_result("agent_actors_get", &mut dto, None)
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
        project
            .scope_phase_36e_result("agent_actors_preview_delete_references", &mut preview, None)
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
        project
            .scope_phase_36e_result("agent_actors_get", &mut dto, None)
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
            project.scope_phase_36e_result("agent_actors_get", &mut collision, None),
            Err(RuntimeError::AddressDenied)
        ));
    }

    #[test]
    fn standalone_does_not_inherit_the_project_and_foreign_paths_are_rejected() {
        let project = route();
        let child = format!(r"{OWNER}\Notes");
        let selected = format!(r"{ROOT}\Notes");
        let mut dto = catalogue(&selected, &child);
        project
            .scope_phase_36e_result("agent_actors_get", &mut dto, Some(&selected))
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
                project.scope_phase_36e_result(
                    "agent_actors_get",
                    &mut catalogue(root, owner),
                    space
                ),
                Err(RuntimeError::AddressDenied)
            ));
        }
    }
}
