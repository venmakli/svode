use serde::Serialize;
use svode_agents::AgentCheck;
use svode_agents::adapters::{AgentSetup, ChatOffer, LaunchUnavailable};
use svode_agents::custom::{CustomAgentDefinition, CustomAgentSetup};
use svode_core::agent_adapters::{AgentAdapterKind, AgentId, CustomAgentId};
use svode_core::default_agent::DefaultAgent;

use crate::{Address, error::AppError, registry::operations};

operations! {
    capability DeviceAgents;
    trait DeviceAgentOperations {
        List => agent_setup_list() -> Vec<AgentSetup>, AppError; Host, Read; |_p| Address::Host;
        ChatAgents => agent_setup_chat_agents() -> ChatAgents, AppError; Host, Read; |_p| Address::Host;
        GetDefault => agent_default_get() -> Option<DefaultAgent>, AppError; Host, Read; |_p| Address::Host;
        SetDefault => agent_default_set(default_agent: Option<DefaultAgent>)
            -> (), AppError; Host, Change; |_p| Address::Host;
        Enable => agent_setup_enable(agent: AgentAdapterKind)
            -> AgentSetup, AppError; Host, Change; |_p| Address::Host;
        Disable => agent_setup_disable(agent: AgentAdapterKind)
            -> AgentSetup, AppError; Host, Change; |_p| Address::Host;
        UpdateAdapter => agent_setup_update_adapter(agent: AgentAdapterKind)
            -> AgentSetup, AppError; Host, Change; |_p| Address::Host;
        RemoveAdapter => agent_setup_remove_adapter(agent: AgentAdapterKind)
            -> AgentSetup, AppError; Host, Change; |_p| Address::Host;
        ListCustom => agent_custom_list() -> Vec<CustomAgentSetup>, AppError; Host, Read; |_p| Address::Host;
        AddCustom => agent_custom_add(definition: CustomAgentDefinition, checked: bool)
            -> CustomAgentSetup, AppError; Host, Create; |_p| Address::Host;
        UpdateCustom => agent_custom_update(agent: CustomAgentId, definition: CustomAgentDefinition, checked: bool)
            -> CustomAgentSetup, AppError; Host, Change; |_p| Address::Host;
        RemoveCustom => agent_custom_remove(agent: CustomAgentId)
            -> (), AppError; Host, Change; |_p| Address::Host;
        SetCustomEnabled => agent_custom_set_enabled(agent: CustomAgentId, enabled: bool)
            -> CustomAgentSetup, AppError; Host, Change; |_p| Address::Host;
        CheckCustom => agent_custom_check(agent: Option<CustomAgentId>, definition: CustomAgentDefinition)
            -> AgentCheck, AppError; Host, Change; |_p| Address::Host;
    }
    trait DeviceAgentIdentityOperations {
        ListIdentities => agent_adapters_list_identities()
            -> Vec<AgentLabel>, AppError; Host, Read; |_p| Address::Host;
    }
}

/// One agent a new session offers for chat.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAgent {
    pub agent: String,
    pub name: String,
    pub offer: ChatOffer,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAgents {
    /// In the order of the agent settings: registry agents, then custom
    /// agents in the order the user added them.
    pub agents: Vec<ChatAgent>,
    /// The agents the chat leaves out, in the same order, with why: only
    /// the Agents collection reads them, for its readiness (DF-308).
    pub unoffered: Vec<UnofferedChatAgent>,
}

/// An agent a new session does not offer, and why.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnofferedChatAgent {
    pub agent: String,
    pub reason: LaunchUnavailable,
}

/// An agent's id and the name every surface labels it with.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLabel {
    pub id: AgentId,
    pub display_name: String,
}
