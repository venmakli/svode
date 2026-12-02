//! Shared placement of device agent setup and configuration.
use svode_agents::AgentCheck;
use svode_agents::adapters::AgentSetup;
use svode_agents::custom::{CustomAgent, CustomAgentDefinition, CustomAgentSetup};
use svode_agents::host::sessions::AgentSessionHost;
use svode_agents::host::{AgentSetupHost, ChatAgents};
use svode_core::agent_adapters::{
    AgentAdapterIdentity, AgentAdapterKind, AgentAdapterRegistry, CustomAgentId,
};

use crate::agent_sessions::operations_host::AgentHost;
use crate::device_agents::{AgentLabel, DeviceAgentIdentityOperations, DeviceAgentOperations};
use crate::error::AppError;
use crate::signals::DeviceAgentSignal;

/// Both placements use the same setup, session and catalogue owners.
pub trait DeviceAgentHost: AgentHost {
    fn publish_device_agent_signal(&self, signal: DeviceAgentSignal);
}

async fn custom_setup(
    state: &AgentSetupHost,
    runtime: &AgentSessionHost,
    agent: &CustomAgent,
) -> Result<CustomAgentSetup, AppError> {
    Ok(state
        .custom_setup(
            agent,
            runtime.runtime().declared(agent.id.agent_id().as_str()),
        )
        .await?)
}

impl<T: DeviceAgentHost + Sync> DeviceAgentOperations for T {
    async fn agent_setup_list(&self) -> Result<Vec<AgentSetup>, AppError> {
        Ok(self.setup().list().await?)
    }

    async fn agent_setup_chat_agents(&self) -> Result<ChatAgents, AppError> {
        Ok(self.setup().chat_agents().await?)
    }

    /// The default agent of this device: the agent and the values of its
    /// settings a new chat draft starts with and an Actor bound to the
    /// participant's agent runs with; `None` when none is chosen.
    async fn agent_default_get(
        &self,
    ) -> Result<Option<svode_core::default_agent::DefaultAgent>, AppError> {
        let state = self.setup();
        Ok(state.default_agent()?)
    }

    /// Chooses the default agent of this device, or clears it with `None`.
    async fn agent_default_set(
        &self,
        default_agent: Option<svode_core::default_agent::DefaultAgent>,
    ) -> Result<(), AppError> {
        let state = self.setup();
        state.set_default_agent(default_agent.as_ref())?;
        self.publish_device_agent_signal(DeviceAgentSignal::EnabledChanged(()));
        Ok(())
    }

    /// Enabling an agent with an adapter installs the adapter when none is
    /// installed; the choice is recorded only after that succeeds.
    async fn agent_setup_enable(&self, agent: AgentAdapterKind) -> Result<AgentSetup, AppError> {
        Ok(self.setup().enable(agent).await?)
    }

    /// Disabling leaves the adapter, terminal work, native config and sessions
    /// of the agent as they are.
    async fn agent_setup_disable(&self, agent: AgentAdapterKind) -> Result<AgentSetup, AppError> {
        let state = self.setup();
        let connections = self.sessions();
        state.set_choice(agent.as_str(), false)?;
        connections.forget_agent(agent.as_str());
        state.announce_enabled_agents().await;
        Ok(state.setup(agent).await?)
    }

    async fn agent_setup_update_adapter(
        &self,
        agent: AgentAdapterKind,
    ) -> Result<AgentSetup, AppError> {
        Ok(self.setup().update_adapter(agent).await?)
    }

    async fn agent_setup_remove_adapter(
        &self,
        agent: AgentAdapterKind,
    ) -> Result<AgentSetup, AppError> {
        Ok(self.setup().remove_adapter(agent).await?)
    }

    /// The custom ACP agents in the order the user added them. Only their
    /// commands are looked up; nothing starts.
    async fn agent_custom_list(&self) -> Result<Vec<CustomAgentSetup>, AppError> {
        let state = self.setup();
        let runtime = self.sessions();
        Ok(state.list_custom(runtime.runtime()).await?)
    }

    /// `checked`: the form shows its passed check of this definition, whose
    /// declaration goes with the agent.
    async fn agent_custom_add(
        &self,
        definition: CustomAgentDefinition,
        checked: bool,
    ) -> Result<CustomAgentSetup, AppError> {
        let state = self.setup();
        let runtime = self.sessions();
        let sessions = self.session_catalog();
        let (agent, declared) = state.add_custom_agent(definition, checked)?;
        let id = agent.id.agent_id().as_str();
        runtime.runtime().restore_declared(id, declared);
        sessions.remember_agent(id);
        self.publish_device_agent_signal(DeviceAgentSignal::CustomChanged(()));
        custom_setup(state, runtime, &agent).await
    }

    /// A changed command, arguments or variables are another process: what the
    /// agent declared is dropped unless the form shows its passed check of the
    /// new definition (`checked`), and its catalogue connection is dropped. A
    /// new name keeps what it declared. Its sessions keep their ids.
    async fn agent_custom_update(
        &self,
        agent: CustomAgentId,
        definition: CustomAgentDefinition,
        checked: bool,
    ) -> Result<CustomAgentSetup, AppError> {
        let state = self.setup();
        let runtime = self.sessions();
        let (agent, declared) = state.update_custom_agent(agent, definition, checked)?;
        let id = agent.id.agent_id().as_str();
        runtime.forget_agent(id);
        runtime.runtime().restore_declared(id, declared);
        self.publish_device_agent_signal(DeviceAgentSignal::CustomChanged(()));
        custom_setup(state, runtime, &agent).await
    }

    /// Svode forgets the agent: its command, enable choice, catalogue
    /// connection and the list read in this process. The agent's own sessions
    /// and configuration stay as they are.
    async fn agent_custom_remove(&self, agent: CustomAgentId) -> Result<(), AppError> {
        let state = self.setup();
        let runtime = self.sessions();
        let sessions = self.session_catalog();
        state.remove_custom_agent(&agent)?;
        let id = agent.agent_id().as_str();
        runtime.forget_agent(id);
        runtime.runtime().restore_declared(id, None);
        sessions.forget_agent(id);
        self.publish_device_agent_signal(DeviceAgentSignal::CustomChanged(()));
        Ok(())
    }

    /// Turning a custom agent on or off installs and removes nothing.
    async fn agent_custom_set_enabled(
        &self,
        agent: CustomAgentId,
        enabled: bool,
    ) -> Result<CustomAgentSetup, AppError> {
        let state = self.setup();
        let runtime = self.sessions();
        let custom = state.custom_agent(&agent)?;
        let id = agent.agent_id().as_str();
        state.set_choice(id, enabled)?;
        if !enabled {
            runtime.forget_agent(id);
        }
        self.publish_device_agent_signal(DeviceAgentSignal::CustomChanged(()));
        custom_setup(state, runtime, &custom).await
    }

    /// The user's check of a definition in the form, before it is saved:
    /// starts the command, runs `initialize` and closes it. `agent` is the
    /// custom agent being edited, none for a new one; what the check declared
    /// is that agent's only once the form saves this launch definition.
    async fn agent_custom_check(
        &self,
        agent: Option<CustomAgentId>,
        definition: CustomAgentDefinition,
    ) -> Result<AgentCheck, AppError> {
        let state = self.setup();
        let connections = self.sessions();
        let definition = definition.normalized()?;
        let check = connections.check_draft(definition.clone()).await;
        state.remember_draft_check(agent, definition, &check);
        Ok(check)
    }
}

impl<T: DeviceAgentHost + Sync> DeviceAgentIdentityOperations for T {
    async fn agent_adapters_list_identities(&self) -> Result<Vec<AgentLabel>, AppError> {
        Ok(agent_labels(
            AgentAdapterRegistry.identities(),
            self.setup().custom_agents(),
        ))
    }
}

pub fn agent_labels(
    identities: Vec<AgentAdapterIdentity>,
    custom: Vec<svode_agents::custom::CustomAgent>,
) -> Vec<AgentLabel> {
    identities
        .into_iter()
        .map(|identity| AgentLabel {
            id: identity.id.id(),
            display_name: identity.display_name,
        })
        .chain(custom.into_iter().map(|agent| AgentLabel {
            id: agent.id.into(),
            display_name: agent.definition.name,
        }))
        .collect()
}
