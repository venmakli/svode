//! Navigation keys are portable inside the selected source project, and
//! copy/participant-scoped in the Desktop. No host disk path is projected.
use super::RemoteProject;
use crate::runtime::copy_address::{navigation_session_ref, related_key, space_key};
use serde_json::{Map, Value, json};
use svode_runtime::{RuntimeError, channel::ChannelClient};

impl RemoteProject {
    fn un_scope_navigation_key(
        &self,
        client: &ChannelClient,
        key: &mut Value,
    ) -> Result<(), RuntimeError> {
        if let Some(space) = key.get_mut("spaceId") {
            self.un_scope_space_id(space)?;
        }
        match key["kind"].as_str() {
            Some("session") | Some("sessionLaunch") => {
                let (kind, field) = if key["kind"] == "session" {
                    ("catalog-session", "sessionId")
                } else {
                    ("session-launch", "launchId")
                };
                // Foreign references are validated by the Desktop association
                // owner before dispatch, then stored as inert metadata.
                if key[field]
                    .as_str()
                    .and_then(|id| navigation_session_ref(id, kind))
                    .is_some_and(|(address, _)| address != self.address)
                {
                    Ok(())
                } else {
                    self.un_scope_agent_id(self.agent_owner(client), kind, &mut key[field])
                }
            }
            Some("contextItem") => self.un_scope_related(&mut key["itemId"], "context-item"),
            _ => Ok(()),
        }
    }

    pub(super) fn un_scope_navigation_call(
        &self,
        client: &ChannelClient,
        params: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        if !self.is_external() {
            return Ok(());
        }
        if let Some(item) = params.get_mut("item") {
            self.un_scope_navigation_key(client, &mut item["key"])?;
            if let Some(routine) = item.get_mut("routine").filter(|r| !r.is_null()) {
                if let Some(space) = routine.get_mut("spaceId") {
                    self.un_scope_space_id(space)?;
                }
            }
        }
        if let Some(before) = params.get_mut("before").filter(|before| !before.is_null()) {
            self.un_scope_navigation_key(client, before)?;
        }
        if let Some(keys) = params.get_mut("keys").and_then(Value::as_array_mut) {
            for key in keys {
                self.un_scope_navigation_key(client, key)?;
            }
        }
        Ok(())
    }

    fn scope_navigation_space(&self, value: &mut Value) {
        if let Some(id) = value["spaceId"].as_str() {
            value["spaceId"] = json!(space_key(&self.address, id));
        }
    }

    fn scope_navigation_item(
        &self,
        client: &ChannelClient,
        item: &mut Value,
    ) -> Result<(), RuntimeError> {
        let key = item.get_mut("key").ok_or(RuntimeError::AddressDenied)?;
        self.scope_navigation_space(key);
        let owner = self.agent_owner(client);
        match key["kind"].as_str() {
            Some("session") => {
                let id = key["sessionId"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?;
                if navigation_session_ref(id, "catalog-session").is_none() {
                    key["sessionId"] = json!(self.scope_agent_id(owner, "catalog-session", id));
                }
            }
            Some("sessionLaunch") => {
                let id = key["launchId"]
                    .as_str()
                    .ok_or(RuntimeError::AddressDenied)?;
                if navigation_session_ref(id, "session-launch").is_none() {
                    key["launchId"] = json!(self.scope_agent_id(owner, "session-launch", id));
                }
            }
            Some("contextItem") => {
                let id = key["itemId"].as_str().ok_or(RuntimeError::AddressDenied)?;
                key["itemId"] = json!(related_key(&self.address, "context-item", id));
            }
            _ => {}
        }
        if let Some(routine) = item.get_mut("routine").filter(|v| !v.is_null()) {
            self.scope_navigation_space(routine);
        }
        Ok(())
    }

    pub(super) fn scope_navigation_result(
        &self,
        client: &ChannelClient,
        operation: &str,
        value: &mut Value,
    ) -> Result<(), RuntimeError> {
        if !self.is_external() {
            return Ok(());
        }
        if operation == "navigation_describe" {
            if !value.is_null() {
                self.scope_navigation_item(client, value)?;
            }
        } else {
            for field in ["pinned", "kept"] {
                let items = value[field]
                    .as_array_mut()
                    .ok_or(RuntimeError::AddressDenied)?;
                for item in items {
                    self.scope_navigation_item(client, item)?;
                }
            }
        }
        Ok(())
    }
}
