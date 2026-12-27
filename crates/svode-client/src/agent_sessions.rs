//! Project session interests and opaque resource bindings for one recipient.
//! The runtime owns the live turn, queue, catalogue and interaction decisions.
mod activity;
pub mod linked;
mod projection;

use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use svode_protocol::{
    Capability, RuntimeError,
    routing::{OperationRouting, operations},
};

pub use activity::{Activity, ActivityKey, Interrupted};
pub use projection::{Addresses, Projection, prompt_files};

#[derive(Default)]
pub struct Agents {
    catalogs: BTreeMap<u64, Option<u64>>,
    drafts: BTreeMap<u64, u64>,
    sessions: BTreeMap<String, String>,
    project_root: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource {
    HoldCatalog,
    HoldDraft,
    ReleaseCatalog,
    ReleaseDraft,
    Subscribe,
    Unsubscribe,
    Start,
}

impl Resource {
    pub fn classify(route: OperationRouting, stream: bool) -> Option<Self> {
        Some(match route.name {
            "agent_sessions_hold_catalog" => Self::HoldCatalog,
            "agent_runtime_hold_draft" => Self::HoldDraft,
            "agent_sessions_release_catalog" => Self::ReleaseCatalog,
            "agent_runtime_release_draft" => Self::ReleaseDraft,
            "agent_runtime_subscribe" => Self::Subscribe,
            "agent_runtime_queue_snapshot" if stream => Self::Subscribe,
            "agent_runtime_unsubscribe" => Self::Unsubscribe,
            "agent_runtime_start_session" => Self::Start,
            _ => return None,
        })
    }
}

/// Candidate acknowledgements cannot change a working channel before admission.
#[derive(Default)]
pub struct Replay(BTreeMap<u64, u64>);

impl Replay {
    pub fn accept(&mut self, id: Option<u64>, result: Value) -> Result<(), RuntimeError> {
        if let Some(id) = id {
            self.0.insert(id, catalog_wire(result)?);
        }
        Ok(())
    }
}

fn catalog_wire(result: Value) -> Result<u64, RuntimeError> {
    serde_json::from_value(result).map_err(|error| RuntimeError::InvalidParameters {
        message: error.to_string(),
    })
}

impl Agents {
    pub fn replay(&self, caps: &[Capability]) -> Vec<(Option<u64>, &'static str)> {
        let mut actions = Vec::new();
        // Opt in before any catalogue hold can start an ACP process.
        if caps.contains(&Capability::AgentDelegation)
            && caps.contains(&Capability::AgentDelegationActivation)
        {
            actions.push((None, operations::agent_runtime_enable_delegation.name));
        }
        if caps.contains(&Capability::AgentSessions) {
            actions.extend(
                self.catalogs
                    .keys()
                    .map(|&id| (Some(id), operations::agent_sessions_hold_catalog.name)),
            );
        }
        actions
    }

    pub(crate) fn retire(&mut self) {
        self.drafts.clear();
        for wire in self.catalogs.values_mut() {
            *wire = None;
        }
    }

    pub fn commit(&mut self, replay: Replay) {
        for (id, wire) in replay.0 {
            if let Some(current) = self.catalogs.get_mut(&id) {
                *current = Some(wire);
            }
        }
    }

    pub fn held(
        &mut self,
        resource: Resource,
        id: u64,
        mut result: Value,
    ) -> Result<Value, RuntimeError> {
        match resource {
            Resource::HoldDraft => {
                if let Some(wire) = result.get("hold").and_then(Value::as_u64) {
                    self.drafts.insert(id, wire);
                    result["hold"] = json!(id);
                }
                Ok(result)
            }
            Resource::HoldCatalog => {
                self.catalogs.insert(id, Some(catalog_wire(result)?));
                Ok(json!(id))
            }
            _ => Err(RuntimeError::CapabilityUnavailable),
        }
    }

    /// Relinquish this recipient's handle even after disconnect or loss of the capability.
    pub fn release(
        &mut self,
        resource: Resource,
        params: &mut Map<String, Value>,
    ) -> Result<bool, RuntimeError> {
        let id = params
            .get("hold")
            .and_then(Value::as_u64)
            .ok_or(RuntimeError::AddressDenied)?;
        let wire = match resource {
            Resource::ReleaseCatalog => self.catalogs.remove(&id).flatten(),
            Resource::ReleaseDraft => self.drafts.remove(&id),
            _ => return Err(RuntimeError::AddressDenied),
        };
        if let Some(wire) = wire {
            params.insert("hold".into(), json!(wire));
        }
        Ok(wire.is_some())
    }

    pub fn draft(&self, id: u64) -> Result<u64, RuntimeError> {
        self.drafts
            .get(&id)
            .copied()
            .ok_or(RuntimeError::RuntimeUnavailable)
    }

    pub fn start(&self, params: &mut Map<String, Value>) -> Result<(), RuntimeError> {
        if let Some(hold) = params.get_mut("hold").filter(|hold| !hold.is_null()) {
            *hold = json!(self.draft(hold.as_u64().ok_or(RuntimeError::RuntimeUnavailable)?)?);
        }
        Ok(())
    }

    pub fn remember(&mut self, origin: String, catalog_id: &str) {
        self.sessions.insert(origin, catalog_id.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_confirmed_catalogue_survives_reconnect() {
        let mut agents = Agents::default();
        agents.held(Resource::HoldCatalog, 10, json!(100)).unwrap();
        agents.held(Resource::HoldCatalog, 11, json!(101)).unwrap();
        assert_eq!(
            agents
                .held(Resource::HoldDraft, 12, json!({"hold":102}))
                .unwrap()["hold"],
            12
        );
        assert!(agents.replay(&[]).is_empty());
        let actions = agents.replay(&[
            Capability::AgentSessions,
            Capability::AgentDelegation,
            Capability::AgentDelegationActivation,
        ]);
        assert_eq!(
            actions,
            vec![
                (None, "agent_runtime_enable_delegation"),
                (Some(10), "agent_sessions_hold_catalog"),
                (Some(11), "agent_sessions_hold_catalog")
            ]
        );
        let mut candidate = Replay::default();
        candidate.accept(Some(10), json!(200)).unwrap();
        assert!(candidate.accept(Some(11), json!("invalid")).is_err());
        let mut params = Map::from_iter([("hold".into(), json!(10))]);
        assert!(
            agents
                .release(Resource::ReleaseCatalog, &mut params)
                .unwrap()
        );
        assert_eq!(params["hold"], 100);
        assert_eq!(agents.draft(12).unwrap(), 102);
        agents.retire();
        let mut next = Replay::default();
        next.accept(Some(11), json!(301)).unwrap();
        agents.commit(next);
        assert!(agents.draft(12).is_err());
        params.insert("hold".into(), json!(11));
        assert!(
            agents
                .release(Resource::ReleaseCatalog, &mut params)
                .unwrap()
        );
        assert_eq!(params["hold"], 301);
        assert!(
            !agents
                .release(Resource::ReleaseCatalog, &mut params)
                .unwrap()
        );
    }
}
