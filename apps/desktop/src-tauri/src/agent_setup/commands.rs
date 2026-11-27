//! Thin commands over agent setup. Reading setup runs only the bounded
//! version, sign-in and Node.js checks: it starts no ACP process and
//! installs nothing. Install, update and removal are explicit actions.

use std::sync::Arc;
use svode_agents::AgentCheck;
use svode_agents::adapters::AgentSetup;
use svode_agents::custom::{
    CustomAgent, CustomAgentDefinition, CustomAgentSetup, custom_agent_setup,
};
use svode_agents::registry::{AdapterRuntimeRegistry, AdapterTarget, SystemRuntimeCommandRunner};
use svode_core::agent_adapters::{
    AgentAdapterKind, CustomAgentId, resolve_space_executable, system_home_dir,
};

use svode_runtime::device_agents::{
    ChatAgent, ChatAgents, DeviceAgentOperations, UnofferedChatAgent,
};
use svode_runtime::signals::{DeviceAgentSignal, Signal};
use tauri::{AppHandle, Manager, State};
use tokio::task::JoinSet;

use super::AgentSetupState;
use crate::agent_runtime::AgentRuntimeState;
use crate::agent_runtime::connections::AgentConnections;
use crate::agent_sessions::AgentSessionsState;
use crate::error::AppError;
use crate::process::path_env::ProcessPath;
use crate::runtime::{LocalRuntime, RuntimeSignals};
use crate::terminal::{TerminalManager, TerminalSession};

/// The home directory, where no Space-local override applies, and the
/// login shell PATH.
pub(super) async fn target() -> Result<AdapterTarget, AppError> {
    let home = system_home_dir()
        .ok_or_else(|| AppError::PathNotAccessible("home directory is unavailable".into()))?;
    Ok(AdapterTarget {
        cwd: home,
        search_path: ProcessPath::session().get().await.map(ToOwned::to_owned),
    })
}

async fn setup(state: &AgentSetupState, agent: AgentAdapterKind) -> Result<AgentSetup, AppError> {
    Ok(state
        .store
        .agent_setup(
            agent,
            state.choice(agent.as_str()),
            &target().await?,
            &SystemRuntimeCommandRunner,
        )
        .await)
}

/// Opens a terminal in the home directory with the agent's own sign-in
/// command. The agent keeps its credentials; Svode never sees them (A5).
#[tauri::command]
pub async fn agent_setup_sign_in(
    app: AppHandle,
    terminals: State<'_, TerminalManager>,
    agent: AgentAdapterKind,
) -> Result<TerminalSession, AppError> {
    let target = target().await?;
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
    state: &AgentSetupState,
    runtime: &AgentRuntimeState,
    agent: &CustomAgent,
) -> Result<CustomAgentSetup, AppError> {
    let id = agent.id.agent_id().as_str();
    Ok(custom_agent_setup(
        agent,
        state.choice(id),
        &target().await?,
        runtime.runtime().declared(id),
    ))
}

impl DeviceAgentOperations for LocalRuntime<'_> {
    /// Every registry agent in registry order; the agents are read concurrently,
    /// so a slow CLI does not hold the others.
    async fn agent_setup_list(&self) -> Result<Vec<AgentSetup>, AppError> {
        let state = self.app.state::<AgentSetupState>();
        let target = target().await?;
        let mut reads = JoinSet::new();
        for (order, agent) in AgentAdapterKind::ALL.into_iter().enumerate() {
            let state = (*state).clone();
            let target = target.clone();
            reads.spawn(async move {
                let setup = state
                    .store
                    .agent_setup(
                        agent,
                        state.choice(agent.as_str()),
                        &target,
                        &SystemRuntimeCommandRunner,
                    )
                    .await;
                (order, setup)
            });
        }
        let mut setups = reads.join_all().await;
        setups.sort_by_key(|(order, _)| *order);
        // An agent found or lost on the device changes the enabled agents.
        state.enabled_agents_in(&target, false);
        Ok(setups.into_iter().map(|(_, setup)| setup).collect())
    }

    /// The agents a new session draft offers (Stage 10 `04`, `03` A1/A5/A8).
    /// Launch plans and the agents' own sign-in checks are resolved: bounded
    /// version and sign-in status probes, no ACP process. An agent's ACP
    /// `initialize` succeeds without sign-in, so its sign-in check is what
    /// shows "Sign in" before the first send.
    async fn agent_setup_chat_agents(&self) -> Result<ChatAgents, AppError> {
        let state = self.app.state::<AgentSetupState>();
        let agents = AgentAdapterKind::ALL
            .into_iter()
            .map(|agent| (agent.as_str().to_string(), agent.display_name().to_string()))
            .chain(state.custom_agents().into_iter().map(|custom| {
                (
                    custom.id.agent_id().as_str().to_string(),
                    custom.definition.name,
                )
            }));
        let target = target().await?;
        let mut reads = JoinSet::new();
        for (order, (agent, name)) in agents.enumerate() {
            let state = (*state).clone();
            let target = target.clone();
            reads.spawn(async move {
                let offer = state.chat_offer(&agent, &target).await;
                (order, agent, name, offer)
            });
        }
        let mut read = reads.join_all().await;
        read.sort_by_key(|(order, ..)| *order);
        // An agent found or lost on the device changes the enabled agents.
        state.enabled_agents_in(&target, false);
        let mut agents = Vec::new();
        let mut unoffered = Vec::new();
        for (_, agent, name, offer) in read {
            match offer {
                Some(Ok(offer)) => agents.push(ChatAgent { agent, name, offer }),
                Some(Err(reason)) => unoffered.push(UnofferedChatAgent { agent, reason }),
                None => {}
            }
        }
        Ok(ChatAgents { agents, unoffered })
    }

    /// The default agent of this device: the agent and the values of its
    /// settings a new chat draft starts with and an Actor bound to the
    /// participant's agent runs with; `None` when none is chosen.
    async fn agent_default_get(
        &self,
    ) -> Result<Option<svode_core::default_agent::DefaultAgent>, AppError> {
        let state = self.app.state::<AgentSetupState>();
        state.default_agent()
    }

    /// Chooses the default agent of this device, or clears it with `None`.
    async fn agent_default_set(
        &self,
        default_agent: Option<svode_core::default_agent::DefaultAgent>,
    ) -> Result<(), AppError> {
        let state = self.app.state::<AgentSetupState>();
        state.set_default_agent(default_agent.as_ref())
    }

    /// Enabling an agent with an adapter installs the adapter when none is
    /// installed; the choice is recorded only after that succeeds.
    async fn agent_setup_enable(&self, agent: AgentAdapterKind) -> Result<AgentSetup, AppError> {
        let state = self.app.state::<AgentSetupState>();
        state
            .store
            .prepare_enable(
                agent,
                &target().await?,
                &SystemRuntimeCommandRunner,
                &*state.source,
            )
            .await?;
        state.set_choice(agent.as_str(), true)?;
        state.announce_enabled_agents().await;
        setup(&state, agent).await
    }

    /// Disabling leaves the adapter, terminal work, native config and sessions
    /// of the agent as they are.
    async fn agent_setup_disable(&self, agent: AgentAdapterKind) -> Result<AgentSetup, AppError> {
        let state = self.app.state::<AgentSetupState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        state.set_choice(agent.as_str(), false)?;
        connections.forget_agent(agent.as_str());
        state.announce_enabled_agents().await;
        setup(&state, agent).await
    }

    async fn agent_setup_update_adapter(
        &self,
        agent: AgentAdapterKind,
    ) -> Result<AgentSetup, AppError> {
        let state = self.app.state::<AgentSetupState>();
        state
            .store
            .install_adapter(
                agent,
                &target().await?,
                &SystemRuntimeCommandRunner,
                &*state.source,
            )
            .await?;
        setup(&state, agent).await
    }

    async fn agent_setup_remove_adapter(
        &self,
        agent: AgentAdapterKind,
    ) -> Result<AgentSetup, AppError> {
        let state = self.app.state::<AgentSetupState>();
        state.store.uninstall(agent).await?;
        // Without its adapter the agent is disabled.
        state.announce_enabled_agents().await;
        setup(&state, agent).await
    }

    /// The custom ACP agents in the order the user added them. Only their
    /// commands are looked up; nothing starts.
    async fn agent_custom_list(&self) -> Result<Vec<CustomAgentSetup>, AppError> {
        let state = self.app.state::<AgentSetupState>();
        let runtime = self.app.state::<AgentRuntimeState>();
        let mut setups = Vec::new();
        for agent in state.custom_agents() {
            setups.push(custom_setup(&state, &runtime, &agent).await?);
        }
        Ok(setups)
    }

    /// `checked`: the form shows its passed check of this definition, whose
    /// declaration goes with the agent.
    async fn agent_custom_add(
        &self,
        definition: CustomAgentDefinition,
        checked: bool,
    ) -> Result<CustomAgentSetup, AppError> {
        let app = self.app;
        let state = self.app.state::<AgentSetupState>();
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
        let state = self.app.state::<AgentSetupState>();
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
        let state = self.app.state::<AgentSetupState>();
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
        let state = self.app.state::<AgentSetupState>();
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
        let state = self.app.state::<AgentSetupState>();
        let connections = self.app.state::<Arc<AgentConnections>>();
        let definition = definition.normalized()?;
        let check = connections.check_draft(definition.clone()).await;
        state.remember_draft_check(agent, definition, &check);
        Ok(check)
    }
}
