//! Desktop addresses for machine-owned catalogue rows and session activity.
//! The provider identifiers remain unchanged on the authenticated channel.

use serde_json::{Map, Value, json};
use svode_agents::identity::SessionKey;
use svode_protocol::RuntimeError;
use svode_runtime::agent_sessions::CatalogOwner;
use svode_runtime::channel::ChannelClient;

use super::{Connected, RemoteProject, decode};
use crate::runtime::copy_address::{related_key, space_key, un_related_key};

impl RemoteProject {
    fn session_id_kind(owner: CatalogOwner, kind: &str) -> String {
        format!("{kind}:{}", owner.participant_id)
    }

    pub(super) fn agent_owner(&self, client: &ChannelClient) -> CatalogOwner {
        CatalogOwner {
            machine_id: self.address.machine_id,
            participant_id: client.hello().caller.participant_id,
        }
    }

    pub(super) fn scope_agent_id(&self, owner: CatalogOwner, kind: &str, id: &str) -> String {
        related_key(&self.address, &Self::session_id_kind(owner, kind), id)
    }

    pub(super) fn un_scope_agent_id(
        &self,
        owner: CatalogOwner,
        kind: &str,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        let id = value.as_str().ok_or(RuntimeError::AddressDenied)?;
        *value = json!(un_related_key(
            &self.address,
            &Self::session_id_kind(owner, kind),
            id
        )?);
        Ok(())
    }

    fn scope_session_key(
        &self,
        owner: CatalogOwner,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        if !value.is_null() {
            let key: SessionKey = decode(value.clone())?;
            value["sessionId"] =
                json!(self.scope_agent_id(owner, "runtime-session", &key.session_id));
        }
        Ok(())
    }

    pub(super) fn un_scope_session_key(
        &self,
        client: &ChannelClient,
        value: &mut Value,
    ) -> Result<SessionKey, RuntimeError> {
        if self.is_external() {
            self.un_scope_agent_id(
                self.agent_owner(client),
                "runtime-session",
                &mut value["sessionId"],
            )?;
        }
        decode(value.clone())
    }

    pub(super) fn un_scope_agent_call(
        &self,
        client: &ChannelClient,
        operation: &str,
        params: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        if operation.starts_with("agent_runtime_child_")
            && !client
                .hello()
                .capabilities
                .contains(&svode_protocol::Capability::AgentDelegation)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        if !self.is_external() {
            if self.is_prepared_local() && operation == "terminal_register_agent_session" {
                let pty = params.get_mut("ptyId").ok_or(RuntimeError::AddressDenied)?;
                *pty = json!(self.un_scope_terminal_id(
                    client,
                    pty.as_str().ok_or(RuntimeError::AddressDenied)?
                )?);
            }
            return Ok(());
        }
        let owner = self.agent_owner(client);
        match operation {
            "agent_runtime_open_session" | "agent_sessions_reenter" => {
                self.un_scope_agent_id(
                    owner,
                    "catalog-session",
                    params
                        .get_mut("sessionId")
                        .ok_or(RuntimeError::AddressDenied)?,
                )?;
            }
            "terminal_register_agent_session" => {
                self.un_scope_agent_id(
                    owner,
                    "catalog-session",
                    params
                        .get_mut("agentSessionId")
                        .ok_or(RuntimeError::AddressDenied)?,
                )?;
                let pty = params.get_mut("ptyId").ok_or(RuntimeError::AddressDenied)?;
                *pty = json!(self.un_scope_terminal_id(
                    client,
                    pty.as_str().ok_or(RuntimeError::AddressDenied)?
                )?);
            }
            "agent_sessions_hot_status" => {
                let ids = params
                    .get_mut("sessionIds")
                    .and_then(Value::as_array_mut)
                    .ok_or(RuntimeError::AddressDenied)?;
                for id in ids {
                    self.un_scope_agent_id(owner, "catalog-session", id)?;
                }
            }
            "agent_runtime_detail"
            | "agent_runtime_child_detail"
            | "agent_runtime_child_media"
            | "agent_runtime_child_cancel"
            | "agent_runtime_media"
            | "agent_runtime_prompt"
            | "agent_runtime_queue"
            | "agent_runtime_queue_snapshot"
            | "agent_runtime_fork_session"
            | "agent_runtime_set_setting"
            | "agent_runtime_cancel"
            | "agent_runtime_answer"
            | "agent_runtime_release_session" => {
                let session = params
                    .get_mut("session")
                    .ok_or(RuntimeError::AddressDenied)?;
                self.un_scope_session_key(client, session)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn scope_attachment_outcome(
        &self,
        client: &ChannelClient,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        if value["status"] == "accepted" && self.is_external() {
            let owner = self.agent_owner(client);
            self.scope_session_key(owner, &mut value["session"])?;
            let id = value["sessionId"]
                .as_str()
                .ok_or(RuntimeError::AddressDenied)?;
            value["sessionId"] = json!(self.scope_agent_id(owner, "catalog-session", id));
        }
        Ok(())
    }

    pub(super) fn un_scope_session_source_reference(
        &self,
        client: &ChannelClient,
        params: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        let session = params
            .get_mut("session")
            .ok_or(RuntimeError::AddressDenied)?;
        self.un_scope_session_key(client, session)?;
        if self.is_external() {
            let selector = &mut params
                .get_mut("reference")
                .ok_or(RuntimeError::AddressDenied)?["item"]["selector"];
            let field = match selector["kind"].as_str() {
                Some("user_link") => Some("uri"),
                Some("tool_location" | "media") => Some("path"),
                _ => None,
            };
            if let Some(field) = field
                && let Some(value) = selector[field].as_str()
                && crate::runtime::copy_address::is_remote_key(value)
            {
                selector[field] = json!(un_related_key(&self.address, "session-file", value)?);
            }
        }
        // The host still proves the exact observation. An encoded path is
        // never itself authority, nor is it expanded against the device.
        Ok(())
    }

    /// Same-machine display and action paths must match the selected project
    /// alias, while provider keys and out-of-project file evidence remain
    /// unchanged. `relative_wire` uses the host-issued canonical root and
    /// the selected root; it never reads the client file system.
    pub(super) fn scope_local_agent_path(&self, path: &str) -> String {
        self.relative_wire(path)
            .and_then(|relative| self.artifact_key(&relative))
            .unwrap_or_else(|_| path.to_owned())
    }

    fn scope_session_path(&self, state: &Connected, path: &str) -> String {
        state
            .agent_project_root
            .as_deref()
            .and_then(|root| self.scope_host_artifact(root, path).ok())
            .unwrap_or_else(|| related_key(&self.address, "session-file", path))
    }

    fn scope_activity_item(&self, state: &Connected, item: &mut Value) {
        for field in ["locations", "media"] {
            if let Some(entries) = item.get_mut(field).and_then(Value::as_array_mut) {
                for entry in entries {
                    if let Some(path) = entry["path"].as_str() {
                        let reference = related_key(&self.address, "session-file", path);
                        let name = path
                            .trim_end_matches(['/', '\\'])
                            .rsplit(['/', '\\'])
                            .next()
                            .unwrap_or(path)
                            .to_owned();
                        entry["path"] = json!(self.scope_session_path(state, path));
                        entry["sourceRef"] = json!(reference);
                        entry["sourceName"] = json!(name);
                    }
                }
            }
        }
        // The recorded URIs of a user's attachments are host evidence, not
        // permission to access equivalent paths on this client. Preserve
        // labels and use inert host-scoped handles for non-web URIs.
        if let Some(segments) = item.get_mut("segments").and_then(Value::as_array_mut) {
            for segment in segments {
                if let Some(uri) = segment["uri"].as_str()
                    && uri
                        .get(..7)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
                {
                    segment["uri"] = json!(related_key(&self.address, "session-file", uri));
                }
            }
        }
    }

    pub(super) fn scope_agent_activity(
        &self,
        client: &ChannelClient,
        state: &Connected,
        root: &str,
        snapshot: bool,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        if !self.is_external() {
            if self.is_prepared_local() {
                let scope_item = |item: &mut Value| {
                    for field in ["locations", "media"] {
                        if let Some(entries) = item.get_mut(field).and_then(Value::as_array_mut) {
                            for entry in entries {
                                if let Some(path) = entry["path"].as_str() {
                                    let selected = self.scope_local_agent_path(path);
                                    if selected != path {
                                        // The displayed alias is not the host's recorded
                                        // activity observation. Keep the exact observation
                                        // for the existing session-source selector.
                                        entry["sourceRef"] = json!(path);
                                        entry["path"] = json!(selected);
                                    }
                                }
                            }
                        }
                    }
                };
                if snapshot {
                    if let Some(items) = value.get_mut("items").and_then(Value::as_array_mut) {
                        for item in items {
                            scope_item(item);
                        }
                    }
                } else if value["change"] == "item" {
                    scope_item(&mut value["value"]);
                }
            }
            return Ok(());
        }
        // Only references to the root are SessionKeys. Child ids are local
        // addresses inside this projection, including the parent of a grandchild.
        let scope_root = |object: &mut Value| {
            for field in ["parent", "sender", "recipient"] {
                if object[field] == root {
                    object[field] = json!(self.scope_agent_id(
                        self.agent_owner(client),
                        "runtime-session",
                        root
                    ));
                }
            }
        };
        if snapshot {
            self.scope_session_key(self.agent_owner(client), &mut value["session"])?;
            if let Some(rows) = value.get_mut("assignments").and_then(Value::as_array_mut) {
                for row in rows {
                    scope_root(row);
                }
            }
            if let Some(items) = value.get_mut("items").and_then(Value::as_array_mut) {
                for item in items {
                    scope_root(item);
                    self.scope_activity_item(state, item);
                }
            }
        } else if value["change"] == "item" {
            scope_root(&mut value["value"]);
            self.scope_activity_item(state, &mut value["value"]);
        } else if value["change"] == "assignment" {
            scope_root(&mut value["value"]);
        }
        Ok(())
    }

    fn scope_catalog_terminal(&self, client: &ChannelClient, row: &mut Value) {
        let supported = client
            .hello()
            .capabilities
            .contains(&svode_protocol::Capability::Terminals);
        if let Some(runtime) = row.get_mut("runtime").and_then(Value::as_object_mut) {
            if supported {
                if let Some(id) = runtime.get("ptyId").and_then(Value::as_str) {
                    let scoped = self.scope_terminal_id(client, id);
                    runtime.insert("ptyId".into(), json!(scoped));
                }
            } else {
                runtime.remove("ptyId");
            }
        }
        if !supported {
            row["capabilities"]["canResume"] = json!(false);
            row.as_object_mut().unwrap().remove("resumeCommand");
        }
    }

    pub(super) fn scope_queue(&self, snapshot: &mut Value) -> Result<(), RuntimeError> {
        if self.is_external() {
            for row in snapshot["rows"]
                .as_array_mut()
                .ok_or(RuntimeError::AddressDenied)?
            {
                for part in row["message"]["parts"]
                    .as_array_mut()
                    .ok_or(RuntimeError::AddressDenied)?
                {
                    if part["type"] == "file" {
                        let path = part["path"].as_str().ok_or(RuntimeError::AddressDenied)?;
                        let mut key = self.artifact_key(path.trim_end_matches('/'))?;
                        if path.ends_with('/') {
                            key.push('/');
                        }
                        part["path"] = json!(key);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn scope_agent_result(
        &self,
        client: &ChannelClient,
        state: &mut Connected,
        operation: &str,
        value: &mut Value,
        opened_id: Option<&str>,
    ) -> Result<(), RuntimeError> {
        let owner = self.agent_owner(client);
        // Reopening after a runtime restart uses source keys, not Desktop
        // projections. Record those even for an already-running listed session.
        if matches!(
            operation,
            "agent_runtime_start_session"
                | "agent_runtime_open_session"
                | "agent_runtime_fork_session"
        ) && let Ok(session) = decode::<SessionKey>(value["session"].clone())
            && let Some(id) = opened_id.or_else(|| value["sessionId"].as_str())
        {
            state.sessions.insert(session, id.to_owned());
        }
        match operation {
            "agent_runtime_queue_snapshot" => self.scope_queue(value)?,
            "agent_runtime_queue" => self.scope_queue(&mut value["snapshot"])?,
            "agent_sessions_list"
            | "agent_sessions_list_saved"
            | "agent_sessions_refresh"
            | "agent_sessions_hot_status" => {
                if !value["owner"].is_null() && value["owner"] != json!(owner) {
                    return Err(RuntimeError::AddressDenied);
                }
                value["owner"] = json!(owner);
                let root = value["projectPath"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned();
                if self.is_prepared_local() && !self.is_root(std::path::Path::new(&root)) {
                    return Err(RuntimeError::AddressDenied);
                }
                state.agent_project_root = Some(root);
                let rows = value["sessions"]
                    .as_array_mut()
                    .ok_or(RuntimeError::AddressDenied)?;
                for row in rows {
                    let raw_id = row["id"]
                        .as_str()
                        .ok_or(RuntimeError::AddressDenied)?
                        .to_owned();
                    if let Ok(key) = decode::<SessionKey>(row["runtime"]["acpSession"].clone()) {
                        state.sessions.insert(key, raw_id.clone());
                    }
                    // A personal runtime owns its catalogue. Do not trust an
                    // unbound row to select another participant.
                    if !row["owner"].is_null() && row["owner"] != json!(owner) {
                        return Err(RuntimeError::AddressDenied);
                    }
                    row["owner"] = json!(owner);
                    if !self.is_external() {
                        if self.is_prepared_local() {
                            for field in ["projectPath", "spacePath", "cwd"] {
                                if let Some(path) = row[field].as_str() {
                                    row[field] = json!(self.scope_local_agent_path(path));
                                }
                            }
                            if let Some(command) = row.get_mut("resumeCommand")
                                && let Some(path) = command["cwd"].as_str()
                            {
                                command["cwd"] = json!(self.scope_local_agent_path(path));
                            }
                            self.scope_catalog_terminal(client, row);
                        }
                        continue;
                    }
                    row["id"] = json!(self.scope_agent_id(owner, "catalog-session", &raw_id));
                    if let Some(aliases) = row.get_mut("aliasIds").and_then(Value::as_array_mut) {
                        for alias in aliases {
                            let id = alias.as_str().ok_or(RuntimeError::AddressDenied)?;
                            *alias = json!(self.scope_agent_id(owner, "catalog-session", id));
                        }
                    }
                    if let Some(id) = row["launchId"].as_str() {
                        row["launchId"] = json!(self.scope_agent_id(owner, "session-launch", id));
                    }
                    row["projectId"] = json!(self.root_key());
                    row["projectPath"] = json!(self.root_key());
                    if let Some(id) = row["spaceId"].as_str() {
                        let key = space_key(&self.address, id);
                        row["spaceId"] = json!(&key);
                        if !row["spacePath"].is_null() {
                            row["spacePath"] = json!(key);
                        }
                    }
                    if let Some(path) = row["cwd"].as_str().map(str::to_owned) {
                        row["cwd"] = json!(self.scope_session_path(state, &path));
                        row["cwdLabel"] = json!(path);
                    }
                    row["machineName"] = json!(client.hello().machine.name);
                    if let Some(runtime) = row.get_mut("runtime").filter(|v| v.is_object()) {
                        if let Some(session) = runtime.get_mut("acpSession") {
                            self.scope_session_key(owner, session)?;
                        }
                        runtime.as_object_mut().unwrap().remove("pid");
                    }
                    self.scope_catalog_terminal(client, row);
                    if let Some(command) = row.get_mut("resumeCommand") {
                        if let Some(path) = command["cwd"].as_str() {
                            command["cwd"] = json!(self.scope_session_path(state, path));
                        }
                    }
                }
                if self.uses_connection_recovery() {
                    value["projectPath"] = json!(self.root_key());
                    if client
                        .hello()
                        .capabilities
                        .contains(&svode_protocol::Capability::Terminals)
                    {
                        if value.get("terminalInstanceId").is_some()
                            && value["terminalInstanceId"] != json!(client.hello().instance_id)
                        {
                            return Err(RuntimeError::AddressDenied);
                        }
                        if let Some(pending) = value.get_mut("pendingTerminals") {
                            self.scope_terminal_result(client, "terminal_list", pending)?;
                        }
                        if let Some(ids) = value
                            .get_mut("agentTerminalsWithoutSession")
                            .and_then(Value::as_array_mut)
                        {
                            for id in ids {
                                *id = json!(self.scope_terminal_id(
                                    client,
                                    id.as_str().ok_or(RuntimeError::AddressDenied)?
                                ));
                            }
                        }
                    } else {
                        value.as_object_mut().unwrap().remove("pendingTerminals");
                        value.as_object_mut().unwrap().remove("terminalInstanceId");
                        value
                            .as_object_mut()
                            .unwrap()
                            .remove("agentTerminalsWithoutSession");
                    }
                }
            }
            "agent_sessions_reenter" if self.is_prepared_local() => {
                if let Some(id) = value["ptyId"].as_str() {
                    value["ptyId"] = json!(self.scope_terminal_id(client, id));
                }
                if let Some(cwd) = value["cwd"].as_str() {
                    value["cwd"] = json!(self.scope_local_agent_path(cwd));
                }
                if let Some(command) = value.get_mut("command")
                    && let Some(cwd) = command["cwd"].as_str()
                {
                    command["cwd"] = json!(self.scope_local_agent_path(cwd));
                }
            }
            "agent_sessions_reenter" if self.is_external() => {
                if let Some(id) = value["sessionId"].as_str() {
                    value["sessionId"] = json!(self.scope_agent_id(owner, "catalog-session", id));
                }
                if let Some(id) = value["ptyId"].as_str() {
                    value["ptyId"] = json!(self.scope_terminal_id(client, id));
                }
                if let Some(cwd) = value["cwd"].as_str() {
                    value["cwd"] = json!(self.scope_session_path(state, cwd));
                }
                if let Some(command) = value.get_mut("command")
                    && let Some(cwd) = command["cwd"].as_str()
                {
                    command["cwd"] = json!(self.scope_session_path(state, cwd));
                }
            }
            "agent_runtime_start_session"
            | "agent_runtime_open_session"
            | "agent_runtime_fork_session"
            | "agent_runtime_hold_draft"
                if self.is_external() =>
            {
                if let Some(session) = value.get_mut("session") {
                    self.scope_session_key(owner, session)?;
                }
                if let Some(id) = value["sessionId"].as_str() {
                    value["sessionId"] = json!(self.scope_agent_id(owner, "catalog-session", id));
                }
            }
            "agent_runtime_detail" | "agent_runtime_child_detail"
                if self.is_external() || self.is_prepared_local() =>
            {
                if let Some(blocks) = value.get_mut("blocks").and_then(Value::as_array_mut) {
                    for block in blocks {
                        if let Some(path) = block["path"].as_str() {
                            block["path"] = if self.is_external() {
                                json!(self.scope_session_path(state, path))
                            } else {
                                json!(self.scope_local_agent_path(path))
                            };
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}
