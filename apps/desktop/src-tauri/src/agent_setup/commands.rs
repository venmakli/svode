//! Thin commands over agent setup. Reading setup runs only the bounded
//! version, sign-in and Node.js checks: it starts no ACP process and
//! installs nothing. Install, update and removal are explicit actions.

use std::sync::Arc;
use svode_agents::AgentCheck;
use svode_agents::adapters::AgentSetup;
use svode_agents::custom::{CustomAgent, CustomAgentDefinition, CustomAgentSetup};
use svode_agents::host::{AgentSetupHost, ChatAgents};
use svode_agents::registry::AdapterRuntimeRegistry;
use svode_core::agent_adapters::{AgentAdapterKind, CustomAgentId, resolve_space_executable};

use svode_runtime::device_agents::DeviceAgentOperations;
use svode_runtime::signals::{DeviceAgentSignal, Signal};
use tauri::{AppHandle, Manager, State};

use crate::agent_runtime::AgentRuntimeState;
use crate::agent_runtime::connections::AgentConnections;
use crate::agent_sessions::AgentSessionsState;
use crate::error::AppError;
use crate::runtime::{LocalRuntime, RuntimeSignals};
use crate::terminal::{TerminalManager, TerminalSession};

/// Opens a terminal in the home directory with the agent's own sign-in
/// command. The agent keeps its credentials; Svode never sees them (A5).
#[tauri::command]
pub async fn agent_setup_sign_in(
    app: AppHandle,
    terminals: State<'_, TerminalManager>,
    agent: AgentAdapterKind,
) -> Result<TerminalSession, AppError> {
    let target = app.state::<AgentSetupHost>().settings_target().await?;
    let executable = resolve_space_executable(
        agent,
        &target.cwd,
        &target.cwd,
        target.search_path.as_deref(),
    )
    .ok_or_else(|| AppError::AgentCliNotFound(agent.executable().to_string()))?;
    let args = AdapterRuntimeRegistry
        .sign_in_arguments(agent)
        .ok_or_else(|| {
            AppError::General(format!("{} has no sign-in command", agent.display_name()))
        })?;
    terminals.spawn_command_shell(
        app,
        target.cwd.to_string_lossy().into_owned(),
        &executable.to_string_lossy(),
        &args,
    )
}

async fn custom_setup(
    state: &AgentSetupHost,
    runtime: &AgentRuntimeState,
    agent: &CustomAgent,
) -> Result<CustomAgentSetup, AppError> {
    Ok(state
        .custom_setup(
            agent,
            runtime.runtime().declared(agent.id.agent_id().as_str()),
        )
        .await?)
}

impl DeviceAgentOperations for LocalRuntime<'_> {
    async fn agent_setup_list(&self) -> Result<Vec<AgentSetup>, AppError> {
        Ok(self.app.state::<AgentSetupHost>().list().await?)
    }

    async fn agent_setup_chat_agents(&self) -> Result<ChatAgents, AppError> {
        Ok(self.app.state::<AgentSetupHost>().chat_agents().await?)
    }

    /// The default agent of this device: the agent and the values of its
    /// settings a new chat draft starts with and an Actor bound to the
    /// participant's agent runs with; `None` when none is chosen.
    async fn agent_default_get(
        &self,
    ) -> Result<Option<svode_core::default_agent::DefaultAgent>, AppError> {
        let state = self.app.state::<AgentSetupHost>();
        Ok(state.default_agent()?)
    }

    /// Chooses the default agent of this device, or clears it with `None`.
    async fn agent_default_set(
        &self,
        default_agent: Option<svode_core::default_agent::DefaultAgent>,
    ) -> Result<(), AppError> {
        let state = self.app.state::<AgentSetupHost>();
        Ok(state.set_default_agent(default_agent.as_ref())?)
    }

    /// Enabling an agent with an adapter installs the adapter when none is
    /// installed; the choice is recorded only after that succeeds.
    async fn agent_setup_enable(&self, agent: AgentAdapterKind) -> Result<AgentSetup, AppError> {
        Ok(self.app.state::<AgentSetupHost>().enable(agent).await?)
    }

    /// Disabling leaves the adapter, terminal work, native config and sessions
    /// of the agent as they are.
    async fn agent_setup_disable(&self, agent: AgentAdapterKind) -> Result<AgentSetup, AppError> {
        let state = self.app.state::<AgentSetupHost>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        state.set_choice(agent.as_str(), false)?;
        connections.forget_agent(agent.as_str());
        state.announce_enabled_agents().await;
        Ok(state.setup(agent).await?)
    }

    async fn agent_setup_update_adapter(
        &self,
        agent: AgentAdapterKind,
    ) -> Result<AgentSetup, AppError> {
        Ok(self
            .app
            .state::<AgentSetupHost>()
            .update_adapter(agent)
            .await?)
    }

    async fn agent_setup_remove_adapter(
        &self,
        agent: AgentAdapterKind,
    ) -> Result<AgentSetup, AppError> {
        Ok(self
            .app
            .state::<AgentSetupHost>()
            .remove_adapter(agent)
            .await?)
    }

    /// The custom ACP agents in the order the user added them. Only their
    /// commands are looked up; nothing starts.
    async fn agent_custom_list(&self) -> Result<Vec<CustomAgentSetup>, AppError> {
        let state = self.app.state::<AgentSetupHost>();
        let runtime = self.app.state::<AgentRuntimeState>();
        Ok(state.list_custom(runtime.runtime()).await?)
    }

    /// `checked`: the form shows its passed check of this definition, whose
    /// declaration goes with the agent.
    async fn agent_custom_add(
        &self,
        definition: CustomAgentDefinition,
        checked: bool,
    ) -> Result<CustomAgentSetup, AppError> {
        let app = self.app;
        let state = self.app.state::<AgentSetupHost>();
        let runtime = self.app.state::<AgentRuntimeState>();
        let sessions = self.app.state::<AgentSessionsState>();
        let (agent, declared) = state.add_custom_agent(definition, checked)?;
        let id = agent.id.agent_id().as_str();
        runtime.runtime().restore_declared(id, declared);
        sessions.acp_lists.remember(id);
        app.state::<RuntimeSignals>()
            .publish(&Signal::DeviceAgents(DeviceAgentSignal::CustomChanged(())));
        custom_setup(&state, &runtime, &agent).await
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
        let app = self.app;
        let state = self.app.state::<AgentSetupHost>();
        let runtime = self.app.state::<AgentRuntimeState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        let (agent, declared) = state.update_custom_agent(agent, definition, checked)?;
        let id = agent.id.agent_id().as_str();
        connections.forget_agent(id);
        runtime.runtime().restore_declared(id, declared);
        app.state::<RuntimeSignals>()
            .publish(&Signal::DeviceAgents(DeviceAgentSignal::CustomChanged(())));
        custom_setup(&state, &runtime, &agent).await
    }

    /// Svode forgets the agent: its command, enable choice, catalogue
    /// connection and the list read in this process. The agent's own sessions
    /// and configuration stay as they are.
    async fn agent_custom_remove(&self, agent: CustomAgentId) -> Result<(), AppError> {
        let app = self.app;
        let state = self.app.state::<AgentSetupHost>();
        let runtime = self.app.state::<AgentRuntimeState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        let sessions = self.app.state::<AgentSessionsState>();
        state.remove_custom_agent(&agent)?;
        let id = agent.agent_id().as_str();
        connections.forget_agent(id);
        runtime.runtime().restore_declared(id, None);
        sessions.acp_lists.forget(id);
        app.state::<RuntimeSignals>()
            .publish(&Signal::DeviceAgents(DeviceAgentSignal::CustomChanged(())));
        Ok(())
    }

    /// Turning a custom agent on or off installs and removes nothing.
    async fn agent_custom_set_enabled(
        &self,
        agent: CustomAgentId,
        enabled: bool,
    ) -> Result<CustomAgentSetup, AppError> {
        let state = self.app.state::<AgentSetupHost>();
        let runtime = self.app.state::<AgentRuntimeState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        let custom = state.custom_agent(&agent)?;
        let id = agent.agent_id().as_str();
        state.set_choice(id, enabled)?;
        if !enabled {
            connections.forget_agent(id);
        }
        custom_setup(&state, &runtime, &custom).await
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
        let state = self.app.state::<AgentSetupHost>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        let definition = definition.normalized()?;
        let check = connections.check_draft(definition.clone()).await;
        state.remember_draft_check(agent, definition, &check);
        Ok(check)
    }
}
