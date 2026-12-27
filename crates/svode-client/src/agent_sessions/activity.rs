use super::{Addresses, Agents, Projection};
use crate::positioned::ResumePosition;
use serde_json::{Map, Value, json};
use svode_protocol::{Capability, RuntimeError, routing::operations, stream::PositionedItem};
use uuid::Uuid;

/// The domain codec supplies canonical stream names. The client negotiates
/// which one may be used, preserving older peers' root-only representation.
pub struct ActivityKey {
    pub root: String,
    pub origin: String,
    pub delegated: String,
}

pub struct Activity {
    key: ActivityKey,
    child: bool,
    delegation: bool,
    queue: bool,
    instance: Uuid,
    resume: Option<ResumePosition>,
    started: bool,
}

pub struct Open {
    pub object: String,
    pub resume: Option<ResumePosition>,
    pub reopen: Option<(&'static str, Map<String, Value>)>,
}

pub enum Interrupted {
    Opening,
    PositionGap,
    Closed,
    End,
    Failed,
}

impl Activity {
    pub fn new(
        operation: &str,
        params: &Map<String, Value>,
        instance: Uuid,
        encode: impl FnOnce(Value, Option<String>) -> Result<ActivityKey, RuntimeError>,
    ) -> Result<Self, RuntimeError> {
        let session = params
            .get("session")
            .ok_or(RuntimeError::AddressDenied)?
            .clone();
        let assignment = params
            .get("assignment")
            .map(|id| {
                serde_json::from_value(id.clone()).map_err(|error| {
                    RuntimeError::InvalidParameters {
                        message: error.to_string(),
                    }
                })
            })
            .transpose()?;
        Ok(Self {
            child: assignment.is_some(),
            key: encode(session, assignment)?,
            queue: operation == operations::agent_runtime_queue_snapshot.name,
            delegation: params.get("delegation").and_then(Value::as_bool) == Some(true),
            instance,
            resume: None,
            started: false,
        })
    }

    pub fn subscription(params: &Map<String, Value>) -> Result<u64, RuntimeError> {
        params
            .get("subscription")
            .and_then(Value::as_u64)
            .ok_or(RuntimeError::AddressDenied)
    }

    pub fn open(
        &mut self,
        agents: &Agents,
        instance: Uuid,
        caps: &[Capability],
    ) -> Result<Open, RuntimeError> {
        let delegated =
            self.delegation && !self.queue && caps.contains(&Capability::AgentDelegation);
        let restarted = self.instance != instance;
        if !caps.contains(&Capability::AgentSessions) || self.child && (!delegated || restarted) {
            return Err(RuntimeError::CapabilityUnavailable);
        }
        let object = if delegated {
            self.key.delegated.clone()
        } else if self.queue {
            format!("queue:{}", self.key.origin)
        } else {
            self.key.origin.clone()
        };
        let mut reopen = None;
        if restarted {
            self.instance = instance;
            self.resume = None;
            if !self.queue
                && let Some(id) = agents.sessions.get(&self.key.origin)
            {
                reopen = Some((
                    operations::agent_runtime_open_session.name,
                    Map::from_iter([
                        ("sessionId".into(), json!(id)),
                        ("intent".into(), json!("read")),
                        ("settings".into(), json!([])),
                    ]),
                ));
            }
        }
        Ok(Open {
            object,
            resume: self.resume.take(),
            reopen,
        })
    }

    pub fn event(
        &self,
        agents: &Agents,
        codec: &impl Addresses,
        item: PositionedItem,
    ) -> Result<Option<Value>, RuntimeError> {
        let (kind, mut value) = match item {
            PositionedItem::Snapshot { value, .. } => ("snapshot", value),
            PositionedItem::Delta { value, .. } => ("delta", value),
            PositionedItem::Gap => return Ok(None),
        };
        if self.queue {
            // Invalidate and reread steering against the current connection and active turn.
            return Ok(Some(json!({"type":"changed"})));
        }
        Projection { addresses: codec }.activity(
            agents,
            &self.key.root,
            kind == "snapshot",
            &mut value,
        )?;
        Ok(Some(json!({"type":kind,"value":value})))
    }

    pub fn delivered(&mut self, position: Option<ResumePosition>) {
        self.started = true;
        if !self.queue {
            self.resume = position;
        }
    }

    pub fn retry(&mut self, interrupted: Interrupted, closed: bool) -> bool {
        match interrupted {
            Interrupted::Opening => self.started && closed,
            Interrupted::PositionGap => {
                self.resume = None;
                true
            }
            Interrupted::Closed => true,
            Interrupted::End => closed,
            Interrupted::Failed => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_protocol::RequestAddress;
    const CAPS: &[Capability] = &[Capability::AgentSessions, Capability::AgentDelegation];
    fn follow(queue: bool, child: bool) -> Activity {
        let mut params = Map::from_iter([
            ("session".into(), json!({})),
            ("delegation".into(), json!(true)),
        ]);
        if child {
            params.insert("assignment".into(), json!("a"));
        }
        Activity::new(
            if queue {
                "agent_runtime_queue_snapshot"
            } else {
                "agent_runtime_subscribe"
            },
            &params,
            Uuid::nil(),
            |_, _| {
                Ok(ActivityKey {
                    root: "root".into(),
                    origin: "key".into(),
                    delegated: "delegation:key".into(),
                })
            },
        )
        .unwrap()
    }
    #[test]
    fn only_a_root_can_fall_back_to_legacy_or_reopen_after_restart() {
        let mut agents = Agents::default();
        agents.remember("key".into(), "catalog");
        let next = Uuid::from_u128(1);
        let mut root = follow(false, false);
        assert_eq!(
            root.open(&agents, Uuid::nil(), &CAPS[..1]).unwrap().object,
            "key"
        );
        assert_eq!(
            root.open(&agents, Uuid::nil(), CAPS).unwrap().object,
            "delegation:key"
        );
        let mut child = follow(false, true);
        assert!(child.open(&agents, Uuid::nil(), &CAPS[..1]).is_err());
        assert_eq!(
            child.open(&agents, Uuid::nil(), CAPS).unwrap().object,
            "delegation:key"
        );
        assert!(child.open(&agents, next, CAPS).is_err());
        let queue = follow(true, false).open(&agents, next, CAPS).unwrap();
        assert_eq!(queue.object, "queue:key");
        assert!(queue.reopen.is_none());
        let (operation, params) = root.open(&agents, next, CAPS).unwrap().reopen.unwrap();
        assert_eq!(operation, "agent_runtime_open_session");
        assert_eq!(params["intent"], "read");
        assert_eq!(params["sessionId"], "catalog");
    }

    #[test]
    fn only_confirmed_contiguous_activity_resumes() {
        let agents = Agents::default();
        let mut root = follow(false, false);
        let id = Uuid::nil();
        let position = ResumePosition::new(
            id,
            RequestAddress::Host,
            Capability::AgentSessions,
            "delegation:key".into(),
            u64::MAX - 1,
        );
        assert!(!root.retry(Interrupted::Opening, true));
        assert!(root.open(&agents, id, CAPS).unwrap().resume.is_none());
        root.delivered(Some(position.clone()));
        assert!(root.retry(Interrupted::Closed, true));
        assert_eq!(
            root.open(&agents, id, CAPS).unwrap().resume,
            Some(position.clone())
        );
        root.delivered(Some(position.clone()));
        assert!(root.retry(Interrupted::PositionGap, false));
        assert!(root.open(&agents, id, CAPS).unwrap().resume.is_none());
        root.delivered(Some(position));
        assert!(
            root.open(&agents, Uuid::from_u128(1), CAPS)
                .unwrap()
                .resume
                .is_none()
        );
    }
}
