//! Progress never starts or replays work. A clone has one ephemeral stream,
//! while a repository observer reads a full snapshot on each new channel.
use crate::{
    project::{Keys, Project},
    session::{Delivery, Session},
};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use svode_protocol::{
    Capability, RequestAddress, RuntimeError, ServerHello, routing::operations,
    stream::PositionedItem,
};
use uuid::Uuid;

pub struct CloneProgress {
    pub id: String,
    pub capability: Capability,
    space_path: Option<Value>,
}

impl CloneProgress {
    pub fn host(operation: &str, allocate: impl FnOnce() -> Uuid) -> Option<Self> {
        (operation == operations::project_clone.name).then(|| Self {
            id: allocate().to_string(),
            capability: Capability::ProjectProvisioning,
            space_path: None,
        })
    }

    /// The renderer cannot supply a different attempt, even without an observer.
    pub fn space(
        operation: &str,
        params: &mut Map<String, Value>,
        path: Option<Value>,
        observing: bool,
        allocate: impl FnOnce() -> Uuid,
    ) -> Option<Self> {
        if !matches!(operation, "git_clone_space" | "clone_missing_space") {
            return None;
        }
        params.remove("progressId");
        let space_path = path.filter(|_| observing)?;
        let id = allocate().to_string();
        params.insert("progressId".into(), json!(id));
        Some(Self {
            id,
            capability: Capability::Spaces,
            space_path: Some(space_path),
        })
    }

    pub fn event(&self, item: PositionedItem) -> Option<Value> {
        let (PositionedItem::Snapshot { mut value, .. } | PositionedItem::Delta { mut value, .. }) =
            item
        else {
            return None;
        };
        if !value.is_object() {
            return None;
        }
        if let Some(path) = &self.space_path {
            value["spacePath"] = path.clone();
        }
        Some(value)
    }
}

pub enum Observation {
    Start(Transfers),
    Release(u64),
}

impl Observation {
    pub fn request(
        operation: &str,
        target: RequestAddress,
        params: &Map<String, Value>,
    ) -> Result<Self, RuntimeError> {
        if operation == operations::unsubscribe_git_transfer.name {
            return params
                .get("subscriptionId")
                .and_then(Value::as_u64)
                .map(Self::Release)
                .ok_or(RuntimeError::AddressDenied);
        }
        if operation != operations::subscribe_git_transfer.name
            || !matches!(target, RequestAddress::Project { .. })
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(Self::Start(Transfers {
            target,
            position: 0,
            active: BTreeSet::new(),
        }))
    }
}

pub struct Transfers {
    target: RequestAddress,
    position: u64,
    active: BTreeSet<String>,
}

pub struct Open {
    pub address: RequestAddress,
    pub capability: Capability,
    pub object: &'static str,
    delivery: Delivery,
}

impl Transfers {
    pub fn open(&self, session: &Session, hello: &ServerHello) -> Result<Open, RuntimeError> {
        let route = operations::subscribe_git_transfer;
        Ok(Open {
            address: self.target.clone(),
            capability: route.capability,
            object: "git-transfers",
            delivery: session.begin_call(hello, &self.target, route)?,
        })
    }

    pub fn retry(&self, error: &RuntimeError) -> bool {
        self.position != 0
            && !matches!(
                error,
                RuntimeError::AddressDenied | RuntimeError::CapabilityUnavailable
            )
    }

    pub fn event<K: Keys>(
        &mut self,
        project: &Project<'_, K>,
        session: &Session,
        open: &Open,
        item: PositionedItem,
    ) -> Result<Option<Value>, RuntimeError> {
        session.deliver(open.delivery.clone(), Ok(()))?;
        let (snapshot, mut frame) = match item {
            PositionedItem::Snapshot { value, .. } => (true, value),
            PositionedItem::Delta { value, .. } => (false, value),
            PositionedItem::Gap => return Ok(None),
        };
        project.git_evidence(&mut frame)?;
        self.project(snapshot, &mut frame)?;
        Ok(Some(frame))
    }

    fn project(&mut self, snapshot: bool, frame: &mut Value) -> Result<(), RuntimeError> {
        if snapshot {
            let items = frame["items"]
                .as_array_mut()
                .ok_or(RuntimeError::AddressDenied)?;
            let current: BTreeSet<_> = items
                .iter()
                .map(|item| {
                    item["repository"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or(RuntimeError::AddressDenied)
                })
                .collect::<Result<_, _>>()?;
            for missing in self.active.difference(&current) {
                items.push(json!({"repository":missing,"progress":null}));
            }
            self.active = current;
        } else {
            let repository = frame["update"]["repository"]
                .as_str()
                .ok_or(RuntimeError::AddressDenied)?;
            if frame["update"]["progress"].is_null() {
                self.active.remove(repository);
            } else {
                self.active.insert(repository.into());
            }
        }
        frame["position"] = json!(self.position);
        self.position += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_protocol::ProjectAddress;

    #[test]
    fn new_snapshot_clears_only_missing_repositories_and_keeps_view_position() {
        let target = RequestAddress::Project {
            project: ProjectAddress {
                machine_id: Uuid::nil(),
                project_id: "a".into(),
            },
        };
        let Observation::Start(mut observer) =
            Observation::request("subscribe_git_transfer", target, &Map::new()).unwrap()
        else {
            panic!("not an observer")
        };
        assert!(!observer.retry(&RuntimeError::RuntimeUnavailable));
        observer
            .project(true, &mut json!({"items":[{"repository":"a"}]}))
            .unwrap();
        observer
            .project(
                false,
                &mut json!({"update":{"repository":"b","progress":{}}}),
            )
            .unwrap();
        let mut next = json!({"position":0,"items":[{"repository":"b"}]});
        observer.project(true, &mut next).unwrap();
        assert_eq!(
            next,
            json!({"position":2,"items":[{"repository":"b"},{"repository":"a","progress":null}]})
        );
        assert!(observer.retry(&RuntimeError::RuntimeUnavailable));
        assert!(!observer.retry(&RuntimeError::AddressDenied));
    }

    #[test]
    fn clone_progress_belongs_to_the_issued_attempt_only() {
        let mut params = Map::from_iter([("progressId".into(), json!("foreign"))]);
        let attempt = CloneProgress::space(
            "git_clone_space",
            &mut params,
            Some(json!("key")),
            true,
            Uuid::nil,
        )
        .unwrap();
        assert_eq!(params["progressId"], Uuid::nil().to_string());
        assert_eq!(
            attempt.event(PositionedItem::Snapshot {
                position: 0,
                value: Value::Null
            }),
            None
        );
        assert_eq!(
            attempt.event(PositionedItem::Delta {
                position: 1,
                value: json!({"spacePath":"host","percent":24})
            }),
            Some(json!({"spacePath":"key","percent":24}))
        );
        assert!(
            CloneProgress::space(
                "git_clone_space",
                &mut params,
                Some(json!("key")),
                false,
                || panic!()
            )
            .is_none()
        );
        assert!(!params.contains_key("progressId"));
    }
}
