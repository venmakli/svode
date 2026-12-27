//! Project PTYs outlive attachments. A reconnect may reopen output, never
//! issue a spawn, a takeover, a resize or another copy of a keystroke.
use std::collections::HashMap;

use serde_json::{Map, Value, json};
use svode_protocol::{
    Capability, OperationKey, RequestAddress, RuntimeError,
    routing::{OperationRouting, operations},
    stream::{MAX_STREAMS_PER_DIRECTION, PositionedItem},
};
use uuid::Uuid;

use crate::{outcomes, positioned::ResumePosition, project::Keys};

pub trait TerminalKeys: Keys {
    fn decode_terminal(&self, kind: &str, id: &str) -> Result<String, RuntimeError>;
}

/// Handles include the instance even on a local machine. The adapter only
/// translates opaque project keys and verifies physical paths.
pub struct Terminals<'a, K>(pub &'a K, pub Uuid);

impl<K: TerminalKeys> Terminals<'_, K> {
    fn namespace(&self) -> String {
        format!("terminal:{}", self.1)
    }

    pub fn encode(&self, id: &str) -> String {
        self.0.related(&self.namespace(), id)
    }

    pub fn decode(&self, id: &str) -> Result<String, RuntimeError> {
        self.0.decode_terminal(&self.namespace(), id)
    }

    pub fn request(
        &self,
        route: OperationRouting,
        params: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        if route.capability == Capability::Terminals
            && let Some(id) = params.get_mut("ptyId")
        {
            *id = json!(self.decode(id.as_str().ok_or(RuntimeError::AddressDenied)?)?);
        }
        Ok(())
    }

    pub fn result(&self, operation: &str, value: &mut Value) -> Result<(), RuntimeError> {
        match operation {
            "terminal_spawn" | "terminal_spawn_session" => self.row(value),
            "terminal_list" => self.list(value),
            _ => Ok(()),
        }
    }

    pub fn list(&self, value: &mut Value) -> Result<(), RuntimeError> {
        for row in value.as_array_mut().ok_or(RuntimeError::AddressDenied)? {
            self.row(row)?;
        }
        Ok(())
    }

    fn row(&self, row: &mut Value) -> Result<(), RuntimeError> {
        if row["projectAddress"] != json!(self.0.address()) || row["instanceId"] != json!(self.1) {
            return Err(RuntimeError::AddressDenied);
        }
        let raw = row["ptyId"].as_str().ok_or(RuntimeError::AddressDenied)?;
        row["ptyId"] = json!(self.encode(raw));
        if self.0.session().is_some() {
            // A remote cwd is display evidence, never a path on this device.
            row["cwdLabel"] = row["cwd"].clone();
            let scope = row["spaceId"].as_str().map(|id| self.0.space_key(id));
            row["spaceId"] = json!(scope);
            row["cwd"] = json!(scope.unwrap_or_else(|| self.0.root()));
        } else {
            let cwd = row["cwd"].as_str().ok_or(RuntimeError::AddressDenied)?;
            row["cwd"] = json!(self.0.artifact(&self.0.relative(cwd)?)?);
        }
        Ok(())
    }

    pub fn attach(
        &self,
        target: RequestAddress,
        params: &Map<String, Value>,
    ) -> Result<Attachment, RuntimeError> {
        let RequestAddress::Project { project } = &target else {
            return Err(RuntimeError::AddressDenied);
        };
        self.0.require_address(project)?;
        let pty = self.decode(
            params["ptyId"]
                .as_str()
                .ok_or(RuntimeError::AddressDenied)?,
        )?;
        let after = params["after"]
            .as_u64()
            .ok_or(RuntimeError::AddressDenied)?;
        Ok(Attachment::new(self.1, target, pty, after))
    }
}

/// A managed shell has a dedicated recipient for a late result. Panel
/// launches require the current route to the original instance.
pub fn panel_readback(route: OperationRouting) -> bool {
    route.name == operations::terminal_spawn.name
}

pub fn readback_error(operation: &str, key: OperationKey, error: RuntimeError) -> RuntimeError {
    match error {
        RuntimeError::OperationOutcomeUnknown | RuntimeError::RuntimeUnavailable
            if outcomes::original_handle(operation) =>
        {
            RuntimeError::CreationOutcomeUnknown { key }
        }
        other => other,
    }
}

/// Each handle is scoped to the recipient that subscribed. It only owns
/// the local reader, never the process. Leave slots for activity and data.
pub struct Subscriptions<T>(HashMap<String, T>);

impl<T> Default for Subscriptions<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<T> Subscriptions<T> {
    pub fn start(&mut self, id: String, launch: impl FnOnce() -> T) -> Result<(), RuntimeError> {
        if self.0.len() >= MAX_STREAMS_PER_DIRECTION - 2 || self.0.contains_key(&id) {
            return Err(RuntimeError::TransportBusy);
        }
        self.0.insert(id, launch());
        Ok(())
    }

    pub fn active(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    pub fn release(&mut self, id: &str) -> Option<T> {
        self.0.remove(id)
    }
}

pub fn unsubscribe<'a>(
    operation: &str,
    params: &'a Map<String, Value>,
) -> Result<Option<&'a str>, RuntimeError> {
    match operation {
        "terminal_subscribe" => Ok(None),
        "terminal_unsubscribe" => params["subscription"]
            .as_str()
            .map(Some)
            .ok_or(RuntimeError::AddressDenied),
        _ => Err(RuntimeError::CapabilityUnavailable),
    }
}

/// The wire stays u64. An adapter using JSON and JavaScript needs a decimal
/// spelling only outside the exact integer range (including replay chunks).
const JS_MAX_EXACT: u64 = (1 << 53) - 1;

pub fn exact_positions(item: &PositionedItem) -> Option<Value> {
    let (PositionedItem::Snapshot { position, .. } | PositionedItem::Delta { position, .. }) = item
    else {
        return None;
    };
    if *position <= JS_MAX_EXACT {
        return None;
    }
    let mut message = json!(item);
    message["position"] = json!(position.to_string());
    if let Some(chunks) = message["value"]
        .get_mut("chunks")
        .and_then(Value::as_array_mut)
    {
        for chunk in chunks {
            if let Some(n) = chunk["position"].as_u64().filter(|n| *n > JS_MAX_EXACT) {
                chunk["position"] = json!(n.to_string());
            }
        }
    }
    Some(message)
}

pub fn decode_position(operation: &str, params: &mut Value) -> Result<(), RuntimeError> {
    if operation == operations::terminal_subscribe.name
        && let Some(after) = params["after"].as_str()
    {
        let n = after
            .parse::<u64>()
            .map_err(|_| RuntimeError::AddressDenied)?;
        params["after"] = json!(n);
    }
    Ok(())
}

pub struct Attachment {
    instance: Uuid,
    target: RequestAddress,
    pty: String,
    position: Option<u64>,
    started: bool,
}

pub struct Open {
    pub target: RequestAddress,
    pub pty: String,
    pub resume: Option<ResumePosition>,
}

impl Attachment {
    fn new(instance: Uuid, target: RequestAddress, pty: String, after: u64) -> Self {
        let position = (after > 0).then_some(after);
        Self {
            instance,
            target,
            pty,
            position,
            started: false,
        }
    }

    pub fn open(&self, instance: Uuid, caps: &[Capability]) -> Result<Open, RuntimeError> {
        if self.instance != instance {
            return Err(RuntimeError::RuntimeRestarted);
        }
        if !caps.contains(&Capability::Terminals) {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        Ok(Open {
            target: self.target.clone(),
            pty: self.pty.clone(),
            resume: self.position.map(|position| {
                ResumePosition::new(
                    self.instance,
                    self.target.clone(),
                    Capability::Terminals,
                    self.pty.clone(),
                    position,
                )
            }),
        })
    }

    /// The position advances only after the recipient accepted this record.
    pub fn delivered(&mut self, item: &PositionedItem) -> bool {
        let (position, finished) = match item {
            PositionedItem::Snapshot { position, value } => {
                (*position, value["live"].as_bool() == Some(false))
            }
            PositionedItem::Delta { position, value } => (*position, value["type"] == "exit"),
            PositionedItem::Gap => {
                self.position = None;
                return false;
            }
        };
        self.started = true;
        self.position = Some(position);
        finished
    }

    pub fn retry(&self, disconnected: bool) -> bool {
        self.started && disconnected
    }
}

/// Evidence for one interrupted managed launch. The adapter removes this
/// read intent before dispatch and attaches the decision to the fresh,
/// addressed catalogue only, never a saved snapshot or a linked aggregate.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Attempt {
    id: Uuid,
    instance_id: Option<Uuid>,
    confirmed: bool,
}

impl Attempt {
    pub fn take(params: &mut Value) -> Result<Option<Self>, RuntimeError> {
        params
            .as_object_mut()
            .and_then(|object| object.remove("terminalAttempt"))
            .map(|value| serde_json::from_value(value).map_err(|_| RuntimeError::AddressDenied))
            .transpose()
    }

    pub fn reconcile(attempt: Option<Self>, catalog: &mut Value) {
        let Some(object) = catalog.as_object_mut() else {
            return;
        };
        object.remove("terminalResolution");
        let Some(attempt) = attempt else { return };
        let current = catalog["terminalInstanceId"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok());
        let restarted =
            matches!((attempt.instance_id, current), (Some(old), Some(new)) if old != new);
        let pending = catalog["pendingTerminals"].as_array().and_then(|rows| {
            rows.iter()
                .find(|row| row["attemptId"] == json!(attempt.id))
        });
        if pending.is_none() && !attempt.confirmed && !restarted {
            return;
        }
        let pty = pending
            .filter(|row| !restarted && row["live"] == true)
            .and_then(|row| row["ptyId"].as_str());
        catalog["terminalResolution"] = json!({"id": attempt.id, "ptyId": pty});
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_protocol::ProjectAddress;

    #[test]
    fn exact_position_round_trips_through_renderer_and_subscription() {
        let n = u64::MAX;
        let item = PositionedItem::Snapshot {
            position: n,
            value: json!({"chunks":[{"position": n-1}, {"position":n}]}),
        };
        let projected = exact_positions(&item).unwrap();
        assert_eq!(
            projected["value"]["chunks"][0]["position"],
            (n - 1).to_string()
        );
        assert_eq!(projected["position"], n.to_string());
        let mut params = json!({"after": projected["position"]});
        decode_position("terminal_subscribe", &mut params).unwrap();
        assert_eq!(params["after"], n);
    }

    #[test]
    fn only_a_fresh_owner_can_settle_an_unknown_attempt() {
        let original = Uuid::from_u128(1);
        let id = Uuid::from_u128(2);
        let mut catalog = json!({"terminalInstanceId": original, "pendingTerminals": [], "terminalResolution": {"id": id, "ptyId": "foreign"}});
        let probe = || {
            let mut params = json!({"projectPath": "project", "terminalAttempt": {"id":id, "instanceId": original, "confirmed": false}});
            let attempt = Attempt::take(&mut params).unwrap();
            assert_eq!(params, json!({"projectPath":"project"}));
            attempt
        };
        Attempt::reconcile(probe(), &mut catalog);
        assert!(catalog.get("terminalResolution").is_none());
        catalog["pendingTerminals"] = json!([{"attemptId":id, "live":true, "ptyId":"here"}]);
        Attempt::reconcile(probe(), &mut catalog);
        assert_eq!(catalog["terminalResolution"]["ptyId"], "here");
        catalog["terminalInstanceId"] = json!(Uuid::from_u128(3));
        Attempt::reconcile(probe(), &mut catalog);
        assert_eq!(
            catalog["terminalResolution"],
            json!({"id":id, "ptyId":null})
        );
    }

    #[test]
    fn only_output_continues_after_acknowledgement_loss() {
        let instance = Uuid::nil();
        let target = RequestAddress::Project {
            project: ProjectAddress {
                machine_id: instance,
                project_id: "copy".into(),
            },
        };
        let mut view = Attachment::new(instance, target.clone(), "pty".into(), 0);
        let caps = [Capability::Terminals];
        assert!(!view.retry(true));
        assert!(view.open(instance, &caps).unwrap().resume.is_none());
        let position = (1_u64 << 62) + 1;
        assert!(!view.delivered(&PositionedItem::Snapshot {
            position,
            value: json!({"live": true})
        }));
        for route in [
            operations::terminal_write,
            operations::terminal_resize,
            operations::terminal_takeover,
        ] {
            assert!(matches!(
                outcomes::interrupted(route, None, None, true),
                Err(RuntimeError::OperationOutcomeUnknown)
            ));
        }
        assert!(view.retry(true));
        assert!(!view.retry(false));
        let next = view.open(instance, &caps).unwrap();
        assert_eq!(
            next.resume,
            Some(ResumePosition::new(
                instance,
                target,
                Capability::Terminals,
                "pty".into(),
                position
            ))
        );
        assert!(matches!(
            view.open(Uuid::from_u128(2), &caps),
            Err(RuntimeError::RuntimeRestarted)
        ));
        assert!(matches!(
            view.open(instance, &[]),
            Err(RuntimeError::CapabilityUnavailable)
        ));
        assert!(!view.delivered(&PositionedItem::Gap));
        assert!(view.open(instance, &caps).unwrap().resume.is_none());
        assert!(view.delivered(&PositionedItem::Delta {
            position: position + 1,
            value: json!({"type":"exit"})
        }));
    }

    #[test]
    fn removing_one_reader_never_replaces_or_releases_another() {
        let mut readers = Subscriptions::default();
        readers.start("a".into(), || 1).unwrap();
        readers.start("b".into(), || 2).unwrap();
        assert!(readers.start("a".into(), || panic!()).is_err());
        assert_eq!(readers.release("a"), Some(1));
        assert!(!readers.active("a"));
        assert!(readers.active("b"));
        assert_eq!(readers.release("a"), None);
        assert_eq!(readers.release("b"), Some(2));
    }
}
