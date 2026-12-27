//! Navigation metadata may retain a reference to a different copy.
//! It never grants authority to open that copy or control its sessions.
use crate::project::{Keys, Project};
use serde_json::{Map, Value, json};
use svode_protocol::{Capability, ProjectAddress, RuntimeError, routing::operations};

pub fn carries_keys(operation: &str) -> bool {
    operation != operations::navigation_read.name
        && operations::lookup(operation)
            .is_some_and(|route| route.capability == Capability::Navigation)
}

pub fn removal(operation: &str) -> bool {
    matches!(
        operation,
        "navigation_unpin" | "navigation_unkeep" | "navigation_forget"
    )
}

fn session_key(key: &Value) -> Option<(&'static str, &'static str)> {
    match key["kind"].as_str() {
        Some("session") => Some(("catalog-session", "sessionId")),
        Some("sessionLaunch") => Some(("session-launch", "launchId")),
        _ => None,
    }
}

fn visit_keys(
    params: &mut Map<String, Value>,
    mut visit: impl FnMut(&mut Value) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    if let Some(item) = params.get_mut("item") {
        visit(item.get_mut("key").ok_or(RuntimeError::AddressDenied)?)?;
    }
    if let Some(before) = params.get_mut("before").filter(|v| !v.is_null()) {
        visit(before)?;
    }
    if let Some(array) = params.get_mut("keys").and_then(Value::as_array_mut) {
        for key in array {
            visit(key)?;
        }
    }
    Ok(())
}

pub fn references(
    params: &Value,
    mut visit: impl FnMut(&'static str, &str) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    // Preflight visits the same fields as the subsequent wire transformation.
    let mut fields = params
        .as_object()
        .ok_or(RuntimeError::AddressDenied)?
        .clone();
    visit_keys(&mut fields, |key| {
        if let Some((kind, field)) = session_key(key) {
            visit(
                kind,
                key[field].as_str().ok_or(RuntimeError::AddressDenied)?,
            )?;
        }
        Ok(())
    })
}

pub trait SessionKeys {
    fn owner(&self, kind: &str, key: &str) -> Result<Option<ProjectAddress>, RuntimeError>;
    fn permits(&self, kind: &str, key: &str) -> bool;
    fn decode(&self, kind: &str, value: &mut Value) -> Result<(), RuntimeError>;
    fn encode(&self, kind: &str, id: &str) -> String;
    fn decode_item(&self, value: &mut Value) -> Result<(), RuntimeError>;
}

impl<K: Keys> Project<'_, K> {
    pub fn navigation_params(
        &self,
        params: &mut Map<String, Value>,
        sessions: &impl SessionKeys,
    ) -> Result<(), RuntimeError> {
        if let Some(space) = params
            .get_mut("item")
            .and_then(|item| item.pointer_mut("/routine/spaceId"))
        {
            self.un_scope_space_id(space)?;
        }
        visit_keys(params, |key| {
            if let Some(space) = key.get_mut("spaceId") {
                self.un_scope_space_id(space)?;
            }
            if let Some((kind, field)) = session_key(key) {
                let id = key[field].as_str().ok_or(RuntimeError::AddressDenied)?;
                match sessions.owner(kind, id)? {
                    Some(owner) if &owner == self.0.address() => {
                        sessions.decode(kind, &mut key[field])?
                    }
                    Some(_) if sessions.permits(kind, id) => {}
                    None if !self.is_external() => {}
                    _ => return Err(RuntimeError::AddressDenied),
                }
            } else if key["kind"] == "contextItem" && self.is_external() {
                sessions.decode_item(&mut key["itemId"])?;
            }
            Ok(())
        })
    }

    pub fn navigation_result(
        &self,
        operation: &str,
        value: &mut Value,
        sessions: &impl SessionKeys,
    ) -> Result<(), RuntimeError> {
        if !self.is_external() {
            return Ok(());
        }
        let item = |item: &mut Value| {
            let key = item.get_mut("key").ok_or(RuntimeError::AddressDenied)?;
            self.scope_index_source(key);
            if let Some((kind, field)) = session_key(key) {
                let id = key[field].as_str().ok_or(RuntimeError::AddressDenied)?;
                if sessions.owner(kind, id)?.is_none() {
                    key[field] = json!(sessions.encode(kind, id));
                }
            } else if key["kind"] == "contextItem" {
                let id = key["itemId"].as_str().ok_or(RuntimeError::AddressDenied)?;
                key["itemId"] = json!(self.0.related("context-item", id));
            }
            if let Some(routine) = item.get_mut("routine") {
                self.scope_index_source(routine);
            }
            Ok::<(), RuntimeError>(())
        };
        if operation == "navigation_describe" {
            if !value.is_null() {
                item(value)?;
            }
        } else {
            for field in ["pinned", "kept"] {
                for row in value[field]
                    .as_array_mut()
                    .ok_or(RuntimeError::AddressDenied)?
                {
                    item(row)?;
                }
            }
        }
        Ok(())
    }
}
