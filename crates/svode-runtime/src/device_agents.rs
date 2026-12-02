pub mod host;

use svode_agents::AgentCheck;
use svode_agents::adapters::AgentSetup;
use svode_agents::custom::{CustomAgentDefinition, CustomAgentSetup};
use svode_agents::host::ChatAgents;
use svode_core::agent_adapters::{AgentAdapterKind, AgentId, CustomAgentId};
use svode_core::default_agent::DefaultAgent;

use crate::{Address, error::AppError, registry::operations};

operations! {
    capability DeviceAgents;
    trait DeviceAgentOperations {
        List => agent_setup_list() -> Vec<AgentSetup>, AppError; Host, Read; |_p| Address::Host; @channel [];
        ChatAgents => agent_setup_chat_agents() -> ChatAgents, AppError; Host, Read; |_p| Address::Host; @channel [];
        GetDefault => agent_default_get() -> Option<DefaultAgent>, AppError; Host, Read; |_p| Address::Host; @channel [];
        SetDefault => agent_default_set(default_agent: Option<DefaultAgent>)
            -> (), AppError; Host, Change; |_p| Address::Host; @channel [];
        Enable => agent_setup_enable(agent: AgentAdapterKind)
            -> AgentSetup, AppError; Host, Change; |_p| Address::Host; @channel [];
        Disable => agent_setup_disable(agent: AgentAdapterKind)
            -> AgentSetup, AppError; Host, Change; |_p| Address::Host; @channel [];
        UpdateAdapter => agent_setup_update_adapter(agent: AgentAdapterKind)
            -> AgentSetup, AppError; Host, Change; |_p| Address::Host; @channel [];
        RemoveAdapter => agent_setup_remove_adapter(agent: AgentAdapterKind)
            -> AgentSetup, AppError; Host, Change; |_p| Address::Host; @channel [];
        ListCustom => agent_custom_list() -> Vec<CustomAgentSetup>, AppError; Host, Read; |_p| Address::Host; @channel [];
        AddCustom => agent_custom_add(definition: CustomAgentDefinition, checked: bool)
            -> CustomAgentSetup, AppError; Host, Create; |_p| Address::Host; @channel [];
        UpdateCustom => agent_custom_update(agent: CustomAgentId, definition: CustomAgentDefinition, checked: bool)
            -> CustomAgentSetup, AppError; Host, Change; |_p| Address::Host; @channel [];
        RemoveCustom => agent_custom_remove(agent: CustomAgentId)
            -> (), AppError; Host, Change; |_p| Address::Host; @channel [];
        SetCustomEnabled => agent_custom_set_enabled(agent: CustomAgentId, enabled: bool)
            -> CustomAgentSetup, AppError; Host, Change; |_p| Address::Host; @channel [];
        CheckCustom => agent_custom_check(agent: Option<CustomAgentId>, definition: CustomAgentDefinition)
            -> AgentCheck, AppError; Host, Change; |_p| Address::Host; @channel [];
    }
    trait DeviceAgentIdentityOperations {
        ListIdentities => agent_adapters_list_identities()
            -> Vec<AgentLabel>, AppError; Host, Read; |_p| Address::Host; @channel [];
    }
}

/// An agent's id and the name every surface labels it with.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLabel {
    pub id: AgentId,
    pub display_name: String,
}
