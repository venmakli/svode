//! Desktop addresses for machine-owned catalogue rows and session activity.
//! The provider identifiers remain unchanged on the authenticated channel.

use serde_json::{Map, Value, json};
use svode_agents::identity::SessionKey;
use svode_protocol::RuntimeError;
use svode_runtime::agent_sessions::CatalogOwner;
use svode_runtime::channel::ChannelClient;

use super::{RemoteProject, decode};
use crate::runtime::copy_address::{related_key, un_related_key};
use svode_client::agent_sessions::{Addresses, Projection};
use svode_client::terminal::Terminals;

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

    pub(super) fn un_scope_session_source_reference(
        &self,
        client: &ChannelClient,
        params: &mut Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        let session = params
            .get_mut("session")
            .ok_or(RuntimeError::AddressDenied)?;
        self.agent_addresses(client)
            .projection()
            .session_key(session)?;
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

    pub(super) fn agent_addresses<'a>(&'a self, client: &'a ChannelClient) -> AgentAddresses<'a> {
        AgentAddresses {
            project: self,
            client,
        }
    }
}

pub(super) struct AgentAddresses<'a> {
    project: &'a RemoteProject,
    client: &'a ChannelClient,
}

impl AgentAddresses<'_> {
    pub(super) fn projection(&self) -> Projection<'_, Self> {
        Projection { addresses: self }
    }
}

impl Addresses for AgentAddresses<'_> {
    fn hello(&self) -> &svode_protocol::ServerHello {
        self.client.hello()
    }
    fn keys(&self) -> &impl svode_client::project::AgentPaths {
        self.project
    }
    fn local(&self) -> bool {
        self.project.is_prepared_local()
    }
    fn session_origin(&self, value: &Value) -> Result<String, RuntimeError> {
        Ok(decode::<SessionKey>(value.clone())?.origin_storage_key())
    }
    fn encode_id(&self, kind: &str, id: &str) -> String {
        self.project
            .scope_agent_id(self.project.agent_owner(self.client), kind, id)
    }
    fn decode_id(&self, kind: &str, value: &mut Value) -> Result<(), RuntimeError> {
        self.project
            .un_scope_agent_id(self.project.agent_owner(self.client), kind, value)
    }
    fn encode_pty(&self, id: &str) -> String {
        Terminals(self.project, self.client.hello().instance_id).encode(id)
    }
    fn decode_pty(&self, id: &str) -> Result<String, RuntimeError> {
        Terminals(self.project, self.client.hello().instance_id).decode(id)
    }
    fn pending_terminals(&self, pending: &mut Value) -> Result<(), RuntimeError> {
        Terminals(self.project, self.client.hello().instance_id).list(pending)
    }
}
