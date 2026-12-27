//! Select and validate address fields before the platform translates their values.
use super::Agents;
use crate::project::{AgentPaths, Keys, Project};
use serde_json::{Map, Value, json};
use svode_protocol::{Capability, RuntimeError, ServerHello};

pub trait Addresses {
    fn hello(&self) -> &ServerHello;
    fn keys(&self) -> &impl AgentPaths;
    fn local(&self) -> bool;
    fn session_origin(&self, value: &Value) -> Result<String, RuntimeError>;
    fn encode_id(&self, kind: &str, id: &str) -> String;
    fn decode_id(&self, kind: &str, value: &mut Value) -> Result<(), RuntimeError>;
    fn encode_pty(&self, id: &str) -> String;
    fn decode_pty(&self, id: &str) -> Result<String, RuntimeError>;
    fn pending_terminals(&self, pending: &mut Value) -> Result<(), RuntimeError>;
}

pub struct Projection<'a, A> {
    pub addresses: &'a A,
}

impl<A: Addresses> Projection<'_, A> {
    fn project(&self) -> Project<'_, impl AgentPaths> {
        Project(self.addresses.keys())
    }
    fn session_path(&self, root: Option<&str>, path: &str) -> String {
        let keys = self.addresses.keys();
        root.and_then(|root| keys.host_artifact(root, path).ok())
            .unwrap_or_else(|| keys.related("session-file", path))
    }

    fn scope_session_key(&self, value: &mut Value) -> Result<(), RuntimeError> {
        if !value.is_null() {
            self.addresses.session_origin(value)?;
            let id = value["sessionId"]
                .as_str()
                .ok_or(RuntimeError::AddressDenied)?;
            value["sessionId"] = json!(self.addresses.encode_id("runtime-session", id));
        }
        Ok(())
    }

    pub fn session_key(&self, value: &mut Value) -> Result<(), RuntimeError> {
        if self.project().is_external() {
            let id = value
                .get_mut("sessionId")
                .ok_or(RuntimeError::AddressDenied)?;
            self.addresses.decode_id("runtime-session", id)?;
        }
        self.addresses.session_origin(value)?;
        Ok(())
    }
    pub fn source_reference(
        &self,
        operation: &str,
        params: &mut Map<String, Value>,
        decode: impl FnOnce(&str) -> Result<Option<String>, RuntimeError>,
    ) -> Result<(), RuntimeError> {
        if !matches!(
            operation,
            "content_source_session_issue"
                | "content_source_session_web_issue"
                | "content_source_session_html_preview"
        ) {
            return Ok(());
        }
        self.session_key(
            params
                .get_mut("session")
                .ok_or(RuntimeError::AddressDenied)?,
        )?;
        if self.project().is_external() {
            let selector = &mut params
                .get_mut("reference")
                .ok_or(RuntimeError::AddressDenied)?["item"]["selector"];
            let field = match selector["kind"].as_str() {
                Some("user_link") => "uri",
                Some("tool_location" | "media") => "path",
                _ => return Ok(()),
            };
            if let Some(value) = selector[field].as_str()
                && let Some(path) = decode(value)?
            {
                selector[field] = json!(path);
            }
        }
        Ok(())
    }
    pub fn request(
        &self,
        operation: &str,
        params: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        if operation.starts_with("agent_runtime_child_")
            && !self
                .addresses
                .hello()
                .capabilities
                .contains(&Capability::AgentDelegation)
        {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        if !self.project().is_external() {
            if self.addresses.local() && operation == "terminal_register_agent_session" {
                let pty = params.get_mut("ptyId").ok_or(RuntimeError::AddressDenied)?;
                *pty = json!(
                    self.addresses
                        .decode_pty(pty.as_str().ok_or(RuntimeError::AddressDenied)?)?
                );
            }
            return Ok(());
        }

        match operation {
            "agent_runtime_open_session" | "agent_sessions_reenter" => {
                self.addresses.decode_id(
                    "catalog-session",
                    params
                        .get_mut("sessionId")
                        .ok_or(RuntimeError::AddressDenied)?,
                )?;
            }
            "terminal_register_agent_session" => {
                self.addresses.decode_id(
                    "catalog-session",
                    params
                        .get_mut("agentSessionId")
                        .ok_or(RuntimeError::AddressDenied)?,
                )?;
                let pty = params.get_mut("ptyId").ok_or(RuntimeError::AddressDenied)?;
                *pty = json!(
                    self.addresses
                        .decode_pty(pty.as_str().ok_or(RuntimeError::AddressDenied)?)?
                );
            }
            "agent_sessions_hot_status" => {
                let ids = params
                    .get_mut("sessionIds")
                    .and_then(Value::as_array_mut)
                    .ok_or(RuntimeError::AddressDenied)?;
                for id in ids {
                    self.addresses.decode_id("catalog-session", id)?;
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
                self.session_key(session)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn scope_attachment_outcome(&self, value: &mut Value) -> Result<(), RuntimeError> {
        if value["status"] == "accepted" && self.project().is_external() {
            self.scope_session_key(&mut value["session"])?;
            let id = value["sessionId"]
                .as_str()
                .ok_or(RuntimeError::AddressDenied)?;
            value["sessionId"] = json!(self.addresses.encode_id("catalog-session", id));
        }
        Ok(())
    }

    fn scope_activity_item(&self, state: &Agents, item: &mut Value) {
        for field in ["locations", "media"] {
            if let Some(entries) = item.get_mut(field).and_then(Value::as_array_mut) {
                for entry in entries {
                    if let Some(path) = entry["path"].as_str() {
                        let reference = self.addresses.keys().related("session-file", path);
                        let name = path
                            .trim_end_matches(['/', '\\'])
                            .rsplit(['/', '\\'])
                            .next()
                            .unwrap_or(path)
                            .to_owned();
                        entry["path"] =
                            json!(self.session_path(state.project_root.as_deref(), path));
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
                    segment["uri"] = json!(self.addresses.keys().related("session-file", uri));
                }
            }
        }
    }

    pub fn activity(
        &self,
        state: &Agents,
        root: &str,
        snapshot: bool,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        if !self.project().is_external() {
            if self.addresses.local() {
                let scope_item = |item: &mut Value| {
                    for field in ["locations", "media"] {
                        if let Some(entries) = item.get_mut(field).and_then(Value::as_array_mut) {
                            for entry in entries {
                                if let Some(path) = entry["path"].as_str() {
                                    let selected = self.addresses.keys().local_agent_path(path);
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
                    object[field] = json!(self.addresses.encode_id("runtime-session", root));
                }
            }
        };
        if snapshot {
            self.scope_session_key(&mut value["session"])?;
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

    fn scope_catalog_terminal(&self, row: &mut Value) {
        let supported = self
            .addresses
            .hello()
            .capabilities
            .contains(&Capability::Terminals);
        if let Some(runtime) = row.get_mut("runtime").and_then(Value::as_object_mut) {
            if supported {
                if let Some(id) = runtime.get("ptyId").and_then(Value::as_str) {
                    let scoped = self.addresses.encode_pty(id);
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

    pub fn result(
        &self,
        state: &mut Agents,
        operation: &str,
        value: &mut Value,
        opened_id: Option<&str>,
    ) -> Result<(), RuntimeError> {
        // Reopening after a runtime restart uses source keys, not Desktop
        // projections. Record those even for an already-running listed session.
        if matches!(
            operation,
            "agent_runtime_start_session"
                | "agent_runtime_open_session"
                | "agent_runtime_fork_session"
        ) && let Ok(session) = self.addresses.session_origin(&value["session"])
            && let Some(id) = opened_id.or_else(|| value["sessionId"].as_str())
        {
            state.sessions.insert(session, id.to_owned());
        }
        match operation {
            "agent_runtime_queue_snapshot" => self.project().queue(value)?,
            "agent_runtime_queue" => self.project().queue(&mut value["snapshot"])?,
            "agent_sessions_list"
            | "agent_sessions_list_saved"
            | "agent_sessions_refresh"
            | "agent_sessions_hot_status" => {
                let hello = self.addresses.hello();
                let owner = json!({"machineId":hello.machine.id,"participantId":hello.caller.participant_id});
                if !value["owner"].is_null() && value["owner"] != owner {
                    return Err(RuntimeError::AddressDenied);
                }
                value["owner"] = owner.clone();
                let root = value["projectPath"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?
                    .to_owned();
                if self.addresses.local() && !self.addresses.keys().is_root_key(&root) {
                    return Err(RuntimeError::AddressDenied);
                }
                let mut origins = Vec::new();
                let rows = value["sessions"]
                    .as_array_mut()
                    .ok_or(RuntimeError::AddressDenied)?;
                for row in rows {
                    let raw_id = row["id"]
                        .as_str()
                        .ok_or(RuntimeError::AddressDenied)?
                        .to_owned();
                    if let Ok(key) = self.addresses.session_origin(&row["runtime"]["acpSession"]) {
                        origins.push((key, raw_id.clone()));
                    }
                    // A personal runtime owns its catalogue. Do not trust an
                    // unbound row to select another participant.
                    if !row["owner"].is_null() && row["owner"] != owner {
                        return Err(RuntimeError::AddressDenied);
                    }
                    row["owner"] = owner.clone();
                    if !self.project().is_external() {
                        if self.addresses.local() {
                            for field in ["projectPath", "spacePath", "cwd"] {
                                if let Some(path) = row[field].as_str() {
                                    row[field] =
                                        json!(self.addresses.keys().local_agent_path(path));
                                }
                            }
                            if let Some(command) = row.get_mut("resumeCommand")
                                && let Some(path) = command["cwd"].as_str()
                            {
                                command["cwd"] =
                                    json!(self.addresses.keys().local_agent_path(path));
                            }
                            self.scope_catalog_terminal(row);
                        }
                        continue;
                    }
                    row["id"] = json!(self.addresses.encode_id("catalog-session", &raw_id));
                    if let Some(aliases) = row.get_mut("aliasIds").and_then(Value::as_array_mut) {
                        for alias in aliases {
                            let id = alias.as_str().ok_or(RuntimeError::AddressDenied)?;
                            *alias = json!(self.addresses.encode_id("catalog-session", id));
                        }
                    }
                    if let Some(id) = row["launchId"].as_str() {
                        row["launchId"] = json!(self.addresses.encode_id("session-launch", id));
                    }
                    row["projectId"] = json!(self.addresses.keys().root());
                    row["projectPath"] = json!(self.addresses.keys().root());
                    if let Some(id) = row["spaceId"].as_str() {
                        let key = self.addresses.keys().space_key(id);
                        row["spaceId"] = json!(&key);
                        if !row["spacePath"].is_null() {
                            row["spacePath"] = json!(key);
                        }
                    }
                    if let Some(path) = row["cwd"].as_str().map(str::to_owned) {
                        row["cwd"] = json!(self.session_path(Some(&root), &path));
                        row["cwdLabel"] = json!(path);
                    }
                    row["machineName"] = json!(self.addresses.hello().machine.name);
                    if let Some(runtime) = row.get_mut("runtime").filter(|v| v.is_object()) {
                        if let Some(session) = runtime.get_mut("acpSession") {
                            self.scope_session_key(session)?;
                        }
                        runtime.as_object_mut().unwrap().remove("pid");
                    }
                    self.scope_catalog_terminal(row);
                    if let Some(command) = row.get_mut("resumeCommand") {
                        if let Some(path) = command["cwd"].as_str() {
                            command["cwd"] = json!(self.session_path(Some(&root), path));
                        }
                    }
                }
                if self.project().is_external() || self.addresses.local() {
                    value["projectPath"] = json!(self.addresses.keys().root());
                    if self
                        .addresses
                        .hello()
                        .capabilities
                        .contains(&Capability::Terminals)
                    {
                        if value.get("terminalInstanceId").is_some()
                            && value["terminalInstanceId"]
                                != json!(self.addresses.hello().instance_id)
                        {
                            return Err(RuntimeError::AddressDenied);
                        }
                        if let Some(pending) = value.get_mut("pendingTerminals") {
                            self.addresses.pending_terminals(pending)?;
                        }
                        if let Some(ids) = value
                            .get_mut("agentTerminalsWithoutSession")
                            .and_then(Value::as_array_mut)
                        {
                            for id in ids {
                                *id =
                                    json!(self.addresses.encode_pty(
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
                state.project_root = Some(root);
                state.sessions.extend(origins);
            }
            "agent_sessions_reenter" if self.addresses.local() => {
                if let Some(id) = value["ptyId"].as_str() {
                    value["ptyId"] = json!(self.addresses.encode_pty(id));
                }
                if let Some(cwd) = value["cwd"].as_str() {
                    value["cwd"] = json!(self.addresses.keys().local_agent_path(cwd));
                }
                if let Some(command) = value.get_mut("command")
                    && let Some(cwd) = command["cwd"].as_str()
                {
                    command["cwd"] = json!(self.addresses.keys().local_agent_path(cwd));
                }
            }
            "agent_sessions_reenter" if self.project().is_external() => {
                if let Some(id) = value["sessionId"].as_str() {
                    value["sessionId"] = json!(self.addresses.encode_id("catalog-session", id));
                }
                if let Some(id) = value["ptyId"].as_str() {
                    value["ptyId"] = json!(self.addresses.encode_pty(id));
                }
                if let Some(cwd) = value["cwd"].as_str() {
                    value["cwd"] = json!(self.session_path(state.project_root.as_deref(), cwd));
                }
                if let Some(command) = value.get_mut("command")
                    && let Some(cwd) = command["cwd"].as_str()
                {
                    command["cwd"] = json!(self.session_path(state.project_root.as_deref(), cwd));
                }
            }
            "agent_runtime_start_session"
            | "agent_runtime_open_session"
            | "agent_runtime_fork_session"
            | "agent_runtime_hold_draft"
                if self.project().is_external() =>
            {
                if let Some(session) = value.get_mut("session") {
                    self.scope_session_key(session)?;
                }
                if let Some(id) = value["sessionId"].as_str() {
                    value["sessionId"] = json!(self.addresses.encode_id("catalog-session", id));
                }
            }
            "agent_runtime_detail" | "agent_runtime_child_detail"
                if self.project().is_external() || self.addresses.local() =>
            {
                if let Some(blocks) = value.get_mut("blocks").and_then(Value::as_array_mut) {
                    for block in blocks {
                        if let Some(path) = block["path"].as_str() {
                            block["path"] = if self.project().is_external() {
                                json!(self.session_path(state.project_root.as_deref(), path))
                            } else {
                                json!(self.addresses.keys().local_agent_path(path))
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

impl<K: Keys> Project<'_, K> {
    pub fn queue(&self, snapshot: &mut Value) -> Result<(), RuntimeError> {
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
                        let mut key = self.0.artifact(path.trim_end_matches('/'))?;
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
}

pub fn prompt_files(
    operation: &str,
    params: &mut Map<String, Value>,
    relative: impl Fn(&str) -> Result<String, RuntimeError>,
) -> Result<(), RuntimeError> {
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
                part["path"] = json!(relative(
                    part["path"].as_str().ok_or(RuntimeError::AddressDenied)?
                )?);
            }
        }
    }
    Ok(())
}
