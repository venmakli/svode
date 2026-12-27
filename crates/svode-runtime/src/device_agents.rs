pub mod host;

use svode_agents::AgentCheck;
use svode_agents::adapters::AgentSetup;
use svode_agents::custom::{CustomAgentDefinition, CustomAgentSetup};
use svode_agents::host::ChatAgents;
use svode_core::agent_adapters::{AgentAdapterKind, AgentId, CustomAgentId};
use svode_core::default_agent::DefaultAgent;

use crate::{error::AppError, registry::operations};

operations! {
    routes svode_protocol::routing::operations;
    trait DeviceAgentOperations {
        List => agent_setup_list() -> Vec<AgentSetup>, AppError;
        ChatAgents => agent_setup_chat_agents() -> ChatAgents, AppError;
        GetDefault => agent_default_get() -> Option<DefaultAgent>, AppError;
        SetDefault => agent_default_set(default_agent: Option<DefaultAgent>)
            -> (), AppError;
        Enable => agent_setup_enable(agent: AgentAdapterKind)
            -> AgentSetup, AppError;
        Disable => agent_setup_disable(agent: AgentAdapterKind)
            -> AgentSetup, AppError;
        UpdateAdapter => agent_setup_update_adapter(agent: AgentAdapterKind)
            -> AgentSetup, AppError;
        RemoveAdapter => agent_setup_remove_adapter(agent: AgentAdapterKind)
            -> AgentSetup, AppError;
        ListCustom => agent_custom_list() -> Vec<CustomAgentSetup>, AppError;
        AddCustom => agent_custom_add(definition: CustomAgentDefinition, checked: bool)
            -> CustomAgentSetup, AppError;
        UpdateCustom => agent_custom_update(agent: CustomAgentId, definition: CustomAgentDefinition, checked: bool)
            -> CustomAgentSetup, AppError;
        RemoveCustom => agent_custom_remove(agent: CustomAgentId)
            -> (), AppError;
        SetCustomEnabled => agent_custom_set_enabled(agent: CustomAgentId, enabled: bool)
            -> CustomAgentSetup, AppError;
        CheckCustom => agent_custom_check(agent: Option<CustomAgentId>, definition: CustomAgentDefinition)
            -> AgentCheck, AppError;
    }
    trait DeviceAgentIdentityOperations {
        ListIdentities => agent_adapters_list_identities()
            -> Vec<AgentLabel>, AppError;
    }
}

/// An agent's id and the name every surface labels it with.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLabel {
    pub id: AgentId,
    pub display_name: String,
}
